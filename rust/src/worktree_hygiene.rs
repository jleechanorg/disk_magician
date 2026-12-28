//! Native worktree hygiene: sparse-checkout slimming and gated archive-push.

mod create;

use crate::job_receipt::{self, Completion};
use crate::scratch_file_transaction::run_capture;
use crate::scratch_lease::{legacy_lease, live_cwd_in, LegacyLease};
use crate::scratch_target::{deletion_log_path, flush_audit};
use crate::time_windows::{self, CONTENT_FLOOR_HOURS};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let cmd = args
        .first()?
        .to_str()
        .filter(|c| matches!(*c, "worktree-new" | "worktree-slim" | "worktree-archive"))?;
    let result = if cmd == "worktree-new" {
        if args[1..].iter().any(|s| s == "--help" || s == "-h") {
            println!("usage: diskm worktree-new REPO BRANCH [--base REF] [--name NAME]");
            return Some(ExitCode::SUCCESS);
        }
        create::run(&args[1..])
    } else {
        run(cmd, &args[1..]).map(|rep| {
            println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
            ExitCode::from(if rep["timed_out"] == true { 75 } else { 0 })
        })
    };
    Some(match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("diskm {cmd}: {e}");
            ExitCode::from(if e.kind() == ErrorKind::InvalidInput {
                2
            } else {
                1
            })
        }
    })
}

fn bad(m: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, m)
}

fn run(cmd: &str, args: &[OsString]) -> io::Result<Value> {
    let deadline = Instant::now() + time_windows::EXPIRED_SWEEP_DEADLINE;
    let (mut roots, mut excl, mut clean, mut push) = (Vec::new(), Vec::new(), false, false);
    let (mut cfg, mut state_dir, mut sfx, mut floor) = (None, None, None, None::<(bool, u32)>);
    let (mut release, mut owner) = (false, None);
    let mut it = args.iter();
    let val = |it: &mut std::slice::Iter<'_, OsString>, f: &str| -> io::Result<String> {
        it.next()
            .and_then(|v| v.to_str())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| bad(f))
    };
    while let Some(a) = it.next() {
        let s = a.to_str().ok_or_else(|| bad("non-UTF-8 arg"))?;
        match s {
            "--release-worktree" if cmd == "worktree-archive" && !release => {
                if val(&mut it, s)? != "DELETION APPROVED" {
                    return Err(bad("expected DELETION APPROVED"));
                }
                release = true;
            }
            "--owner-pid" if cmd == "worktree-archive" && owner.is_none() => {
                let pid = val(&mut it, s)?
                    .parse::<u32>()
                    .map_err(|_| bad("invalid owner PID"))?;
                if pid <= 1 || pid > i32::MAX as u32 {
                    return Err(bad("invalid owner PID"));
                }
                owner = Some(pid);
            }
            "--root" => roots.push(PathBuf::from(val(&mut it, s)?)),
            "--state-dir" => state_dir = Some(PathBuf::from(val(&mut it, s)?)),
            "--clean" => clean = true,
            "--config" if cmd == "worktree-slim" => cfg = Some(PathBuf::from(val(&mut it, s)?)),
            "--exclude" if cmd == "worktree-slim" => excl.push(norm_rel(&val(&mut it, s)?)?),
            "--push-only" if cmd == "worktree-archive" => push = true,
            "--min-days" | "--min-hours" if cmd == "worktree-archive" => {
                let hours = s == "--min-hours";
                if floor.is_some_and(|(previous, _)| previous != hours) {
                    return Err(bad("mixed age units"));
                }
                let min = if hours { CONTENT_FLOOR_HOURS } else { 1 };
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
            _ => return Err(bad(s)),
        }
    }
    if push && clean {
        return Err(bad("--push-only conflicts with --clean"));
    }
    if release != owner.is_some()
        || (release
            && (roots.len() != 1
                || push
                || floor.is_some()
                || sfx.is_some()
                || !roots[0].is_absolute()
                || fs::canonicalize(&roots[0])? != roots[0]
                || !fs::symlink_metadata(roots[0].join(".git"))?.is_file()))
    {
        return Err(bad(
            "release requires one canonical linked worktree --root and --owner-pid",
        ));
    }
    if let Some(d) = &state_dir {
        std::env::set_var("DISK_MAGICIAN_STATE_DIR", d);
    }
    let started = SystemTime::now();
    let state = job_receipt::state_dir(state_dir.as_deref())?;
    // Never recurse or expand the scope of an explicit one-checkout release.
    let wts = if release {
        roots.clone()
    } else {
        discover(&roots)?
    };
    let mut report = if cmd == "worktree-slim" {
        let map = if excl.is_empty() {
            load_cfg(cfg.as_deref())?
        } else {
            BTreeMap::new()
        };
        let rows: Vec<Value> = crate::scan::parallel(&wts, Some(4), |wt| {
            slim_one(wt, &excl, &map, clean, deadline).unwrap_or_else(|r| json!({"path": wt, "status": "skipped", "reason": r, "excludes": [], "apparent_delta_bytes": 0}))
        });
        json!({"clean": clean, "count": rows.len(), "worktrees": rows})
    } else {
        let app = std::env::var_os("WORKTREE_APPROVED").as_deref() == Some(OsStr::new("1"));
        let (hours, age) = floor.unwrap_or((
            true,
            time_windows::resolved_content_floor_hours()
                .max(time_windows::WORKTREE_ARCHIVE_FLOOR_HOURS),
        ));
        let seconds = u64::from(age) * if hours { 3_600 } else { 86_400 };
        let cut = SystemTime::now() - Duration::from_secs(seconds);
        let holds = job_receipt::read_json_if_exists::<BTreeMap<PathBuf, String>>(
            &state.join("evidence-holds.json"),
            16 << 20,
        );
        let mode = if clean { 2 } else { usize::from(push) };
        let rows: Vec<Value> = wts
            .iter()
            .map(|wt| {
                archive_one(
                    wt,
                    (cut, owner, None),
                    mode,
                    app,
                    sfx.as_deref(),
                    &holds,
                    deadline,
                )
                .unwrap_or_else(|r| json!({"path": wt, "status": "skipped", "reason": r}))
            })
            .collect();
        let m = ["dry_run", "push_only", "clean"][mode];
        json!({"mode": m, (if hours { "min_hours" } else { "min_days" }): age, "worktrees": rows})
    };
    if let Some(pid) = owner {
        report["release"] =
            json!({"approval":"DELETION APPROVED","owner_pid":pid,"worktree":roots[0]});
    }
    let timed_out = Instant::now() >= deadline;
    report["timed_out"] = json!(timed_out);
    let completion = if timed_out {
        Completion::Partial("deadline")
    } else {
        Completion::Success
    };
    job_receipt::publish_terminal(
        &state,
        cmd,
        started,
        completion,
        json!({}),
        report.clone(),
        json!({}),
    )?;
    Ok(report)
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

fn discover(roots: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    fn walk(d: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
        match fs::symlink_metadata(d.join(".git")) {
            Ok(m) => {
                if m.is_file() {
                    out.push(d.to_path_buf());
                }
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        for e in fs::read_dir(d).into_iter().flatten() {
            let e = e?;
            let p = e.path();
            if e.file_name() != ".git"
                && fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            {
                walk(&p, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if roots.is_empty() {
        let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?;
        walk(&PathBuf::from(home).join(".worktrees"), &mut out)?;
    } else {
        for root in roots {
            let root = root.components().as_path();
            match fs::symlink_metadata(root) {
                Ok(meta) if meta.is_dir() => walk(root, &mut out)?,
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn git_out(d: &Path, a: &[&str], deadline: Instant) -> Option<String> {
    git_env(d, a, &[], deadline)
}

fn git_env(d: &Path, a: &[&str], env: &[(&str, &OsStr)], deadline: Instant) -> Option<String> {
    let timeout = time_windows::GIT_REMOTE_PROBE_TIMEOUT
        .min(deadline.saturating_duration_since(Instant::now()));
    if timeout.is_zero() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(d).args(a);
    // Do not let a caller's Git routing variables select another checkout.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    cmd.envs(env.iter().copied());
    let (st, out, _) = run_capture(&mut cmd, None, timeout).ok()?;
    st.success()
        .then(|| String::from_utf8_lossy(&out).into_owned())
}

fn bytes_at(p: &Path) -> u64 {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_file() => m.len(),
        Ok(m) if m.is_dir() => fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| bytes_at(&e.path()))
            .sum(),
        _ => 0,
    }
}

fn load_cfg(explicit: Option<&Path>) -> io::Result<BTreeMap<String, Vec<String>>> {
    let parse = |b: &[u8]| -> io::Result<BTreeMap<String, Vec<String>>> {
        serde_json::from_slice::<Value>(b)
            .map_err(io::Error::other)?
            .get("worktree_sparse_excludes")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(k, v)| {
                let a = v.as_array().into_iter().flatten().filter_map(Value::as_str);
                Ok((k.clone(), a.map(norm_rel).collect::<io::Result<Vec<_>>>()?))
            })
            .collect()
    };
    let home_cfg = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".config/disk-magician/config.json"));
    let path = explicit
        .map(Path::to_path_buf)
        .or_else(|| home_cfg.filter(|x| x.exists()));
    if let Some(p) = path {
        let map = parse(&fs::read(p)?)?;
        if explicit.is_some() || !map.is_empty() {
            return Ok(map);
        }
    }
    parse(include_bytes!("../../config.json.template"))
}

fn sparse_args(ex: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["sparse-checkout", "set", "--no-cone", "/*"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend(ex.iter().map(|d| format!("!/{d}/")));
    args
}

fn slim_one(
    wt: &Path,
    cli: &[String],
    cfg: &BTreeMap<String, Vec<String>>,
    clean: bool,
    deadline: Instant,
) -> Result<Value, &'static str> {
    let git = |dir: &Path, args: &[&str]| git_out(dir, args, deadline);
    if git(wt, &["config", "--bool", "extensions.worktreeConfig"])
        .as_deref()
        .map(str::trim)
        != Some("true")
    {
        return Err("missing_worktree_config");
    }
    if !git(wt, &["status", "--porcelain"]).is_some_and(|s| s.trim().is_empty()) {
        return Err("dirty");
    }
    let ex = if !cli.is_empty() {
        cli.to_vec()
    } else {
        wt.parent()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .and_then(|k| cfg.get(k))
            .cloned()
            .or_else(|| {
                let c = git(wt, &["rev-parse", "--git-common-dir"])?;
                fs::canonicalize(wt.join(c.trim()))
                    .ok()?
                    .parent()?
                    .file_name()?
                    .to_str()
                    .and_then(|k| cfg.get(k))
                    .cloned()
            })
            .unwrap_or_default()
    };
    if ex.is_empty() {
        return Err("no_excludes");
    }
    let ex_bytes = || -> u64 { ex.iter().map(|d| bytes_at(&wt.join(d))).sum() };
    let before = ex_bytes();
    if !clean {
        return Ok(
            json!({"path": wt, "status": "candidate", "reason": null, "excludes": ex, "apparent_delta_bytes": before}),
        );
    }
    let args = sparse_args(&ex);
    git(wt, &args.iter().map(String::as_str).collect::<Vec<_>>())
        .ok_or("sparse_checkout_failed")?;
    Ok(
        json!({"path": wt, "status": "slimmed", "reason": null, "excludes": ex, "apparent_delta_bytes": before.saturating_sub(ex_bytes())}),
    )
}

fn exact_ref_sha(output: &str, expected_ref: &str) -> Option<String> {
    let mut rows = output.lines().filter_map(|line| {
        let (sha, reference) = line.split_once('\t')?;
        (reference == expected_ref).then_some(sha)
    });
    let sha = rows.next()?.to_owned();
    rows.next().is_none().then_some(sha)
}

fn verify_ref(
    wt: &Path,
    reference: &str,
    head: &str,
    deadline: Instant,
) -> Result<(), &'static str> {
    let remote = git_out(wt, &["ls-remote", "--heads", "origin", reference], deadline)
        .ok_or("remote_error")?;
    let sha = exact_ref_sha(&remote, reference).ok_or("remote_mismatch")?;
    git_out(
        wt,
        &["merge-base", "--is-ancestor", head.trim(), &sha],
        deadline,
    )
    .ok_or("not_merged")?;
    Ok(())
}

fn archive_one(
    wt: &Path,
    (cut, owner, recheck): (SystemTime, Option<u32>, Option<&str>),
    mode: usize,
    app: bool,
    sfx: Option<&str>,
    holds: &io::Result<Option<BTreeMap<PathBuf, String>>>,
    deadline: Instant,
) -> Result<Value, &'static str> {
    let git = |dir: &Path, args: &[&str]| git_out(dir, args, deadline);
    let canon = fs::canonicalize(wt).unwrap_or_else(|_| wt.to_path_buf());
    if owner.is_some()
        && (wt != canon || !fs::symlink_metadata(wt.join(".git")).is_ok_and(|m| m.is_file()))
    {
        return Err("not_linked");
    }
    let s = wt.to_string_lossy();
    if s.contains("/.ao/")
        || s.contains("/.ao-")
        || fs::symlink_metadata(wt.join(".ao-owner")).is_ok()
    {
        return Err("ao_owned");
    }
    let held = holds.as_ref().map_or(true, |o| {
        o.as_ref().is_some_and(|m| {
            m.keys().any(|k| {
                let ck = fs::canonicalize(k).unwrap_or_else(|_| k.clone());
                wt.starts_with(k)
                    || canon.starts_with(k)
                    || canon.starts_with(&ck)
                    || k.starts_with(wt)
                    || ck.starts_with(&canon)
            })
        })
    });
    let ok_lease = |p: &Path| {
        if owner.is_some() {
            return matches!(
                crate::scratch_lease::lease_at(p, p, true, None, owner),
                Ok(Some(LegacyLease::Worktree { owner_live: false }))
            );
        }
        matches!(
            legacy_lease(p, None, false),
            Ok(None | Some(LegacyLease::Worktree { owner_live: false }))
        )
    };
    if held || !ok_lease(wt) || !ok_lease(&canon) {
        return Err("held");
    }
    let list = git(wt, &["worktree", "list", "--porcelain"]).ok_or("locked")?;
    let (mut main, mut cur, mut lock, mut found) = (None, false, false, false);
    for l in list.lines() {
        if let Some(p) = l.strip_prefix("worktree ") {
            main.get_or_insert_with(|| PathBuf::from(p));
            cur = fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)) == canon;
            found |= cur;
        } else if cur && (l == "locked" || l.starts_with("locked ")) {
            lock = true;
        }
    }
    if !found || lock {
        return Err("locked");
    }
    let dirty = dirty_status(wt, deadline)?;
    let released_head = if owner.is_some() {
        if dirty
            || !git(wt, &["status", "--porcelain", "--ignored=matching"])
                .is_some_and(|x| x.is_empty())
        {
            return Err("dirty");
        }
        if git(wt, &["rev-parse", "--abbrev-ref", "HEAD"])
            .as_deref()
            .map(str::trim)
            != Some("HEAD")
        {
            return Err("attached");
        }
        let head = git(wt, &["rev-parse", "HEAD"]).ok_or("unverified_head")?;
        let flags = git_out(wt, &["ls-files", "-v", "-z"], deadline).ok_or("dirty")?;
        if flags.split('\0').any(|entry| {
            entry
                .as_bytes()
                .first()
                .is_some_and(|tag| tag.is_ascii_lowercase() || *tag == b'S')
        }) {
            return Err("dirty");
        }
        if let Some(expected) = recheck {
            if head != expected {
                return Err("head_changed");
            }
        } else {
            verify_ref(wt, "refs/heads/main", &head, deadline)?;
        }
        Some(head)
    } else {
        None
    };
    scan_tree(wt, owner.is_none().then_some(cut), deadline)?;
    if !matches!(live_cwd_in(&canon), Ok(false)) {
        return Err("open_files");
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("deadline");
    }
    if !matches!(
        crate::scratch_file_transaction::open_paths_any_with_timeout(&[&canon], remaining),
        Ok(false)
    ) {
        return Err(if Instant::now() >= deadline {
            "deadline"
        } else {
            "open_files"
        });
    }
    if mode == 0 {
        return Ok(json!({"path": wt, "status": "candidate", "reason": null}));
    }
    if mode == 2 && !app {
        return Err("missing_approval");
    }
    let name = wt
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or("invalid_name")?;
    let tgt = sfx.map_or_else(|| name.to_owned(), |x| format!("{name}-{x}"));
    let mut rref = format!("refs/heads/archive/{tgt}");
    let tref = format!("refs/remotes/origin/archive/{tgt}");
    let remote_err = if dirty { "push_failed" } else { "remote_error" };
    let ls = git(wt, &["ls-remote", "--heads", "origin", &rref]).ok_or(remote_err)?;
    let remote_exists = exact_ref_sha(&ls, &rref).is_some();
    if remote_exists {
        git(
            wt,
            &["fetch", "--no-tags", "origin", &format!("{rref}:{tref}")],
        )
        .ok_or(remote_err)?;
    }
    let mut push = true;
    let pinned = released_head.as_deref().map(str::trim).unwrap_or("HEAD");
    let target_obj = if dirty {
        let sha = wip_snapshot(wt, deadline)?;
        if remote_exists && git(wt, &["merge-base", "--is-ancestor", &tref, &sha]).is_none() {
            rref = format!("refs/heads/archive/{tgt}-wip-{}", &sha[..sha.len().min(7)]);
        }
        sha
    } else if remote_exists && git(wt, &["merge-base", "--is-ancestor", pinned, &tref]).is_some() {
        push = false;
        pinned.to_owned()
    } else if remote_exists && git(wt, &["merge-base", "--is-ancestor", &tref, pinned]).is_none() {
        return Err("ref_collision");
    } else {
        pinned.to_owned()
    };
    if push {
        git(wt, &["push", "origin", &format!("{target_obj}:{rref}")]).ok_or("push_failed")?;
    }
    if mode == 1 {
        return Ok(json!({"path": wt, "status": "pushed", "reason": null, "ref": rref}));
    }
    if let Some(head) = released_head {
        verify_ref(wt, "refs/heads/main", &head, deadline)?;
        verify_ref(wt, &rref, &head, deadline)?;
        // A network push can take time. Recheck every veto against the same
        // detached commit after the backup and before removing the checkout.
        let state = job_receipt::state_dir(None).map_err(|_| "held")?;
        let current =
            job_receipt::read_json_if_exists(&state.join("evidence-holds.json"), 16 << 20);
        archive_one(
            wt,
            (cut, owner, Some(&head)),
            0,
            false,
            None,
            &current,
            deadline,
        )?;
        if git(wt, &["rev-parse", "HEAD"]) != Some(head) {
            return Err("head_changed");
        }
    }
    let m = main.ok_or("remove_failed")?;
    let mut rm = vec!["worktree", "remove", "--", &s];
    if dirty {
        rm.insert(2, "--force");
    }
    git(&m, &rm).ok_or("remove_failed")?;
    if let (Ok(log), Ok(ts)) = (
        deletion_log_path(),
        job_receipt::timestamp(SystemTime::now()),
    ) {
        let cs = s.replace(['\t', '\r', '\n'], " ");
        let _ = flush_audit(
            &mut Some((
                log,
                format!("{ts}\tdiskm\tworktree_remove\t0\t{cs}\t{rref}\n"),
            )),
            false,
        );
    }
    Ok(json!({"path": wt, "status": "archived", "reason": null, "ref": rref}))
}

fn is_env_template(n: &str) -> bool {
    [
        ".env.test",
        ".env.schema",
        ".example",
        ".sample",
        ".template",
        ".dist",
    ]
    .iter()
    .any(|s| n.ends_with(s))
}

fn is_secret_name(rel: &str) -> bool {
    let l = Path::new(rel)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(rel)
        .to_ascii_lowercase();
    l == ".env"
        || l.starts_with(".env.")
        || [".pem", ".key", ".p12", ".pfx"]
            .iter()
            .any(|e| l.ends_with(e))
        || ["credentials.json", "id_rsa", "id_ed25519"].contains(&l.as_str())
}

fn dirty_status(wt: &Path, deadline: Instant) -> Result<bool, &'static str> {
    if git_out(wt, &["ls-files", "--stage"], deadline)
        .ok_or("dirty")?
        .lines()
        .any(|l| l.starts_with("160000 "))
    {
        return Err("nested_repo");
    }
    let out = git_out(wt, &["status", "--porcelain", "-uall", "-z"], deadline).ok_or("dirty")?;
    let (mut parts, mut dirty) = (out.split('\0').filter(|e| !e.is_empty()), false);
    while let Some(entry) = parts.next() {
        dirty = true;
        let path = entry.get(3..).filter(|_| entry.len() >= 4).ok_or("dirty")?;
        if path.ends_with('/') {
            return Err("nested_repo");
        }
        let rename = matches!(entry.as_bytes().first(), Some(b'R' | b'C'));
        if is_secret_name(path) || (rename && parts.next().is_some_and(is_secret_name)) {
            return Err("dirty_secret");
        }
    }
    Ok(dirty)
}

fn wip_snapshot(wt: &Path, deadline: Instant) -> Result<String, &'static str> {
    use std::os::unix::fs::DirBuilderExt;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "diskm-wip-{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|_| "snapshot_failed")?;
    let idx = dir.join("index");
    let env = [
        ("GIT_INDEX_FILE", idx.as_os_str()),
        ("GIT_AUTHOR_NAME", OsStr::new("diskm-archive")),
        ("GIT_AUTHOR_EMAIL", OsStr::new("diskm-archive@localhost")),
        ("GIT_COMMITTER_NAME", OsStr::new("diskm-archive")),
        ("GIT_COMMITTER_EMAIL", OsStr::new("diskm-archive@localhost")),
    ];
    let run = |a: &[&str]| git_env(wt, a, &env, deadline).ok_or("snapshot_failed");
    // Sparse worktrees refuse plain `add -A` on paths outside the checkout
    // (exit 1, "outside of your sparse-checkout definition"), so the snapshot
    // failed on every slimmed tree. --sparse stages the worktree change
    // without resurrecting excluded content.
    let res = (|| {
        let git = |args: &[&str]| git_out(wt, args, deadline).ok_or("snapshot_failed");
        let head = git(&["rev-parse", "--verify", "HEAD"])?;
        let index = git(&["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
        // Keep sparse skip-worktree bits and preserve staged edits as a parent.
        fs::copy(index.trim_end(), &idx).map_err(|_| "snapshot_failed")?;
        let commit = |tree: &str, parent: &str, msg: &str| {
            run(&[
                "-c",
                "commit.gpgsign=false",
                "commit-tree",
                tree.trim(),
                "-p",
                parent.trim(),
                "-m",
                msg,
            ])
        };
        let staged = run(&["write-tree"])?;
        let parent = if staged == git(&["rev-parse", "HEAD^{tree}"])? {
            head
        } else {
            commit(&staged, &head, "diskm-archive staged snapshot")?
        };
        run(&["add", "-A", "--sparse", "--", "."])?;
        let sha = commit(
            &run(&["write-tree"])?,
            &parent,
            "diskm-archive WIP snapshot",
        )?;
        (!sha.trim().is_empty())
            .then(|| sha.trim().to_owned())
            .ok_or("snapshot_failed")
    })();
    let _ = fs::remove_dir_all(&dir);
    res
}

fn scan_tree(wt: &Path, cut: Option<SystemTime>, deadline: Instant) -> Result<(), &'static str> {
    let (mut st, mut seen, mut rec) = (vec![(wt.to_path_buf(), false)], false, false);
    while let Some((d, vendored)) = st.pop() {
        if Instant::now() >= deadline {
            return Err("deadline");
        }
        for e in fs::read_dir(&d).map_err(|_| "too_recent")? {
            if Instant::now() >= deadline {
                return Err("deadline");
            }
            let e = e.map_err(|_| "too_recent")?;
            let nm = e.file_name();
            let n = nm.to_string_lossy();
            if n.eq_ignore_ascii_case(".git") {
                if d == wt {
                    continue;
                }
                return Err("nested_repo");
            }
            let vendored = vendored || n == "node_modules";
            let p = e.path();
            if !vendored
                && (n == ".env" || n.starts_with(".env."))
                && !is_env_template(&n)
                && !p
                    .strip_prefix(wt)
                    .ok()
                    .and_then(Path::to_str)
                    .is_some_and(|r| {
                        git_out(wt, &["ls-files", "--error-unmatch", "--", r], deadline).is_some()
                    })
            {
                return Err("secret_env");
            }
            let m = fs::symlink_metadata(&p).map_err(|_| "too_recent")?;
            if m.is_dir() && !m.file_type().is_symlink() {
                st.push((p, vendored));
            } else {
                seen = true;
                if cut.is_some_and(|c| m.modified().map_or(true, |t| t >= c)) {
                    rec = true;
                }
            }
        }
    }
    if let Some(cut) = cut {
        if rec
            || (!seen
                && fs::symlink_metadata(wt)
                    .and_then(|m| m.modified())
                    .map_or(true, |t| t >= cut))
        {
            return Err("too_recent");
        }
    }
    Ok(())
}
