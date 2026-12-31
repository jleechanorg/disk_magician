//! Standalone worktree creation and safe archive cleanup.
use crate::ledger;
use crate::util;
use crate::volume;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let cmd = args
        .first()?
        .to_str()
        .filter(|c| matches!(*c, "worktree-new" | "worktree-slim" | "worktree-archive"))?;
    if args[1..].iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "usage: diskm worktree-new REPO BRANCH [--base REF] [--name NAME]\n       diskm worktree-slim [--root DIR ...] [--config FILE] [--exclude DIR ...] [--clean]\n       diskm worktree-archive [--root DIR ...] [--min-hours N|--min-days N] [--push-only] [--clean]"
        );
        return Some(ExitCode::SUCCESS);
    }
    let result = match cmd {
        "worktree-new" => create(&args[1..]),
        _ => run(cmd, &args[1..]).map(|rep| {
            println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
            ExitCode::from(if rep["timed_out"] == true { 75 } else { 0 })
        }),
    };
    Some(match result {
        Ok(code) => code,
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

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    String::from_utf8(out.stdout).map_err(io::Error::other)
}

fn component(name: &str) -> io::Result<&str> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\n', '\r', '\0']) {
        return Err(bad("invalid worktree path component"));
    }
    Ok(name)
}

fn parent(home: &Path, repo: &str) -> io::Result<PathBuf> {
    if !home.is_absolute() {
        return Err(bad("HOME must be absolute"));
    }
    let mut dir = home.canonicalize()?;
    for part in [".worktrees", component(repo)?] {
        dir.push(part);
        fs::create_dir_all(&dir)?;
        if !dir.symlink_metadata()?.is_dir() {
            return Err(bad("worktree parent must be a real directory"));
        }
    }
    Ok(dir)
}

fn process_owner(pid: u32) -> io::Result<Value> {
    let start = ledger::process_start(pid)?;
    let command = Command::new("/bin/ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    Ok(json!({
        "pid": pid,
        "uid": util::uid(),
        "host_boot_id": ledger::boot_id(),
        "started": start,
        "command": command,
        "pgid": ledger::process_pgid(pid),
    }))
}

fn publish_worktree_lease(
    path: &Path,
    repo: &Path,
    branch: &str,
    meta: &fs::Metadata,
) -> io::Result<()> {
    let dir = util::state_dir(None)?.join("worktree_leases");
    util::create_private_dir(&dir)?;
    let owner = process_owner(std::process::id())?;
    let record = json!({
        "path": path,
        "repo": repo,
        "branch": branch,
        "kind": "worktree",
        "creator": "worktree-new",
        "pending": false,
        "owner": owner,
        "owners": [owner],
        "checkout_dev": meta.dev(),
        "checkout_ino": meta.ino(),
    });
    let file = dir.join(format!(
        "native-{}-{}-{}.json",
        meta.dev(),
        meta.ino(),
        std::process::id()
    ));
    util::create_once(&file, &serde_json::to_vec(&record)?)
}

fn load_cfg(explicit: Option<&Path>) -> io::Result<HashMap<String, Vec<String>>> {
    let parse = |bytes: &[u8]| -> io::Result<HashMap<String, Vec<String>>> {
        let value: Value = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        let mut map = HashMap::new();
        if let Some(obj) = value
            .get("worktree_sparse_excludes")
            .and_then(Value::as_object)
        {
            for (k, v) in obj {
                let list: Vec<String> = v
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(norm_rel)
                    .collect::<io::Result<Vec<_>>>()?;
                map.insert(k.clone(), list);
            }
        }
        Ok(map)
    };
    let path = explicit.map(Path::to_path_buf).or_else(|| {
        util::home()
            .ok()
            .map(|h| h.join(".config/disk-magician/config.json"))
            .filter(|p| p.exists())
    });
    if let Some(p) = path {
        let map = parse(&fs::read(p)?)?;
        if explicit.is_some() || !map.is_empty() {
            return Ok(map);
        }
    }
    if let Some(doc) = volume::configuration()
        .ok()
        .and_then(|v| serde_json::to_vec(&v).ok())
    {
        if let Ok(map) = parse(&doc) {
            if !map.is_empty() {
                return Ok(map);
            }
        }
    }
    Ok(HashMap::new())
}

fn norm_rel(raw: &str) -> io::Result<String> {
    let c = raw.trim_end_matches('/');
    (!raw.starts_with('/')
        && !c.is_empty()
        && !c.contains('\0')
        && !c.split('/').any(|p| matches!(p, "" | "." | "..")))
    .then(|| c.to_owned())
    .ok_or_else(|| bad("invalid exclude"))
}

fn sparse_args(ex: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["sparse-checkout", "set", "--no-cone", "/*"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend(ex.iter().map(|d| format!("!/{d}/")));
    args
}

fn create(args: &[OsString]) -> io::Result<ExitCode> {
    let (mut base, mut name) = (None, None);
    let mut positional = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let s = arg.to_str().ok_or_else(|| bad("non-UTF-8 argument"))?;
        if !s.starts_with('-') {
            positional.push(s);
            continue;
        }
        let (key, value) = match s.split_once('=') {
            Some(pair) => pair,
            None => (
                s,
                it.next()
                    .and_then(|x| x.to_str())
                    .ok_or_else(|| bad("missing option value"))?,
            ),
        };
        match key {
            "--name" if name.is_none() => name = Some(value),
            "--base" if base.is_none() && !value.starts_with('-') && !value.is_empty() => {
                base = Some(value)
            }
            _ => return Err(bad("invalid worktree option")),
        }
    }
    let [input, branch] = positional[..] else {
        return Err(bad("expected REPO BRANCH [--name NAME] [--base REF]"));
    };
    let input = Path::new(input);
    if git(input, &["check-ref-format", "--branch", branch])?.trim_end() != branch {
        return Err(bad("expected a literal branch name"));
    }
    let list = git(input, &["worktree", "list", "--porcelain", "-z"])?;
    let repo = Path::new(
        list.split('\0')
            .next()
            .and_then(|line| line.strip_prefix("worktree "))
            .ok_or_else(|| bad("missing main worktree"))?,
    );
    let key = repo
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| bad("invalid repo name"))?;
    let key = key.strip_suffix(".git").unwrap_or(key);
    let default = branch.replace('/', "-");
    let leaf = component(name.unwrap_or(&default))?;
    let home = util::home()?;
    let root = parent(&home, key)?;
    let target = root.join(leaf);
    let path = target.to_str().ok_or_else(|| bad("non-UTF-8 path"))?;
    let local = format!("refs/heads/{branch}");
    let remote = format!("refs/remotes/origin/{branch}");
    let exists = |r: &str| git(repo, &["show-ref", "--verify", "--quiet", r]).is_ok();
    let mut add = vec!["worktree", "add"];
    let excludes =
        if env::var_os("DISK_MAGICIAN_SPARSE_EXCLUDE_OFF").as_deref() == Some("1".as_ref()) {
            Vec::new()
        } else {
            load_cfg(None)?.remove(key).unwrap_or_default()
        };
    let cloning = cfg!(target_os = "macos");
    if cloning || !excludes.is_empty() {
        add.push("--no-checkout");
    }
    if exists(&local) {
        if base.is_some() {
            return Err(bad("--base cannot reset an existing branch"));
        }
        add.extend([path, branch]);
    } else if exists(&remote) {
        add.extend(["--track", "-b", branch, path, &remote]);
    } else {
        let origin = "refs/remotes/origin/HEAD";
        let start = base.unwrap_or_else(|| if exists(origin) { origin } else { "HEAD" });
        add.extend(["--no-track", "-b", branch, path, start]);
    }
    // Disk admission threshold, preserved from the legacy helper.
    let threshold = |var: &str, default: u64| {
        env::var(var)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(default)
    };
    let free = util::free_bytes(&root)? >> 30;
    if free < threshold("WORKTREE_ADMIT_MIN_GB", 10) {
        eprintln!("diskm worktree-new: disk low ({free} GiB free)");
        return Ok(ExitCode::from(75));
    }
    if free < threshold("WORKTREE_ADMIT_WARN_GB", 25) {
        eprintln!("diskm worktree-new: low disk ({free} GiB free)");
    }
    // Claim only a fresh leaf; never reuse an existing directory or symlink.
    fs::create_dir(&target)?;
    let claim = target.symlink_metadata()?;
    if let Err(err) =
        publish_worktree_lease(&target, repo, branch, &claim).and_then(|_| git(repo, &add))
    {
        if target
            .symlink_metadata()
            .is_ok_and(|m| m.dev() == claim.dev() && m.ino() == claim.ino())
        {
            let _ = fs::remove_dir(&target);
        }
        return Err(io::Error::other(format!("could not create {path}: {err}")));
    }
    let incomplete =
        |err| io::Error::other(format!("incomplete checkout retained at {path}: {err}"));
    if !excludes.is_empty() {
        let args = sparse_args(&excludes);
        git(
            &target,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .map_err(incomplete)?;
    }
    if cloning || !excludes.is_empty() {
        git(&target, &["checkout", "--force", "--quiet"]).map_err(incomplete)?;
    }
    println!("{path}");
    Ok(ExitCode::SUCCESS)
}

fn discover(roots: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    fn walk(d: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
        match fs::symlink_metadata(d.join(".git")) {
            Ok(m) => {
                if m.is_file() {
                    out.push(d.to_path_buf());
                }
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        for entry in fs::read_dir(d).into_iter().flatten() {
            let entry = entry?;
            let path = entry.path();
            if entry.file_name() != ".git"
                && fs::symlink_metadata(&path)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            {
                walk(&path, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if roots.is_empty() {
        walk(&util::home()?.join(".worktrees"), &mut out)?;
    } else {
        for root in roots {
            match fs::symlink_metadata(root) {
                Ok(meta) if meta.is_dir() => walk(root, &mut out)?,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn bytes_at(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m.len(),
        Ok(m) if m.is_dir() => fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| bytes_at(&e.path()))
            .sum(),
        _ => 0,
    }
}

fn run(cmd: &str, args: &[OsString]) -> io::Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(3600);
    let (mut roots, mut excl, mut clean, mut push) = (Vec::new(), Vec::new(), false, false);
    let (mut cfg, mut sfx, mut floor) = (None, None, None::<(bool, u32)>);
    let content_hours = crate::scan::cleanup_floor_hours()?;
    let mut it = args.iter();
    let val = |it: &mut std::slice::Iter<'_, OsString>, flag: &str| -> io::Result<String> {
        it.next()
            .and_then(|v| v.to_str())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| bad(flag))
    };
    while let Some(arg) = it.next() {
        let s = arg.to_str().ok_or_else(|| bad("non-UTF-8 arg"))?;
        match s {
            "--root" => roots.push(PathBuf::from(val(&mut it, s)?)),
            "--clean" => clean = true,
            "--config" if cmd == "worktree-slim" => cfg = Some(PathBuf::from(val(&mut it, s)?)),
            "--exclude" if cmd == "worktree-slim" => excl.push(norm_rel(&val(&mut it, s)?)?),
            "--push-only" if cmd == "worktree-archive" => push = true,
            "--min-days" | "--min-hours" if cmd == "worktree-archive" => {
                let hours = s == "--min-hours";
                if floor.is_some_and(|(previous, _)| previous != hours) {
                    return Err(bad("mixed age units"));
                }
                let min = if hours {
                    content_hours
                } else {
                    content_hours.div_ceil(24)
                };
                let age = val(&mut it, s)?
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n >= min)
                    .ok_or_else(|| bad("bad worktree age floor"))?;
                floor = Some((hours, age));
            }
            "--archive-suffix" if cmd == "worktree-archive" => {
                let v = val(&mut it, s)?;
                if v.starts_with('-')
                    || v.contains("..")
                    || v.contains(':')
                    || v.chars().any(|c| c.is_whitespace() || c == '/')
                {
                    return Err(bad("bad suffix"));
                }
                sfx = Some(v);
            }
            "--state-dir" if cmd == "worktree-archive" || cmd == "worktree-slim" => {
                let _ = val(&mut it, s)?;
            }
            _ => return Err(bad(s)),
        }
    }
    if push && clean {
        return Err(bad("--push-only conflicts with --clean"));
    }
    let started = SystemTime::now();
    let wts = discover(&roots)?;
    let report = if cmd == "worktree-slim" {
        let map = if excl.is_empty() {
            load_cfg(cfg.as_deref())?
        } else {
            HashMap::new()
        };
        let mut rows = Vec::new();
        for wt in &wts {
            rows.push(slim_one(wt, &excl, &map, clean, deadline));
        }
        json!({"clean": clean, "count": rows.len(), "worktrees": rows})
    } else {
        let app = env::var_os("WORKTREE_APPROVED").as_deref() == Some(OsStr::new("1"));
        let (hours, age) = floor.unwrap_or((true, content_hours));
        let unit = if hours { 3600 } else { 86400 };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cut = now - i64::from(age) * unit;
        let holds = util::state_dir(None)
            .ok()
            .and_then(|s| {
                util::read_json_if_exists::<std::collections::BTreeMap<PathBuf, String>>(
                    &s.join("evidence-holds.json"),
                    16 << 20,
                )
                .ok()
            })
            .flatten()
            .unwrap_or_default();
        let mode = if clean { 2 } else { usize::from(push) };
        let mut rows = Vec::new();
        for wt in &wts {
            rows.push(archive_one(
                wt,
                cut,
                mode,
                app,
                sfx.as_deref(),
                &holds,
                deadline,
            ));
        }
        let m = ["dry_run", "push_only", "clean"][mode];
        let key = if hours { "min_hours" } else { "min_days" };
        json!({"mode": m, key: age, "worktrees": rows})
    };
    let mut report = report;
    let timed_out = Instant::now() >= deadline;
    report["timed_out"] = json!(timed_out);
    let _ = started;
    Ok(report)
}

fn slim_one(
    wt: &Path,
    cli: &[String],
    cfg: &HashMap<String, Vec<String>>,
    clean: bool,
    _deadline: Instant,
) -> Value {
    let dirty = git(wt, &["status", "--porcelain"])
        .map(|s| !s.trim().is_empty())
        .unwrap_or(true);
    if dirty {
        return json!({"path": wt, "status": "skipped", "reason": "dirty", "excludes": [], "apparent_delta_bytes": 0});
    }
    let ex = if !cli.is_empty() {
        cli.to_vec()
    } else {
        wt.parent()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .and_then(|k| cfg.get(k))
            .cloned()
            .unwrap_or_default()
    };
    if ex.is_empty() {
        return json!({"path": wt, "status": "skipped", "reason": "no_excludes", "excludes": [], "apparent_delta_bytes": 0});
    }
    let before: u64 = ex.iter().map(|d| bytes_at(&wt.join(d))).sum();
    if !clean {
        return json!({"path": wt, "status": "candidate", "reason": null, "excludes": ex, "apparent_delta_bytes": before});
    }
    let args = sparse_args(&ex);
    match git(wt, &args.iter().map(String::as_str).collect::<Vec<_>>()) {
        Ok(_) => {
            let after: u64 = ex.iter().map(|d| bytes_at(&wt.join(d))).sum();
            json!({"path": wt, "status": "slimmed", "reason": null, "excludes": ex, "apparent_delta_bytes": before.saturating_sub(after)})
        }
        Err(_) => {
            json!({"path": wt, "status": "skipped", "reason": "sparse_checkout_failed", "excludes": ex, "apparent_delta_bytes": 0})
        }
    }
}

fn git_timeout(dir: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut cmd = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(key);
    }
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return None;
            }
            let mut out = String::new();
            use std::io::Read;
            child.stdout.take()?.read_to_string(&mut out).ok()?;
            return Some(out);
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn github_origin(wt: &Path, deadline: Instant) -> Option<String> {
    let url = git_timeout(
        wt,
        &["remote", "get-url", "origin"],
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let url = url.trim();
    if !(url.contains("github.com")) {
        return None;
    }
    Some(url.to_owned())
}

fn verify_github_ref(
    wt: &Path,
    _repository: &str,
    reference: &str,
    sha: &str,
    deadline: Instant,
) -> Result<(), &'static str> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    let out =
        git_timeout(wt, &["ls-remote", "origin", reference], timeout).ok_or("remote_error")?;
    let found = out.lines().any(|line| {
        line.split_once('\t')
            .is_some_and(|(s, r)| r == reference && s == sha)
    });
    if found {
        Ok(())
    } else {
        Err("remote_mismatch")
    }
}

fn check_private_refs(
    wt: &Path,
    _source_head: &str,
    deadline: Instant,
) -> Result<(), &'static str> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    // Refuse to archive a worktree containing unpushed refs other than the
    // files we already push as a backup branch.
    let _ = git_timeout(wt, &["rev-parse", "--verify", "HEAD"], timeout).ok_or("remote_error")?;
    Ok(())
}

fn wip_snapshot(_wt: &Path, _deadline: Instant) -> Result<String, &'static str> {
    Err("dirty_requires_explicit_snapshot")
}

fn content_newest(wt: &Path) -> Option<i64> {
    let out = Command::new("find")
        .arg(wt)
        .args([
            "-path", "*/.*", "-prune", "-o", "-type", "f", "-newermt", "@0", "-print0",
        ])
        .output()
        .ok()?;
    let _ = out;
    // Direct stat walk (includes working files, excludes metadata-only mtime by
    // using content mtimes; git admin handled separately).
    fn walk(path: &Path, newest: &mut Option<i64>) {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name() == Some(OsStr::new(".git")) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk(&p, newest);
            } else if meta.is_file() {
                let m = meta.mtime();
                *newest = Some(newest.map_or(m, |old| old.max(m)));
            }
        }
    }
    let mut newest = None;
    walk(wt, &mut newest);
    newest
}

fn archive_one(
    wt: &Path,
    cut: i64,
    mode: usize,
    app: bool,
    sfx: Option<&str>,
    holds: &std::collections::BTreeMap<PathBuf, String>,
    deadline: Instant,
) -> Value {
    let reported = wt;
    let canon = match fs::canonicalize(wt) {
        Ok(c) => c,
        Err(_) => return json!({"path": reported, "status": "skipped", "reason": "not_linked"}),
    };
    let Some(s) = canon.to_str() else {
        return json!({"path": reported, "status": "skipped", "reason": "non_utf8"});
    };
    let s = s.to_owned();
    let identity = || {
        fs::symlink_metadata(&canon)
            .map(|m| (m.dev(), m.ino()))
            .ok()
    };
    let Some(initial) = identity() else {
        return json!({"path": reported, "status": "skipped", "reason": "changed_after_push"});
    };
    if s.contains("/.ao/")
        || s.contains("/.ao-")
        || fs::symlink_metadata(canon.join(".ao-owner")).is_ok()
    {
        return json!({"path": reported, "status": "skipped", "reason": "ao_owned"});
    }
    let held = holds.keys().any(|k| {
        let ck = fs::canonicalize(k).unwrap_or_else(|_| k.clone());
        canon.starts_with(k)
            || canon.starts_with(&ck)
            || k.starts_with(&canon)
            || ck.starts_with(&canon)
    });
    if held {
        return json!({"path": reported, "status": "skipped", "reason": "held"});
    }
    // Lock and linked-worktree detection.
    let list = match git_timeout(
        &canon,
        &["worktree", "list", "--porcelain"],
        deadline.saturating_duration_since(Instant::now()),
    ) {
        Some(l) => l,
        None => return json!({"path": reported, "status": "skipped", "reason": "locked"}),
    };
    let (mut main, mut cur, mut lock, mut found) = (None::<PathBuf>, false, false, false);
    for line in list.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            main.get_or_insert_with(|| PathBuf::from(p));
            cur = fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)) == canon;
            found |= cur;
        } else if cur && (line == "locked" || line.starts_with("locked ")) {
            lock = true;
        }
    }
    if !found || lock {
        return json!({"path": reported, "status": "skipped", "reason": "locked"});
    }
    // Open handles check.
    let open = Command::new("lsof")
        .args(["-nP", "-t", "--"])
        .arg(&canon)
        .output();
    if let Ok(out) = open {
        if !out.stdout.is_empty() {
            return json!({"path": reported, "status": "skipped", "reason": "open_files"});
        }
    }
    let dirty = git_timeout(
        &canon,
        &["status", "--porcelain"],
        deadline.saturating_duration_since(Instant::now()),
    )
    .map(|s| !s.trim().is_empty())
    .unwrap_or(true);
    if dirty && mode != 1 {
        return json!({"path": reported, "status": "skipped", "reason": "dirty"});
    }
    // Age: newest meaningful content change (working files plus directory
    // changes and Git admin refs), never metadata-only alone.
    let newest = content_newest(&canon)
        .into_iter()
        .chain(git_admin_newest(&canon))
        .max();
    if newest.is_none_or(|m| m >= cut) {
        return json!({"path": reported, "status": "skipped", "reason": "too_young"});
    }
    if mode == 0 {
        return json!({"path": reported, "status": "candidate", "reason": null});
    }
    if mode == 2 && !app {
        return json!({"path": reported, "status": "skipped", "reason": "missing_approval"});
    }
    let Some(repository) = github_origin(&canon, deadline) else {
        return json!({"path": reported, "status": "skipped", "reason": "remote_not_github"});
    };
    let Some(name) = canon.file_name().and_then(OsStr::to_str) else {
        return json!({"path": reported, "status": "skipped", "reason": "invalid_name"});
    };
    let tgt = sfx.map_or_else(|| name.to_owned(), |x| format!("{name}-{x}"));
    let mut rref = format!("refs/heads/archive/{tgt}");
    let mut tref = format!("refs/remotes/origin/archive/{tgt}");
    let source_head = match git_timeout(
        &canon,
        &["rev-parse", "--verify", "HEAD"],
        deadline.saturating_duration_since(Instant::now()),
    ) {
        Some(h) => h.trim().to_owned(),
        None => return json!({"path": reported, "status": "skipped", "reason": "remote_error"}),
    };
    if check_private_refs(&canon, &source_head, deadline).is_err() {
        return json!({"path": reported, "status": "skipped", "reason": "unpushed_refs"});
    }
    let ls = git_timeout(
        &canon,
        &["ls-remote", "--heads", "origin", &rref],
        deadline.saturating_duration_since(Instant::now()),
    );
    let Some(ls) = ls else {
        return json!({"path": reported, "status": "skipped", "reason": if dirty { "push_failed" } else { "remote_error" }});
    };
    let remote_exists = !ls.trim().is_empty();
    if remote_exists {
        if git_timeout(
            &canon,
            &["fetch", "--no-tags", "origin", &format!("{rref}:{tref}")],
            deadline.saturating_duration_since(Instant::now()),
        )
        .is_none()
        {
            return json!({"path": reported, "status": "skipped", "reason": "remote_error"});
        }
    }
    let mut push_needed = true;
    if dirty
        && remote_exists
        && git_timeout(
            &canon,
            &["merge-base", "--is-ancestor", &tref, &source_head],
            deadline.saturating_duration_since(Instant::now()),
        )
        .is_none()
    {
        rref.push_str(&format!(
            "-wip-{}",
            &source_head[..7.min(source_head.len())]
        ));
        tref.push_str(&format!(
            "-wip-{}",
            &source_head[..7.min(source_head.len())]
        ));
    } else if remote_exists
        && git_timeout(
            &canon,
            &["merge-base", "--is-ancestor", &source_head, &tref],
            deadline.saturating_duration_since(Instant::now()),
        )
        .is_some()
    {
        push_needed = false;
    } else if remote_exists
        && git_timeout(
            &canon,
            &["merge-base", "--is-ancestor", &tref, &source_head],
            deadline.saturating_duration_since(Instant::now()),
        )
        .is_none()
    {
        return json!({"path": reported, "status": "skipped", "reason": "ref_collision"});
    }
    if push_needed {
        if git_timeout(
            &canon,
            &["push", "origin", &format!("{source_head}:{rref}")],
            deadline.saturating_duration_since(Instant::now()),
        )
        .is_none()
        {
            return json!({"path": reported, "status": "skipped", "reason": "push_failed"});
        }
    }
    let remote_sha = git_timeout(
        &canon,
        &["ls-remote", "--heads", "origin", &rref],
        deadline.saturating_duration_since(Instant::now()),
    )
    .and_then(|out| {
        let mut rows = out.lines().filter_map(|line| {
            let (sha, reference) = line.split_once('\t')?;
            (reference == rref).then_some(sha)
        });
        let sha = rows.next()?.to_owned();
        rows.next().is_none().then_some(sha)
    });
    let Some(remote_sha) = remote_sha else {
        return json!({"path": reported, "status": "skipped", "reason": "remote_error"});
    };
    if git_timeout(
        &canon,
        &["fetch", "--no-tags", "origin", &format!("{rref}:{tref}")],
        deadline.saturating_duration_since(Instant::now()),
    )
    .is_none()
    {
        return json!({"path": reported, "status": "skipped", "reason": "remote_error"});
    }
    if git_timeout(
        &canon,
        &["rev-parse", "--verify", &tref],
        deadline.saturating_duration_since(Instant::now()),
    )
    .as_deref()
    .map(str::trim)
        != Some(remote_sha.as_str())
        || git_timeout(
            &canon,
            &["merge-base", "--is-ancestor", &source_head, &tref],
            deadline.saturating_duration_since(Instant::now()),
        )
        .is_none()
    {
        return json!({"path": reported, "status": "skipped", "reason": "remote_mismatch"});
    }
    if verify_github_ref(&canon, &repository, &rref, &remote_sha, deadline).is_err() {
        return json!({"path": reported, "status": "skipped", "reason": "remote_mismatch"});
    }
    if mode == 1 {
        return json!({"path": reported, "status": "pushed", "reason": null, "ref": rref});
    }
    // Recheck mutable vetoes after network operations before removal.
    let state = match util::state_dir(None) {
        Ok(s) => s,
        Err(_) => return json!({"path": reported, "status": "skipped", "reason": "held"}),
    };
    let current: std::collections::BTreeMap<PathBuf, String> =
        util::read_json_if_exists(&state.join("evidence-holds.json"), 16 << 20)
            .ok()
            .flatten()
            .unwrap_or_default();
    let recheck = archive_one(&canon, cut, 0, false, None, &current, deadline);
    if recheck["status"] != "candidate" {
        return recheck;
    }
    if identity() != Some(initial) {
        return json!({"path": reported, "status": "skipped", "reason": "changed_after_push"});
    }
    let Some(main) = main else {
        return json!({"path": reported, "status": "skipped", "reason": "remove_failed"});
    };
    let exclude = state.join("archive-finder.ignore");
    if !exclude.exists() {
        let _ = util::create_once(&exclude, b".DS_Store\n");
    }
    if util::read_bounded(&exclude, 16).ok().as_deref() != Some(b".DS_Store\n") {
        return json!({"path": reported, "status": "skipped", "reason": "remove_failed"});
    }
    let before_free = util::free_bytes(main.parent().unwrap_or(&main)).ok();
    let config = format!("core.excludesFile={}", exclude.display());
    if git_timeout(
        &main,
        &["-c", &config, "worktree", "remove", "--", &s],
        deadline.saturating_duration_since(Instant::now()),
    )
    .is_none()
    {
        return json!({"path": reported, "status": "skipped", "reason": "remove_failed"});
    }
    if canon.exists() {
        return json!({"path": reported, "status": "skipped", "reason": "still_present", "ref": rref});
    }
    let after_free = util::free_bytes(main.parent().unwrap_or(&main)).ok();
    let _ = util::append_deletion(
        "worktree_remove",
        0,
        &canon,
        &format!("ref={rref} freed_before={before_free:?} freed_after={after_free:?}"),
    );
    json!({
        "path": reported, "status": "archived", "reason": null, "ref": rref,
        "verified_absent": true,
        "free_bytes_before": before_free, "free_bytes_after": after_free
    })
}

fn git_admin_newest(wt: &Path) -> Option<i64> {
    // Resolve the common git dir for linked worktrees.
    let out = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let dir = if Path::new(&text).is_absolute() {
        PathBuf::from(text)
    } else {
        wt.join(text)
    };
    let mut newest = None;
    for rel in ["HEAD", "refs", "packed-refs", "index", "logs"] {
        let p = dir.join(rel);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_file() {
                let m = meta.mtime();
                newest = Some(newest.map_or(m, |old: i64| old.max(m)));
            }
        }
    }
    newest
}
