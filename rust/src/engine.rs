use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
mod ffi {
    pub const LOCK_EX: i32 = 2;
    pub const O_NOFOLLOW: i32 = 0x100;
    pub const SIGINT: i32 = 2;
    pub const SIGTERM: i32 = 15;
    extern "C" {
        pub fn getunsafe { ffi::geteuid() } -> u32;
        pub fn flock(fd: i32, op: i32) -> i32;
        pub fn kill(pid: i32, sig: i32) -> i32;
        pub fn signal(sig: i32, handler: usize) -> usize;
        pub fn fcntl(fd: i32, cmd: i32, arg: i32) -> i32;
    }
}
const RESERVE: u64 = 10 << 30;
static SIGNAL: AtomicI32 = AtomicI32::new(0);
extern "C" fn on_signal(signal: i32) {
    SIGNAL.store(signal, Ordering::Relaxed);
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}
fn now_secs() -> i64 {
    (now_ns() / 1_000_000_000) as i64
}
fn home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME unavailable"))
}
fn state_dir() -> io::Result<PathBuf> {
    let var = std::env::var_os("DISK_MAGICIAN_STATE_DIR").filter(|v| !v.is_empty());
    let path = var
        .map(PathBuf::from)
        .unwrap_or_else(|| home().unwrap_or_default().join(".disk_magician_state"));
    if !path.is_absolute() {
        return Err(io::Error::other("state dir must be absolute"));
    }
    Ok(path)
}
fn private_dir(path: &Path) -> io::Result<()> {
    let ok = |m: &fs::Metadata| m.is_dir() && m.uid() == unsafe { ffi::geteuid() } && m.mode() & 0o077 == 0;
    match fs::symlink_metadata(path) {
        Ok(m) if ok(&m) => Ok(()),
        Ok(_) => Err(io::Error::other("unsafe private dir")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(p) = path.parent() {
                fs::create_dir_all(p)?;
            }
            let made = fs::DirBuilder::new().mode(0o700).create(path);
            if let Err(e) = made {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
            let m = fs::symlink_metadata(path)?;
            if ok(&m) {
                Ok(())
            } else {
                Err(io::Error::other("unsafe private dir"))
            }
        }
        Err(e) => Err(e),
    }
}
fn open_private(path: &Path, write: bool, create: bool) -> io::Result<File> {
    let opts = OpenOptions::new()
        .read(true)
        .write(write)
        .create(create)
        .mode(0o600);
    let file = opts.custom_flags(ffi::O_NOFOLLOW).open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != unsafe { ffi::geteuid() } || m.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe private file"));
    }
    Ok(file)
}
fn read_json(path: &Path) -> io::Result<Option<Value>> {
    match open_private(path, false, false) {
        Ok(mut f) => {
            let mut text = String::new();
            f.take(64 << 20).read_to_string(&mut text)?;
            serde_json::from_str(&text)
                .map(Some)
                .map_err(io::Error::other)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
fn atomic_json(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), now_ns()));
    let opts = OpenOptions::new().write(true).create_new(true).mode(0o600);
    let mut file = opts.custom_flags(ffi::O_NOFOLLOW).open(&tmp)?;
    file.write_all(&serde_json::to_vec(value).map_err(io::Error::other)?)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}
fn lock(file: &File) -> bool {
    unsafe { ffi::flock(file.as_raw_fd(), ffi::LOCK_EX) == 0 }
}
fn stop_group(pgid: u32) {
    if pgid <= 1 {
        return;
    }
    unsafe { ffi::kill(-(pgid as i32), ffi::SIGTERM) };
    std::thread::sleep(Duration::from_millis(300));
    unsafe { ffi::kill(-(pgid as i32), ffi::SIGKILL) };
}
fn scratch_mount() -> io::Result<Option<PathBuf>> {
    let cfg_path = std::env::var_os("DISK_MAGICIAN_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            home()
                .unwrap_or_default()
                .join(".config/disk-magician/config.json")
        });
    let cfg: Value = if cfg_path.is_file() {
        serde_json::from_str(&fs::read_to_string(cfg_path)?).map_err(io::Error::other)?
    } else {
        json!({})
    };
    let Some(mount) = cfg["volumes"]["classes"]["scratch"]["mountpoint"]
        .as_str()
        .map(Path::new)
    else {
        return Ok(None);
    };
    if !mount.is_absolute() || mount == Path::new("/") {
        return Err(io::Error::other("invalid Scratch mountpoint"));
    }
    let Some(reg) = read_json(&state_dir()?.join("volumes/registry.json"))? else {
        return Ok(None);
    };
    if reg["schema_version"].as_u64() != Some(1) {
        return Err(io::Error::other("invalid Scratch registry"));
    }
    let Some(entry) = reg["volumes"].get("scratch") else {
        return Ok(None);
    };
    let same = entry["mountpoint"].as_str().map(Path::new) == Some(mount);
    if entry["state"] != "active" || !same || entry["quota_bytes"].as_u64().is_none() {
        return Err(io::Error::other("Scratch registry mismatch"));
    }
    let meta = fs::symlink_metadata(mount)?;
    if !meta.is_dir() || fs::canonicalize(mount)? != mount {
        return Err(io::Error::other("Scratch mount unavailable"));
    }
    Ok(Some(mount.to_path_buf()))
}
fn free_bytes(path: &Path) -> io::Result<u64> {
    let out = Command::new("df").args(["-kP"]).arg(path).output()?;
    if !out.status.success() {
        return Err(io::Error::other("df failed"));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let row = text
        .lines()
        .nth(1)
        .ok_or_else(|| io::Error::other("df missing"))?;
    let raw = row
        .split_whitespace()
        .nth(3)
        .ok_or_else(|| io::Error::other("df short"))?;
    let kib: u64 = raw.parse().map_err(|_| io::Error::other("df invalid"))?;
    Ok(kib.saturating_mul(1024))
}
fn probe_idle() -> io::Result<f64> {
    let read = || -> io::Result<(u64, u64)> {
        let text = if cfg!(target_os = "macos") {
            let out = Command::new("/usr/sbin/sysctl")
                .args(["-n", "kern.cp_time"])
                .output()?;
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            fs::read_to_string("/proc/stat")?
                .lines()
                .find(|l| l.starts_with("cpu "))
                .unwrap_or("")
                .to_owned()
        };
        let v: Vec<u64> = text
            .split_whitespace()
            .filter_map(|x| x.parse().ok())
            .collect();
        if v.len() < 4 {
            return Err(io::Error::other("cpu probe unavailable"));
        }
        let idle = if cfg!(target_os = "macos") {
            v[3]
        } else {
            v[3] + v.get(4).copied().unwrap_or(0)
        };
        Ok((v.iter().sum::<u64>() - idle, v.iter().sum::<u64>()))
    };
    let (b1, t1) = read()?;
    std::thread::sleep(Duration::from_millis(100));
    let (b2, t2) = read()?;
    let dt = t2.saturating_sub(t1);
    if dt == 0 {
        return Err(io::Error::other("cpu ticks did not advance"));
    }
    Ok(dt.saturating_sub(b2.saturating_sub(b1)) as f64 * 100.0 / dt as f64)
}
fn probe_memory() -> (String, u64) {
    if cfg!(target_os = "macos") {
        let out = Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
            .ok();
        let level = out
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        let p = match level.as_str() {
            "1" => "normal",
            "2" => "warn",
            "4" => "critical",
            _ => "unknown",
        };
        return (p.into(), u64::MAX);
    }
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let value = |key: &str| -> u64 {
        text.lines()
            .find_map(|l| {
                let (name, v) = l.split_once(':')?;
                (name == key)
                    .then(|| v.split_whitespace().next()?.parse().ok())
                    .flatten()
            })
            .unwrap_or(0)
    };
    let (total, avail) = (value("MemTotal"), value("MemAvailable"));
    let p = if total == 0 {
        "unknown"
    } else if avail < total / 20 {
        "critical"
    } else if avail < total / 10 {
        "warn"
    } else {
        "normal"
    };
    (p.into(), avail * 1024)
}
fn process_start(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}
fn lock_ledger() -> io::Result<(File, PathBuf)> {
    let dir = state_dir()?.join("run-admission");
    private_dir(&dir)?;
    let file = open_private(&dir.join("ledger.lock"), true, true)?;
    if !lock(&file) {
        return Err(io::Error::other("ledger lock failed"));
    }
    Ok((file, dir.join("ledger.json")))
}
fn load(path: &Path) -> io::Result<Vec<Value>> {
    let v = read_json(path)?.unwrap_or_else(|| json!({"claims": []}));
    Ok(v["claims"].as_array().cloned().unwrap_or_default())
}
fn active(path: &Path) -> io::Result<Vec<Value>> {
    let mut active = Vec::new();
    let mut kept = Vec::new();
    for row in load(path)? {
        if row["status"] != "active" {
            kept.push(row);
            continue;
        }
        let pid = row["pid"].as_u64().unwrap_or(0) as u32;
        let start = row["start"].as_str().unwrap_or("");
        if pid > 1 && process_start(pid).as_deref() == Some(start) {
            active.push(row.clone());
            kept.push(row);
        } else {
            let mut r = row;
            r["status"] = json!("interrupted");
            kept.push(r);
        }
    }
    atomic_json(path, &json!({"claims": kept}))?;
    Ok(active)
}
fn output_used(c: &Value) -> Option<u64> {
    let root = PathBuf::from(c["root"].as_str()?);
    let meta = fs::symlink_metadata(&root).ok()?;
    if !meta.is_dir()
        || meta.dev() != c["root_dev"].as_u64().unwrap_or(0)
        || meta.ino() != c["root_ino"].as_u64().unwrap_or(0)
    {
        return None;
    }
    let (mut seen, mut total) = (HashSet::new(), 0u64);
    let mut pending = vec![root];
    if let Some(b) = c["build_root"].as_str().map(PathBuf::from) {
        let m = fs::symlink_metadata(&b).ok()?;
        if m.dev() != c["build_dev"].as_u64().unwrap_or(0)
            || m.ino() != c["build_ino"].as_u64().unwrap_or(0)
        {
            return None;
        }
        pending.push(b);
    }
    while let Some(path) = pending.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            for entry in fs::read_dir(&path).ok()? {
                pending.push(entry.ok()?.path());
            }
        } else if meta.is_file() && seen.insert((meta.dev(), meta.ino())) {
            total = total.saturating_add(meta.blocks().saturating_mul(512));
        }
    }
    Some(total)
}
fn remaining(c: &Value) -> u64 {
    let budget = c["budget"].as_u64().unwrap_or(0);
    match output_used(c) {
        Some(u) if u <= budget => budget - u,
        _ => budget,
    }
}
fn defer(resource: &str, reason: &str, extra: Value) -> Value {
    let mut v =
        json!({"event":"deferred","limiting_resource":resource,"reason":reason,"workers":0});
    if let (Some(o), Some(p)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in p {
            o.insert(k.clone(), x.clone());
        }
    }
    v
}
fn admit(
    repo: &Path,
    budget: u64,
    kind: &str,
    purpose: &str,
    workers: u32,
    mem: u64,
    suite: bool,
) -> io::Result<Result<(Value, u32), Value>> {
    let idle = probe_idle()?;
    let (pressure, mem_avail) = probe_memory();
    let (_lock, ledger_path) = lock_ledger()?;
    let claims = active(&ledger_path)?;
    let Some(scratch) = scratch_mount()? else {
        return Ok(Err(defer("scratch", "measurement_failed", json!({}))));
    };
    let heavy = kind != "scratch";
    let count = |field: &str| {
        claims
            .iter()
            .filter(|c| c[field].as_bool().unwrap_or(false))
            .count() as u32
    };
    let (hcount, scount) = (count("heavy"), count("suite"));
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    if heavy && idle < 10.0 {
        return Ok(Err(defer(
            "cpu",
            "cpu_idle_below_10_percent",
            json!({"idle_percent": idle}),
        )));
    }
    if heavy && idle < 25.0 && hcount >= 2 {
        return Ok(Err(defer(
            "cpu",
            "cpu_heavy_jobs_at_limit",
            json!({"idle_percent": idle, "committed": hcount, "limit": 2}),
        )));
    }
    if heavy && (suite || kind == "test") && idle < 25.0 && scount >= 1 {
        return Ok(Err(defer(
            "test_slots",
            "test_suite_already_running",
            json!({"idle_percent": idle, "committed": scount, "limit": 1}),
        )));
    }
    if heavy && pressure == "critical" {
        return Ok(Err(defer("memory", "memory_pressure_critical", json!({}))));
    }
    if heavy && mem > 0 {
        if let Some(avail) = mem_avail {
            if mem.saturating_add(mem * claims.len() as u64) > avail {
                return Ok(Err(
                    json!({"event":"deferred","limiting_resource":"memory","reason":"memory_commitment_exceeds_available","workers":0}),
                ));
            }
        }
    }
    let free = free_bytes(&scratch)?;
    let committed: u64 = claims
        .iter()
        .filter(|c| {
            c["root"]
                .as_str()
                .is_some_and(|p| Path::new(p).starts_with(&scratch))
        })
        .map(remaining)
        .sum();
    let available = free.saturating_sub(RESERVE).saturating_sub(committed);
    if budget > available {
        return Ok(Err(defer(
            "disk",
            "insufficient_disk_capacity",
            json!({"requested":budget,"free":free,"reserve":RESERVE,"committed":committed,"available":available,"shortfall":budget.saturating_sub(available)}),
        )));
    }
    let pid = std::process::id();
    let start =
        process_start(pid).ok_or_else(|| io::Error::other("process identity unavailable"))?;
    let nonce = now_ns();
    let rname = repo.file_name().and_then(|s| s.to_str()).unwrap_or("repo");
    let base = scratch
        .join("runs")
        .join(format!("{}", now_secs() / 86400))
        .join(rname)
        .join(format!("{purpose}-{pid}-{nonce}"));
    let stem = base.file_name().unwrap().to_string_lossy();
    let root = base.with_file_name(format!("{}-run", stem));
    let build_root = if kind == "evidence" {
        Some(base.with_file_name(format!("{}-build", stem)))
    } else {
        None
    };
    for dir in std::iter::once(&root).chain(build_root.iter()) {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let rm = fs::symlink_metadata(&root)?;
    let bm = build_root.as_ref().map(fs::symlink_metadata).transpose()?;
    let cap = if heavy && idle >= 25.0 {
        ((cores as f64) * idle / 100.0).floor().max(1.0) as u32
    } else {
        1
    };
    let granted = workers.max(1).min(cap.max(1));
    let claim = json!({"id":format!("run-{pid}"),"generation":format!("{pid}-{nonce}"),"pid":pid,"start":start,"uid":unsafe { ffi::geteuid() },"root":root,"build_root":build_root,"budget":budget,"kind":kind,"purpose":purpose,"heavy":heavy,"suite":suite || kind == "test","workers":granted,"root_dev":rm.dev(),"root_ino":rm.ino(),"build_dev":bm.as_ref().map(|m| m.dev()),"build_ino":bm.as_ref().map(|m| m.ino()),"status":"active"});
    let mut rows = load(&ledger_path)?;
    rows.push(claim.clone());
    atomic_json(&ledger_path, &json!({"claims": rows}))?;
    Ok(Ok((claim, granted)))
}
fn receipt_path(id: &str) -> io::Result<PathBuf> {
    let dir = state_dir()?.join("run-admission/receipts");
    private_dir(&dir)?;
    Ok(dir.join(format!("{id}.json")))
}
fn finish_claim(ledger_path: &Path, id: &str, generation: &str, status: &str) -> io::Result<()> {
    let mut rows = load(ledger_path)?;
    for row in &mut rows {
        if row["id"] == id && row["generation"] == generation && row["status"] == "active" {
            row["status"] = json!(status);
        }
    }
    atomic_json(ledger_path, &json!({"claims": rows}))
}
fn channel(fd: i32) -> io::Result<File> {
    if fd < 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad fd"));
    }
    let copy = unsafe { ffi::fcntl(fd, 0, 3) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(copy) })
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "run" {
        return None;
    }
    let code = match run_cmd(&args[1..]) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("diskm run: {e}");
            if e.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                74
            }
        }
    };
    Some(ExitCode::from(code))
}
fn run_cmd(args: &[OsString]) -> io::Result<u8> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m);
    let split = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| bad("missing -- COMMAND"))?;
    let argv = &args[split + 1..];
    if argv.is_empty() {
        return Err(bad("missing command"));
    }
    let mut flags = HashMap::new();
    for pair in args[..split].chunks(2) {
        let key = pair[0].to_str().ok_or_else(|| bad("non-utf8 option"))?;
        if pair.len() != 2 {
            return Err(bad("missing option value"));
        }
        if !key.starts_with("--") || flags.insert(key.to_owned(), pair[1].clone()).is_some() {
            return Err(bad("bad option"));
        }
    }
    let val = |k: &str| flags.get(k).and_then(|v| v.to_str());
    let mut out = channel(
        val("--receipt-fd")
            .and_then(|s| s.parse().ok())
            .unwrap_or(2),
    )?;
    let Some(budget) = val("--budget-bytes")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|b| *b > 0)
    else {
        emit(out, json!({"event":"deferred","reason":"budget_required"}))?;
        return Ok(75);
    };
    let kind = val("--kind").ok_or_else(|| bad("missing kind"))?;
    if !matches!(kind, "build" | "evidence" | "test" | "scratch") {
        return Err(bad("unsupported kind"));
    }
    let purpose = val("--purpose").ok_or_else(|| bad("missing purpose"))?;
    let workers: u32 = match val("--workers") {
        Some(w) => w
            .parse()
            .ok()
            .filter(|n: &u32| *n > 0)
            .ok_or_else(|| bad("bad workers"))?,
        None => 1,
    };
    let mem = val("--memory-bytes")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let suite = val("--intent") == Some("test");
    let repo = fs::canonicalize(flags.get("--repo").ok_or_else(|| bad("missing repo"))?)?;
    if std::env::var_os("DISKM_MANAGED_RUN").is_some() {
        emit(
            out,
            json!({"event":"deferred","reason":"nested_parent_unverified"}),
        )?;
        return Ok(75);
    }
    if scratch_mount()?.is_none() {
        emit(
            out,
            json!({"event":"deferred","limiting_resource":"scratch","reason":"measurement_failed"}),
        )?;
        return Ok(75);
    }
    let (claim, granted) = match admit(&repo, budget, kind, purpose, workers, mem, suite)? {
        Ok(v) => v,
        Err(r) => {
            writeln!(out, "{r}")?;
            return Ok(75);
        }
    };
    emit(
        out,
        json!({"event":"admitted","id":claim["id"],"generation":claim["generation"],"root":claim["root"],"build_root":claim["build_root"],"budget":budget,"workers":granted,"requested_workers":workers,"kind":kind,"purpose":purpose}),
    )?;
    let prev = (
        unsafe { ffi::signal(ffi::SIGINT, on_signal as usize) },
        unsafe { ffi::signal(ffi::SIGTERM, on_signal as usize) },
    );
    let result = supervise(argv, &claim, budget, granted, &mut out);
    let code = match &result {
        Ok(c) => *c,
        Err(_) => 74,
    };
    let outcome = match code {
        0 => "completed",
        74 => "output_budget_exceeded",
        _ => "abandoned",
    };
    let id = claim["id"].as_str().unwrap_or("");
    let generation = claim["generation"].as_str().unwrap_or("");
    let receipt = json!({"event":"terminal","id":id,"generation":generation,"status":outcome,"child_status":code});
    let _ = atomic_json(&receipt_path(id)?, &receipt);
    let _ = (unsafe { ffi::signal(ffi::SIGINT, prev.0) }, unsafe {
        ffi::signal(ffi::SIGTERM, prev.1)
    });
    let (_, ledger_path) = lock_ledger()?;
    finish_claim(&ledger_path, id, generation, outcome)?;
    result
}
fn supervise(
    argv: &[OsString],
    claim: &Value,
    budget: u64,
    granted: u32,
    out: &mut File,
) -> io::Result<u8> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    let root = PathBuf::from(claim["root"].as_str().unwrap_or(""));
    let build = claim["build_root"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.clone());
    let envs: Vec<(&str, OsString)> = vec![
        ("OUTPUT_ROOT", root.into_os_string()),
        ("DISKM_BUILD_ROOT", build.into_os_string()),
        ("DISKM_BUDGET_BYTES", budget.to_string().into()),
        ("DISKM_MANAGED_RUN", "1".into()),
        ("DISKM_PARENT_PID", std::process::id().to_string().into()),
        ("DISKM_WORKERS", granted.to_string().into()),
        ("CARGO_BUILD_JOBS", granted.to_string().into()),
        (
            "DISKM_KIND",
            claim["kind"].as_str().unwrap_or("").to_owned().into(),
        ),
        (
            "DISKM_PURPOSE",
            claim["purpose"].as_str().unwrap_or("").to_owned().into(),
        ),
    ];
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    cmd.process_group(0);
    let id = claim["id"].as_str().unwrap_or("");
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = atomic_json(
                &receipt_path(id)?,
                &json!({"event":"terminal","id":id,"status":"spawn_failed","error":e.to_string()}),
            );
            return Err(e);
        }
    };
    let pgid = child.id();
    let mut peak = 0u64;
    loop {
        let sig = SIGNAL.load(Ordering::Relaxed);
        if sig != 0 {
            stop_group(pgid);
            let _ = child.wait();
            emit(
                out,
                json!({"event":"finished","id":id,"child_status":128 + sig as u8,"reason":"interrupted"}),
            )?;
            return Ok(128u8.saturating_add(sig as u8));
        }
        if let Some(status) = child.try_wait()? {
            stop_group(pgid);
            let code = status.code().unwrap_or(128).clamp(0, 255) as u8;
            emit(
                out,
                json!({"event":"finished","id":id,"child_status":code,"peak_bytes":peak,"reason":null}),
            )?;
            return Ok(code);
        }
        match output_used(claim) {
            Ok(used) => {
                peak = peak.max(used);
                if used > budget {
                    stop_group(pgid);
                    let _ = child.wait();
                    emit(
                        out,
                        json!({"event":"finished","id":id,"child_status":74,"peak_bytes":peak,"reason":"output_budget_exceeded"}),
                    )?;
                    return Ok(74);
                }
            }
            Err(error) => {
                stop_group(pgid);
                let _ = child.wait();
                let _ = atomic_json(
                    &receipt_path(id)?,
                    &json!({"event":"terminal","id":id,"status":"measurement_failed","error":error.to_string()}),
                );
                return Ok(74);
            }
        }
        let delay = if peak >= budget.saturating_sub(budget / 10) {
            50
        } else {
            100
        };
        std::thread::sleep(Duration::from_millis(delay));
    }
}
