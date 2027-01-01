use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
mod ffi {
    pub const LOCK_EX: i32 = 2;
    pub const LOCK_NB: i32 = 4;
    pub const SIGINT: i32 = 2;
    pub const SIGTERM: i32 = 15;
    pub const SIGKILL: i32 = 9;
    #[cfg(target_os = "macos")]
    pub const O_NOFOLLOW: i32 = 0x100;
    #[cfg(not(target_os = "macos"))]
    pub const O_NOFOLLOW: i32 = 0x20000;
    extern "C" {
        pub fn geteuid() -> u32;
        pub fn flock(fd: i32, op: i32) -> i32;
        pub fn kill(pid: i32, sig: i32) -> i32;
        pub fn signal(sig: i32, handler: usize) -> usize;
        pub fn dup(fd: i32) -> i32;
        pub fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    }
}
const RESERVE: u64 = 10 << 30;
const FLOOR: i64 = 4 * 3600;
const BACKUP: i64 = 48 * 3600;
static SIGNAL: AtomicI32 = AtomicI32::new(0);
extern "C" fn on_signal(s: i32) {
    SIGNAL.store(s, Ordering::Relaxed);
}
fn euid() -> u32 {
    unsafe { ffi::geteuid() }
}
fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}
fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, m)
}
fn state_dir() -> io::Result<PathBuf> {
    let p = std::env::var_os("DISK_MAGICIAN_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".disk_magician_state")
        });
    if !p.is_absolute() {
        return Err(io::Error::other("state dir not absolute"));
    }
    Ok(p)
}
fn private_dir(path: &Path) -> io::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => {
            fs::DirBuilder::new().mode(0o700).create(path)?;
            fs::symlink_metadata(path)?
        }
    };
    if m.is_dir() && m.uid() == euid() && m.mode() & 0o077 == 0 {
        Ok(())
    } else {
        Err(io::Error::other("unsafe private dir"))
    }
}
fn private_file(path: &Path, write: bool, create: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(write).create(create).mode(0o600);
    let f = o.custom_flags(ffi::O_NOFOLLOW).open(path)?;
    let m = f.metadata()?;
    if m.is_file() && m.uid() == euid() && m.mode() & 0o077 == 0 {
        Ok(f)
    } else {
        Err(io::Error::other("unsafe private file"))
    }
}
fn read_json(path: &Path) -> io::Result<Option<Value>> {
    match private_file(path, false, false) {
        Ok(f) => {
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
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), now_ns()));
    let mut o = OpenOptions::new();
    o.write(true).create_new(true).mode(0o600);
    let mut f = o.custom_flags(ffi::O_NOFOLLOW).open(&tmp)?;
    f.write_all(&serde_json::to_vec(value).map_err(io::Error::other)?)?;
    f.sync_all()?;
    fs::rename(&tmp, path)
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
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".config/disk-magician/config.json")
        });
    let cfg: Value = if cfg_path.is_file() {
        serde_json::from_str(&fs::read_to_string(&cfg_path)?).map_err(io::Error::other)?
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
        return Err(io::Error::other("bad Scratch mountpoint"));
    }
    let Some(reg) = read_json(&state_dir()?.join("volumes/registry.json"))? else {
        return Ok(None);
    };
    let Some(entry) = reg["volumes"].get("scratch") else {
        return Ok(None);
    };
    let valid = reg["schema_version"].as_u64() == Some(1)
        && entry["state"] == "active"
        && entry["mountpoint"].as_str().map(Path::new) == Some(mount)
        && entry["quota_bytes"].as_u64().is_some();
    if !valid {
        return Err(io::Error::other("Scratch registry mismatch"));
    }
    let meta = fs::symlink_metadata(mount)?;
    if !meta.is_dir() || fs::canonicalize(mount)? != mount {
        return Err(io::Error::other("Scratch unavailable"));
    }
    Ok(Some(mount.to_path_buf()))
}
fn free_bytes(path: &Path) -> io::Result<u64> {
    let out = Command::new("df").args(["-kP"]).arg(path).output()?;
    if !out.status.success() {
        return Err(io::Error::other("df failed"));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let kib: u64 = text
        .lines()
        .nth(1)
        .and_then(|r| r.split_whitespace().nth(3))
        .and_then(|x| x.parse().ok())
        .ok_or_else(|| io::Error::other("df output invalid"))?;
    Ok(kib.saturating_mul(1024))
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
    let file = private_file(&dir.join("ledger.lock"), true, true)?;
    if unsafe { ffi::flock(file.as_raw_fd(), ffi::LOCK_EX) } != 0 {
        return Err(io::Error::other("ledger lock failed"));
    }
    Ok((file, dir.join("ledger.json")))
}
fn load(path: &Path) -> io::Result<Vec<Value>> {
    let v = read_json(path)?.unwrap_or_else(|| json!({"claims": []}));
    Ok(v["claims"].as_array().cloned().unwrap_or_default())
}
fn active(path: &Path) -> io::Result<Vec<Value>> {
    let (mut rows, mut out) = (load(path)?, Vec::new());
    for row in &mut rows {
        if row["status"] != "active" {
            continue;
        }
        let pid = row["pid"].as_u64().unwrap_or(0) as u32;
        if pid > 1 && process_start(pid).as_deref() == row["start"].as_str() {
            out.push(row.clone());
        } else {
            row["status"] = json!("interrupted");
        }
    }
    atomic_json(path, &json!({"claims": rows}))?;
    Ok(out)
}
fn output_used(c: &Value) -> Option<u64> {
    let root = PathBuf::from(c["root"].as_str()?);
    let m = fs::symlink_metadata(&root).ok()?;
    if !m.is_dir() || m.dev() != c["root_dev"].as_u64()? || m.ino() != c["root_ino"].as_u64()? {
        return None;
    }
    let mut pending = vec![root];
    if let Some(b) = c["build_root"].as_str().map(PathBuf::from) {
        let bm = fs::symlink_metadata(&b).ok()?;
        if bm.dev() != c["build_dev"].as_u64()? || bm.ino() != c["build_ino"].as_u64()? {
            return None;
        }
        pending.push(b);
    }
    let (mut seen, mut total) = (HashSet::new(), 0u64);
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
            for e in fs::read_dir(&path).ok()? {
                pending.push(e.ok()?.path());
            }
        } else if meta.is_file() && seen.insert((meta.dev(), meta.ino())) {
            total = total.saturating_add(meta.blocks().saturating_mul(512));
        }
    }
    Some(total)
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
    _mem: u64,
    _suite: bool,
) -> io::Result<Result<(Value, u32), Value>> {
    let (_lock, ledger_path) = lock_ledger()?;
    let claims = active(&ledger_path)?;
    let Some(scratch) = scratch_mount()? else {
        return Ok(Err(defer("scratch", "measurement_failed", json!({}))));
    };
    let free = free_bytes(&scratch)?;
    let committed: u64 = claims
        .iter()
        .filter(|c| {
            c["root"]
                .as_str()
                .is_some_and(|p| Path::new(p).starts_with(&scratch))
        })
        .map(|c| {
            c["budget"]
                .as_u64()
                .unwrap_or(0)
                .saturating_sub(output_used(c).unwrap_or(0))
        })
        .sum();
    let available = free.saturating_sub(RESERVE).saturating_sub(committed);
    if budget > available {
        return Ok(Err(defer(
            "disk",
            "insufficient_disk_capacity",
            json!({
                "requested": budget, "free": free, "reserve": RESERVE, "committed": committed,
                "available": available, "shortfall": budget.saturating_sub(available)
            }),
        )));
    }
    let pid = std::process::id();
    let start =
        process_start(pid).ok_or_else(|| io::Error::other("process identity unavailable"))?;
    let nonce = now_ns();
    let rname = repo.file_name().and_then(|s| s.to_str()).unwrap_or("repo");
    let base = scratch
        .join("runs")
        .join(format!("{}", now_ns() / 86_400_000_000_000))
        .join(rname)
        .join(format!("{purpose}-{pid}-{nonce}"));
    let stem = base.file_name().unwrap().to_string_lossy();
    let root = base.with_file_name(format!("{stem}-run"));
    let build_root = (kind == "evidence").then(|| base.with_file_name(format!("{stem}-build")));
    for dir in std::iter::once(&root).chain(build_root.iter()) {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let (rm, bm) = (
        fs::symlink_metadata(&root)?,
        build_root.as_ref().map(fs::symlink_metadata).transpose()?,
    );
    let granted = workers.max(1).min(1);
    let claim = json!({
        "id": format!("run-{pid}"), "generation": format!("{pid}-{nonce}"), "pid": pid,
        "start": start, "uid": euid(), "root": root, "build_root": build_root, "budget": budget,
        "kind": kind, "purpose": purpose, "heavy": kind != "scratch", "suite": kind == "test",
        "workers": granted, "root_dev": rm.dev(), "root_ino": rm.ino(),
        "build_dev": bm.as_ref().map(|m| m.dev()), "build_ino": bm.as_ref().map(|m| m.ino()),
        "status": "active"
    });
    let mut rows = load(&ledger_path)?;
    rows.push(claim.clone());
    atomic_json(&ledger_path, &json!({"claims": rows}))?;
    Ok(Ok((claim, granted)))
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let (cmd, result) = match args.first()?.to_str()? {
        "run" => ("run", run_cmd(&args[1..])),
        "cleanup" => ("cleanup", cleanup(&args[1..])),
        _ => return None,
    };
    Some(match result {
        Ok(c) => ExitCode::from(c),
        Err(e) => {
            eprintln!("diskm {cmd}: {e}");
            ExitCode::from(if e.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                1
            })
        }
    })
}
fn run_cmd(args: &[OsString]) -> io::Result<u8> {
    let split = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| bad("missing -- COMMAND"))?;
    let argv = &args[split + 1..];
    if argv.is_empty() {
        return Err(bad("missing command"));
    }
    let mut f = HashMap::new();
    let mut it = args[..split].iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        f.insert(
            k.to_str().ok_or_else(|| bad("bad option"))?.to_owned(),
            v.clone(),
        );
    }
    let val = |k: &str| f.get(k).and_then(|v| v.to_str());
    let copy = unsafe {
        ffi::dup(
            val("--receipt-fd")
                .and_then(|s| s.parse().ok())
                .unwrap_or(2),
        )
    };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut out = unsafe { File::from_raw_fd(copy) };
    let budget = val("--budget-bytes")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|b| *b > 0)
        .unwrap_or(0);
    if budget == 0 {
        writeln!(
            &mut out,
            "{}",
            json!({"event":"deferred","reason":"budget_required"})
        )?;
        return Ok(75);
    }
    let kind = val("--kind").ok_or_else(|| bad("missing kind"))?;
    if !matches!(kind, "build" | "evidence" | "test" | "scratch") {
        return Err(bad("unsupported kind"));
    }
    let purpose = val("--purpose").ok_or_else(|| bad("missing purpose"))?;
    let workers: u32 = 1;
    let repo = fs::canonicalize(f.get("--repo").ok_or_else(|| bad("missing repo"))?)?;
    if std::env::var_os("DISKM_MANAGED_RUN").is_some() {
        writeln!(
            &mut out,
            "{}",
            json!({"event":"deferred","reason":"nested_parent_unverified"})
        )?;
        return Ok(75);
    }
    let (claim, granted) = match admit(&repo, budget, kind, purpose, workers, 0, false)? {
        Ok(v) => v,
        Err(r) => {
            writeln!(&mut out, "{r}")?;
            return Ok(75);
        }
    };
    writeln!(
        &mut out,
        "{}",
        json!({"event": "admitted", "id": claim["id"], "generation": claim["generation"], "root": claim["root"], "build_root": claim["build_root"], "budget": budget, "workers": granted, "requested_workers": workers, "kind": kind, "purpose": purpose})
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
    let (id, generation) = (
        claim["id"].as_str().unwrap_or(""),
        claim["generation"].as_str().unwrap_or(""),
    );
    let _ = atomic_json(
        &receipt(id)?,
        &json!({"event": "terminal", "id": id, "generation": generation, "status": outcome, "child_status": code}),
    );
    unsafe {
        ffi::signal(ffi::SIGINT, prev.0);
        ffi::signal(ffi::SIGTERM, prev.1);
    }
    let (_, ledger_path) = lock_ledger()?;
    let mut rows = load(&ledger_path)?;
    for row in &mut rows {
        if row["id"] == id && row["generation"] == generation && row["status"] == "active" {
            row["status"] = json!(outcome);
        }
    }
    atomic_json(&ledger_path, &json!({"claims": rows}))?;
    result
}
fn receipt(id: &str) -> io::Result<PathBuf> {
    let dir = state_dir()?.join("run-admission/receipts");
    private_dir(&dir)?;
    Ok(dir.join(format!("{id}.json")))
}
fn supervise(
    argv: &[OsString],
    claim: &Value,
    budget: u64,
    granted: u32,
    out: &mut File,
) -> io::Result<u8> {
    let root = PathBuf::from(claim["root"].as_str().unwrap_or(""));
    let build = claim["build_root"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.clone());
    let id = claim["id"].as_str().unwrap_or("");
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.env("OUTPUT_ROOT", &root)
        .env("DISKM_BUILD_ROOT", &build)
        .env("DISKM_BUDGET_BYTES", budget.to_string())
        .env("DISKM_MANAGED_RUN", "1")
        .env("DISKM_PARENT_PID", std::process::id().to_string())
        .env("DISKM_WORKERS", granted.to_string())
        .env("CARGO_BUILD_JOBS", granted.to_string())
        .env("DISKM_KIND", claim["kind"].as_str().unwrap_or(""))
        .env("DISKM_PURPOSE", claim["purpose"].as_str().unwrap_or(""));
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = atomic_json(
                &receipt(id)?,
                &json!({"event":"terminal","id":id,"status":"spawn_failed"}),
            );
            return Err(e);
        }
    };
    let pgid = child.id();
    loop {
        let sig = SIGNAL.load(Ordering::Relaxed);
        if sig != 0 {
            stop_group(pgid);
            let _ = child.wait();
            writeln!(
                out,
                "{}",
                json!({"event":"finished","id":id,"child_status":128 + sig as u8,"reason":"interrupted"})
            )?;
            return Ok(128u8.saturating_add(sig as u8));
        }
        if let Some(status) = child.try_wait()? {
            stop_group(pgid);
            let code = status.code().unwrap_or(128).clamp(0, 255) as u8;
            writeln!(
                out,
                "{}",
                json!({"event":"finished","id":id,"child_status":code,"reason":null})
            )?;
            return Ok(code);
        }
        let Some(used) = output_used(claim) else {
            stop_group(pgid);
            let _ = child.wait();
            let _ = atomic_json(
                &receipt(id)?,
                &json!({"event":"terminal","id":id,"status":"measurement_failed"}),
            );
            return Ok(74);
        };
        if used > budget {
            stop_group(pgid);
            let _ = child.wait();
            writeln!(
                out,
                "{}",
                json!({"event":"finished","id":id,"child_status":74,"reason":"output_budget_exceeded"})
            )?;
            return Ok(74);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
fn tree_state(root: &Path) -> io::Result<(String, Option<i64>, bool, bool)> {
    use std::hash::{Hash, Hasher};
    let (mut files, mut stack, mut inc, mut mixed) =
        (Vec::new(), vec![root.to_path_buf()], false, false);
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            inc = true;
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            mixed |= e.file_name() == ".git" || e.file_name() == ".diskm-ballast";
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() && !m.file_type().is_symlink() => stack.push(p),
                Ok(m) if m.file_type().is_symlink() || m.is_file() => files.push(p),
                Err(_) => inc = true,
                _ => {}
            }
        }
    }
    files.sort();
    let (mut newest, mut h) = (
        None::<i64>,
        std::collections::hash_map::DefaultHasher::new(),
    );
    for p in &files {
        p.strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .hash(&mut h);
        let Ok(m) = fs::symlink_metadata(p) else {
            inc = true;
            continue;
        };
        newest = Some(newest.map_or(m.mtime(), |o| o.max(m.mtime())));
        m.len().hash(&mut h);
        if m.is_file() {
            match fs::read(p) {
                Ok(d) if d.len() <= 16 << 20 => d.hash(&mut h),
                _ => inc = true,
            }
        }
    }
    Ok((format!("{:016x}", h.finish()), newest, inc, mixed))
}
fn stage_unit(unit: &Path, tx: &str, scratch: &Path, dev: u64, ino: u64) -> io::Result<Value> {
    let staging = scratch.join(".diskm-retired");
    private_dir(&staging)?;
    let dest = staging.join(tx);
    let journal = state_dir()?.join("transactions");
    private_dir(&journal)?;
    let jpath = journal.join(format!("{tx}.json"));
    atomic_json(
        &jpath,
        &json!({"tx":tx,"path":unit,"device":dev,"inode":ino,"state":"intent"}),
    )?;
    fs::rename(unit, &dest)?;
    let moved = fs::symlink_metadata(&dest)?;
    if moved.dev() != dev || moved.ino() != ino {
        return Err(io::Error::other("identity changed"));
    }
    let line = format!(
        "{}\tdiskm\tretire_unit\t0\t{}\tstaged={} tx={tx}\n",
        (now_ns() / 1_000_000_000) as i64,
        unit.display(),
        dest.display()
    );
    let log = match std::env::var_os("DISK_MAGICIAN_DELETION_LOG").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(
            if cfg!(target_os = "linux") {
                ".local/state/disk-magician/deletions.log"
            } else {
                "Library/Logs/disk-magician-deletions.log"
            },
        ),
    };
    if let Some(p) = log.parent() {
        fs::create_dir_all(p)?;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).append(true).create(true).mode(0o600);
    let mut lf = opts.custom_flags(ffi::O_NOFOLLOW).open(&log)?;
    lf.write_all(line.as_bytes())?;
    lf.sync_all()?;
    atomic_json(
        &jpath,
        &json!({
            "tx": tx, "path": unit, "staged": dest, "state": "retired_pending",
            "credited_removal": false
        }),
    )?;
    Ok(json!({
        "tx": tx, "result": "retired_pending", "credited_removal": false,
        "staged": dest, "recovery_retained": true
    }))
}
fn cleanup(args: &[OsString]) -> io::Result<u8> {
    let (mut manifest, mut limit, mut root) = (None, 128usize, None);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].to_str().ok_or_else(|| bad("non-utf8"))?;
        let next = || {
            args.get(i + 1)
                .and_then(|v| v.to_str())
                .ok_or_else(|| bad("missing value"))
        };
        match a {
            "--root" => {
                root = Some(PathBuf::from(next()?));
                i += 2;
            }
            "--manifest" => {
                manifest = Some(PathBuf::from(next()?));
                i += 2;
            }
            "--max-entries" => {
                limit = next()?.parse().map_err(|_| bad("bad max"))?;
                i += 2;
            }
            _ => return Err(bad("unsupported option")),
        }
    }
    let scratch = scratch_mount()?.ok_or_else(|| io::Error::other("scratch unavailable"))?;
    let root = fs::canonicalize(root.ok_or_else(|| bad("missing root"))?)?;
    if !root.starts_with(&scratch) {
        return Err(io::Error::other("root outside Scratch"));
    }
    let dir = state_dir()?.join("cleanup");
    private_dir(&dir)?;
    let lockf = private_file(&dir.join("worker.lock"), true, true)?;
    if unsafe { ffi::flock(lockf.as_raw_fd(), ffi::LOCK_EX | ffi::LOCK_NB) } != 0 {
        println!(
            "{}",
            json!({"command":"cleanup","workers":1,"result":"already_running"})
        );
        return Ok(0);
    }
    let _ = unsafe { ffi::setpriority(0, 0, 15) };
    let cp_path = dir.join("cursor.json");
    let saved = read_json(&cp_path)?;
    let saved_index = saved
        .as_ref()
        .and_then(|v| v["index"].as_u64())
        .unwrap_or(0) as usize;
    let mut entries: Vec<PathBuf> = saved
        .as_ref()
        .and_then(|v| v["entries"].as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|e| e.as_str().map(PathBuf::from))
        .collect();
    if entries.is_empty() && saved_index == 0 {
        entries = fs::read_dir(&root)?.flatten().map(|e| e.path()).collect();
        entries.sort();
    }
    let doc = manifest.as_deref().map(read_json).transpose()?.flatten();
    let (mut index, mut processed, mut retired, mut held) =
        (saved_index, 0usize, Vec::new(), Vec::new());
    while index < entries.len() && processed < limit {
        let unit = entries[index].clone();
        index += 1;
        processed += 1;
        let Ok(meta) = fs::symlink_metadata(&unit) else {
            held.push(unit);
            continue;
        };
        let Ok((digest, newest, inc, mixed)) = tree_state(&unit) else {
            held.push(unit);
            continue;
        };
        let age = (now_ns() / 1_000_000_000) as i64 - newest.unwrap_or(0);
        let backup_ok = doc
            .as_ref()
            .and_then(|d| d.get(unit.to_string_lossy().as_ref()).cloned())
            .is_some_and(|v| v["digest"] == digest);
        if inc || mixed || age < FLOOR || (age <= BACKUP && !backup_ok) {
            held.push(unit);
            continue;
        }
        let tx = format!("retire-{}-{}", std::process::id(), now_ns());
        match stage_unit(&unit, &tx, &scratch, meta.dev(), meta.ino()) {
            Ok(v) => retired.push(v),
            Err(_) => held.push(unit),
        }
    }
    atomic_json(&cp_path, &json!({"index":index,"total":entries.len()}))?;
    let report = json!({
        "schema_version": 1, "command": "cleanup", "clean": true, "workers": 1,
        "low_priority": true, "entries_this_slice": processed, "entries_total": entries.len(),
        "result": if index >= entries.len() { "completed" } else { "partial" }, "retired": retired,
        "held": held, "credited_bytes": 0, "physical_deletion": false
    });
    println!("{report}");
    Ok(if index >= entries.len() { 0 } else { 75 })
}
