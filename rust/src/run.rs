use super::*;
use std::ffi::OsString;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::{available_parallelism, sleep};

#[derive(clap::Args)]
pub struct Job {
    #[arg(long)]
    repo: PathBuf,
    #[arg(long)]
    purpose: String,
    #[arg(long, value_parser=["test","build","scratch","evidence"])]
    kind: String,
    #[arg(long, default_value_t = 0)]
    budget_bytes: u64,
    #[arg(long, default_value_t=256 << 20)]
    memory_bytes: u64,
    #[arg(long, default_value_t = 1)]
    workers: usize,
    #[arg(long, default_value_t = 2)]
    receipt_fd: i32,
    #[arg(long)]
    require_hard_boundary: bool,
    #[arg(long)]
    disposable: bool,
    #[arg(long)]
    io_heavy: bool,
    #[arg(last = true, required = true)]
    argv: Vec<OsString>,
}
const RESERVE: u64 = 10 << 30;
static SIGNAL: AtomicI32 = AtomicI32::new(0);
extern "C" fn signal(s: i32) {
    SIGNAL.store(s, Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
fn resources() -> Result<(f64, u64)> {
    let vm = output(Command::new("vmstat").args(["1", "2"]))?;
    let idle = field(vm.lines().last().context("vmstat")?, 14)?.parse()?;
    let info = fs::read_to_string("/proc/meminfo")?;
    let (_, available) = info.split_once("MemAvailable:").context("memory")?;
    let mut mem = field(available, 0)?.parse::<u64>()? * 1024;
    let cgroup = fs::read_to_string("/proc/self/cgroup")?;
    if let Some(group) = cgroup.lines().find_map(|l| l.strip_prefix("0::/")) {
        let base = Path::new("/sys/fs/cgroup");
        for dir in base
            .join(group)
            .ancestors()
            .take_while(|p| p.starts_with(base))
        {
            let limit = dir.join("memory.max");
            if limit.try_exists()? {
                let max = fs::read_to_string(limit)?;
                if max.trim() != "max" {
                    let used = fs::read_to_string(dir.join("memory.current"))?;
                    mem = mem.min(
                        max.trim()
                            .parse::<u64>()?
                            .saturating_sub(used.trim().parse()?),
                    );
                }
            }
        }
    }
    Ok((idle, mem))
}
#[cfg(target_os = "macos")]
fn resources() -> Result<(f64, u64)> {
    let top = output(Command::new("top").args(["-l", "2", "-n", "0"]))?;
    let (sample, _) = top.rsplit_once("% idle").context("idle")?;
    let idle = sample
        .split_whitespace()
        .next_back()
        .context("top")?
        .parse()?;
    let pressure = ["-n", "kern.memorystatus_vm_pressure_level"];
    let level = output(Command::new("/usr/sbin/sysctl").args(pressure))?;
    let vm = output(&mut Command::new("vm_stat"))?;
    let pages = |key| -> Result<u64> { Ok(labeled(&vm, key)?.trim_end_matches('.').parse()?) };
    let bytes = (pages("Pages free:")? + pages("Pages inactive:")?)
        * unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    Ok((idle, if level.trim() == "1" { bytes } else { 0 }))
}
fn capacity(idle: f64, cores: usize, jobs: usize, suite: bool) -> bool {
    idle >= 10. && jobs <= cores && (idle >= 25. || (jobs <= 2 && !suite))
}

fn usage(unit: &Path, roots: &[(&Path, Value)]) -> Result<u64> {
    let du = output(Command::new("du").arg("-skx").arg(unit))?;
    for (path, key) in roots {
        ensure!(identity(path)? == *key, "output replaced");
    }
    Ok(field(&du, 0)?.parse::<u64>()? * 1024)
}
impl Job {
    pub fn launch(&self) -> Result<u8> {
        let fd = unsafe { libc::fcntl(self.receipt_fd, libc::F_DUPFD_CLOEXEC, 3) };
        ensure!(fd >= 0, "invalid receipt fd");
        let mut out = unsafe { File::from_raw_fd(fd) };
        let budget = self.budget_bytes;
        let mut defer = |reason: &str| -> Result<u8> {
            let event = json!({"event":"deferred","reason":reason,"workers":0});
            writeln!(out, "{event}")?;
            Ok(75)
        };
        if budget == 0 {
            return defer("budget_required");
        }
        if self.require_hard_boundary {
            return defer("hard_boundary_unavailable");
        }
        if env::var_os("DISKM_MANAGED_RUN").is_some() {
            return defer("nested_parent_unverified");
        }
        validate(&self.repo, &self.purpose)?;
        ensure!(self.workers > 0 && self.memory_bytes > 0, "invalid request");
        ensure!(
            !self.disposable || self.kind == "build",
            "only disposable builds"
        );
        let (Ok((scratch, backing)), Ok((idle, mem))) = (scratch(), resources()) else {
            return defer("measurement_failed");
        };
        let dir = directory(&state().join("admission-v2"))?;
        let ledger = dir.join("claims.json");
        let guard = lock(&dir.join("lock"), 0)?;
        let mut claims = optional(&ledger, json!({}))?;
        let rows = claims.as_object_mut().context("invalid ledger")?;
        let (mut disk, mut ram, mut jobs, mut suite) =
            (budget, self.memory_bytes, self.workers, false);
        let mut finished = Vec::new();
        for (id, row) in rows.iter() {
            if read(&dir.join(id)).is_ok_and(|r| r["reconciled"] == true && r["claim"] == *row)
                && lock(&dir.join(format!("{id}.lock")), libc::LOCK_NB).is_ok()
            {
                finished.push(id.clone());
                continue;
            }
            disk = disk.saturating_add(row["budget"].as_u64().context("budget")?);
            ram = ram.saturating_add(row["memory"].as_u64().context("memory")?);
            jobs = jobs.saturating_add(row["workers"].as_u64().context("workers")? as usize);
            suite |= row["kind"] == "test";
        }
        if !finished.is_empty() {
            for done in finished {
                rows.remove(&done);
            }
            save(&ledger, &claims)?;
        }
        let _io = if self.io_heavy {
            let Ok(slot) = lock(&state().join("traversal.lock"), libc::LOCK_NB) else {
                return defer("io_busy");
            };
            Some(slot)
        } else {
            None
        };
        if disk > free(&scratch)?.min(free(&backing)?).saturating_sub(RESERVE) {
            return defer("insufficient_disk_capacity");
        }
        if ram > mem {
            return defer("memory_pressure");
        }
        let cores = available_parallelism()?.get();
        if !capacity(idle, cores, jobs, suite && self.kind == "test") {
            return defer("cpu_pressure");
        }
        let id = format!("run-{}-{}", std::process::id(), now());
        let lease = lock(&dir.join(format!("{id}.lock")), libc::LOCK_NB)?;
        let unit = directory(&directory(&scratch.join("runs-v2"))?.join(&id))?;
        let output = || directory(&unit.join("output"));
        let (root, build) = match self.kind.as_str() {
            "evidence" => (output()?, directory(&unit.join("build"))?),
            _ if self.disposable => (unit.clone(), unit.clone()),
            _ => {
                let path = output()?;
                (path.clone(), path)
            }
        };
        let mut roots = vec![(root.as_path(), identity(&root)?)];
        if build != root {
            roots.push((build.as_path(), identity(&build)?));
        }
        let workers = self.workers.to_string();
        let mut claim = json!({
            "event":"admitted","id":id,"root":root,"identity":roots[0].1,"build_root":build,
            "build_identity":roots.last().context("missing build root")?.1,
            "budget":budget,"workers":self.workers,"memory":self.memory_bytes,"idle":idle,
            "kind":self.kind,"purpose":self.purpose,"disposable":self.disposable,"hard_limit":false
        });
        if self.disposable {
            let f = File::create_new(root.join("artifact"))?;
            claim["artifact"] = artifact_key(&f)?;
            save(&directory(&state().join("builds"))?.join(&id), &claim)?;
        }
        claims[&id] = claim.clone();
        save(&ledger, &claims)?;
        drop(guard);
        writeln!(out, "{claim}")?;
        let mut cmd = Command::new(&self.argv[0]);
        cmd.args(&self.argv[1..])
            .process_group(0)
            .env("OUTPUT_ROOT", &root)
            .env("DISKM_RECORD_FILE", unit.join("record.jsonl"))
            .env("DISKM_BROWSER_PROFILE_DIR", unit.join("profile"))
            .env("DISKM_BUILD_ROOT", &build)
            .env("CARGO_TARGET_DIR", &build)
            .env("DISKM_BUDGET_BYTES", budget.to_string())
            .env("DISKM_MANAGED_RUN", "1")
            .env("DISKM_PARENT_PID", std::process::id().to_string())
            .env("CARGO_BUILD_JOBS", &workers)
            .env("DISKM_WORKERS", workers)
            .env("DISKM_KIND", &self.kind)
            .env("DISKM_PURPOSE", &self.purpose);
        let fd = lease.as_raw_fd();
        // Descendants keep the claim locked even when the supervisor exits.
        unsafe {
            for sig in [libc::SIGINT, libc::SIGTERM] {
                libc::signal(sig, signal as *const () as libc::sighandler_t);
            }
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let (code, reason) = match cmd.spawn() {
            Ok(mut child) => loop {
                let started = std::time::Instant::now();
                let status = child.try_wait();
                let running = matches!(status, Ok(None));
                let stop = || unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                if !running {
                    stop();
                }
                let sig = SIGNAL.load(Ordering::Relaxed);
                let failure = match usage(&unit, &roots) {
                    _ if status.is_err() => Some((74, "wait_failed")),
                    Err(_) => Some((74, "measurement_failed")),
                    Ok(n) if n > budget => Some((74, "output_budget_exceeded")),
                    _ if sig != 0 => Some((128 + sig, "interrupted")),
                    _ => None,
                };
                if failure.is_some() || !running {
                    if running {
                        stop();
                    }
                    let Ok(exit) = child.wait() else {
                        break (74, "wait_failed");
                    };
                    let code = exit.code().unwrap_or(128 + exit.signal().unwrap_or(0));
                    break failure.unwrap_or((code, "exited"));
                }
                sleep(Duration::from_millis(500).max(started.elapsed() * 4));
            },
            Err(_) => (74, "spawn_failed"),
        };
        let receipt = json!({"event":"finished","id":id,"reason":reason,"child_status":code,
            "reconciled":!matches!(reason,"measurement_failed"|"wait_failed"),"claim":claim});
        save(&dir.join(&id), &receipt)?;
        writeln!(out, "{receipt}")?;
        Ok(code as u8)
    }
}

#[cfg(test)]
#[path = "../tests/unit/capacity.rs"]
mod tests;
