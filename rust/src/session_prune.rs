//! Standing `SESSION_STORE_FLOOR_DAYS` retention pruning for agent session stores.

use crate::job_receipt::{self, create_once, Completion};
use crate::scratch_file_transaction::{open_paths_any_until, rename_exclusive};
use crate::scratch_target::{deletion_log_path, flush_audit};
use crate::time_windows::{
    EXPIRED_SWEEP_DEADLINE, GEMINI_ARTIFACT_FLOOR_DAYS, SESSION_STORE_FLOOR_DAYS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;
use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const STORES: &[&str] = &[
    ".codex/sessions",
    ".codex/sessions_archive",
    ".claude/projects",
    ".gemini/antigravity-cli/brain",
    ".hermes/sessions",
    ".pi/agent/sessions",
];

#[derive(Default, Serialize)]
struct Counts {
    eligible_files: u64,
    eligible_bytes: u64,
    removed_files: u64,
    removed_dirs: u64,
    freed_bytes: u64,
    artifact_eligible_files: u64,
    artifact_eligible_bytes: u64,
    artifact_removed_files: u64,
    artifact_freed_bytes: u64,
    protected_skipped: u64,
    unreadable: u64,
    recovery_required: u64,
    recovery_verified: u64,
}

#[derive(Serialize)]
struct StoreReport {
    root: PathBuf,
    exists: bool,
    #[serde(flatten)]
    counts: Counts,
}

struct Ctx {
    home: PathBuf,
    home_dev: u64,
    uid: u32,
    cutoff: SystemTime,
    deadline: Instant,
    timed_out: bool,
    nonce: u64,
    started_ns: u128,
    min_days: u32,
    artifact_cutoff: Option<SystemTime>,
    holds: Option<crate::evidence_holds::Holds>,
    intent_dir: PathBuf,
    session_backup: Option<crate::run_handoff::PrivateMedia>,
}

#[derive(Serialize, Deserialize)]
struct StageIntent {
    pid: u32,
    store_rel: String,
    orig_rel: PathBuf,
    stage_rel: PathBuf,
    ino: u64,
    bytes: u64,
    min_days: u32,
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "session-prune" {
        return None;
    }
    Some(match run(&args[1..]) {
        Ok(rep) => {
            println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
            let partial = rep["timed_out"] == true || rep["totals"]["unreadable"] != 0;
            ExitCode::from(if partial { 75 } else { 0 })
        }
        Err(e) => {
            eprintln!("diskm session-prune: {e}");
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

pub(crate) fn has_db_ext(low: &str) -> bool {
    let bytes = low.as_bytes();
    let mut i = 0;
    while let Some(off) = low[i..].find(".db") {
        let mut after = i + off + 3;
        if bytes.get(after) == Some(&b'3') {
            after += 1;
        }
        if bytes.get(after).is_none_or(|b| !b.is_ascii_alphanumeric()) {
            return true;
        }
        i = i + off + 3;
    }
    false
}

pub(crate) fn protected_data(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low == "memory.md" || low.contains(".sqlite") || has_db_ext(&low)
}

fn protected(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    protected_data(&low)
        || low.starts_with(".diskm-prune.")
        || matches!(
            low.as_str(),
            "settings.json" | "settings.local.json" | ".gitignore"
        )
}

fn gemini_artifact(rel: &Path) -> bool {
    let Some(path) = rel.to_str() else {
        return false;
    };
    let Some((uuid, suffix)) = path.split_once("/.system_generated/") else {
        return false;
    };
    if uuid.len() != 36
        || !uuid.chars().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    {
        return false;
    }
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match suffix.split('/').collect::<Vec<_>>().as_slice() {
        ["steps", step, "output.txt"] => number(step),
        ["tasks", file] => file
            .strip_prefix("task-")
            .and_then(|s| s.strip_suffix(".log"))
            .is_some_and(number),
        ["logs", "media", file] => file
            .strip_suffix(".jpg")
            .or_else(|| file.strip_suffix(".png"))
            .and_then(|v| v.strip_prefix("step_"))
            .and_then(|v| v.split_once("_media_"))
            .is_some_and(|(step, index)| number(step) && number(index)),
        _ => false,
    }
}

fn held(path: &Path, holds: Option<&crate::evidence_holds::Holds>) -> bool {
    holds.is_some_and(|map| {
        map.keys()
            .any(|held| crate::scratch_expired::held_under(path, held))
    })
}

fn parse_pos<T: std::str::FromStr + PartialOrd>(
    it: &mut std::slice::Iter<'_, OsString>,
    flag: &str,
    floor: T,
) -> io::Result<T> {
    it.next()
        .and_then(|v| v.to_str())
        .and_then(|v| v.parse::<T>().ok())
        .filter(|n| *n >= floor)
        .ok_or_else(|| bad(flag))
}

fn precheck_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("state directory is not a real directory"));
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let probe = dir.join(format!(".probe-{}-{nonce}", std::process::id()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn pid_dead(pid: u32) -> bool {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    p > 0
        && unsafe { libc::kill(p, 0) } != 0
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn emit_audit(log: &Path, target: &Path, freed_bytes: u64, note: &str) -> io::Result<()> {
    let ts = job_receipt::timestamp(SystemTime::now())?;
    let safe = target.to_string_lossy().replace(['\t', '\r', '\n'], " ");
    let kib = freed_bytes.div_ceil(1024);
    let row = format!("{ts}\tdiskm-session-prune\tsession_prune\t{kib}\t{safe}\t{note}\n");
    if let Err(err) = flush_audit(&mut Some((log.to_path_buf(), row.clone())), false) {
        eprintln!("diskm session-prune: audit log failed ({err}); pending row: {row}");
        return Err(err);
    }
    Ok(())
}

fn finish_missing_stage_intent(
    intent: &StageIntent,
    intent_path: &Path,
    home: &Path,
    del_log: Option<&Path>,
    orig_intact: bool,
) -> io::Result<u64> {
    if !orig_intact {
        if let Some(log) = del_log {
            let target = home.join(&intent.store_rel).join(&intent.orig_rel);
            let note = format!(
                "min_days={} files=1 dirs=0 bytes={} recovered_audit=1",
                intent.min_days, intent.bytes
            );
            emit_audit(log, &target, intent.bytes, &note)?;
        }
    }
    Ok(u64::from(fs::remove_file(intent_path).is_err()))
}

fn recover_interrupted_stages(
    home_fd: &File,
    home: &Path,
    del_log: Option<&Path>,
    ctx: &mut Ctx,
) -> io::Result<u64> {
    let Ok(entries) = fs::read_dir(&ctx.intent_dir) else {
        return Ok(1);
    };
    let mut unreadable = 0u64;
    for entry in entries {
        if Instant::now() >= ctx.deadline {
            ctx.timed_out = true;
            break;
        }
        let Ok(entry) = entry else {
            unreadable += 1;
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(OsStr::to_str) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read(&path) else {
            unreadable += 1;
            continue;
        };
        let Ok(intent) = serde_json::from_slice::<StageIntent>(&raw) else {
            unreadable += 1;
            continue;
        };
        if !STORES.contains(&intent.store_rel.as_str())
            || intent.stage_rel.parent() != intent.orig_rel.parent()
            || !intent
                .stage_rel
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|n| n.starts_with(".diskm-prune."))
        {
            unreadable += 1;
            continue;
        }
        if !pid_dead(intent.pid) {
            continue;
        }
        let store_fd =
            match open_dir_rel(home_fd, Path::new(&intent.store_rel), ctx.home_dev, ctx.uid) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    unreadable +=
                        finish_missing_stage_intent(&intent, &path, home, del_log, false)?;
                    continue;
                }
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
        let (parent_opt, stage_c) = match open_verified_parent(&store_fd, &intent.stage_rel, ctx) {
            Ok(v) => v,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                unreadable += finish_missing_stage_intent(&intent, &path, home, del_log, false)?;
                continue;
            }
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        let Some(orig_c) = intent
            .orig_rel
            .file_name()
            .and_then(|n| CString::new(n.as_bytes()).ok())
        else {
            unreadable += 1;
            continue;
        };
        let pfd = parent_opt
            .as_ref()
            .map_or(store_fd.as_raw_fd(), AsRawFd::as_raw_fd);
        match fstat_matches_reg(pfd, &stage_c, intent.ino, None, ctx) {
            Ok(None) => {
                let orig_intact = matches!(
                    fstat_matches_reg(pfd, &orig_c, intent.ino, None, ctx),
                    Ok(Some(true))
                );
                unreadable +=
                    finish_missing_stage_intent(&intent, &path, home, del_log, orig_intact)?;
                continue;
            }
            Ok(Some(true)) => {}
            Ok(Some(false)) | Err(_) => {
                unreadable += 1;
                continue;
            }
        }
        match rename_exclusive(pfd, &stage_c, pfd, &orig_c) {
            Ok(()) => {
                if fs::remove_file(&path).is_err() {
                    unreadable += 1;
                }
            }
            Err(err) => {
                eprintln!(
                    "diskm session-prune: recovery restore failed ({err}); keeping intent {}",
                    path.display()
                );
                unreadable += 1;
            }
        }
    }
    Ok(unreadable)
}

fn check_dir_fd(f: &File, dev: u64, uid: u32) -> io::Result<()> {
    let m = f.metadata()?;
    if !m.is_dir() || m.dev() != dev || m.uid() != uid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "dir identity mismatch",
        ));
    }
    Ok(())
}

fn open_dir_rel(base: &File, rel: &Path, dev: u64, uid: u32) -> io::Result<File> {
    let mut cur: Option<File> = None;
    for comp in rel.components() {
        let Component::Normal(part) = comp else {
            return Err(bad("non-normal path component"));
        };
        let cname = CString::new(part.as_bytes()).map_err(|_| bad("nul in path"))?;
        let parent_fd = cur.as_ref().map_or(base.as_raw_fd(), AsRawFd::as_raw_fd);
        let fd = unsafe {
            libc::openat(
                parent_fd,
                cname.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let next = unsafe { File::from_raw_fd(fd) };
        check_dir_fd(&next, dev, uid)?;
        cur = Some(next);
    }
    cur.ok_or_else(|| bad("empty relative path"))
}

fn run(args: &[OsString]) -> io::Result<Value> {
    let (mut clean, mut min_days) = (false, SESSION_STORE_FLOOR_DAYS);
    let mut explicit_min_days = false;
    let (mut budget, mut state_dir) = (EXPIRED_SWEEP_DEADLINE, None::<PathBuf>);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.to_str().ok_or_else(|| bad("non-UTF-8 arg"))? {
            "--clean" => clean = true,
            "--min-days" => {
                min_days = parse_pos(&mut it, "--min-days", SESSION_STORE_FLOOR_DAYS)?;
                explicit_min_days = true;
            }
            "--deadline-ms" => {
                budget = Duration::from_millis(parse_pos(&mut it, "--deadline-ms", 1)?)
            }
            "--state-dir" => {
                let s = it.next().and_then(|v| v.to_str()).filter(|v| !v.is_empty());
                state_dir = Some(PathBuf::from(s.ok_or_else(|| bad("--state-dir"))?));
            }
            other => return Err(bad(other)),
        }
    }
    let deadline = Instant::now()
        .checked_add(budget)
        .ok_or_else(|| bad("--deadline-ms overflow"))?;
    let started = SystemTime::now();
    let state = job_receipt::state_dir(state_dir.as_deref())?;
    precheck_dir(&state.join("receipts").join("session-prune"))?;
    let intent_dir = state.join("session-prune-intent");
    if clean {
        precheck_dir(&intent_dir)?;
    }
    let del_log = clean
        .then(|| -> io::Result<PathBuf> {
            let log = deletion_log_path()?;
            flush_audit(&mut Some((log.clone(), String::new())), false)?;
            Ok(log)
        })
        .transpose()?;
    let cutoff = started
        .checked_sub(Duration::from_secs(u64::from(min_days) * 86_400))
        .ok_or_else(|| io::Error::other("cutoff underflow"))?;
    let artifact_cutoff = (!explicit_min_days)
        .then(|| {
            started.checked_sub(Duration::from_secs(
                u64::from(GEMINI_ARTIFACT_FLOOR_DAYS) * 86_400,
            ))
        })
        .flatten();
    let cutoff_epoch = cutoff
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let home_os = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?;
    let home = fs::canonicalize(PathBuf::from(home_os))?;
    let home_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&home)?;
    let home_dev = home_fd.metadata()?.dev();
    let started_ns = started
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let mut ctx = Ctx {
        home: home.clone(),
        home_dev,
        uid: unsafe { libc::geteuid() },
        cutoff,
        deadline,
        timed_out: false,
        nonce: 0,
        started_ns,
        min_days,
        artifact_cutoff,
        holds: job_receipt::read_json_if_exists(&state.join("evidence-holds.json"), 16 << 20)?,
        intent_dir,
        session_backup: crate::volume_config::session_private_media(&home)
            .ok()
            .flatten(),
    };

    let (mut totals, mut stores) = (Counts::default(), Vec::new());
    if clean {
        totals.unreadable +=
            recover_interrupted_stages(&home_fd, &home, del_log.as_deref(), &mut ctx)?;
    }
    for rel in STORES {
        let root = home.join(rel);
        let (mut c, mut cands, mut dirs) = (Counts::default(), Vec::new(), Vec::new());
        let exists = match open_dir_rel(&home_fd, Path::new(rel), ctx.home_dev, ctx.uid) {
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e)
                if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
                    || e.kind() == ErrorKind::PermissionDenied && e.raw_os_error().is_none() =>
            {
                c.protected_skipped += 1;
                false
            }
            Err(_) => {
                c.unreadable += 1;
                false
            }
            Ok(root_fd) => {
                walk(
                    &root_fd,
                    &root,
                    Path::new(""),
                    &mut ctx,
                    &mut c,
                    &mut cands,
                    &mut dirs,
                );
                if clean {
                    let mut pruned_parents = if !cands.is_empty() {
                        remove_closed(
                            &root_fd,
                            rel,
                            &root,
                            &cands,
                            del_log.as_deref(),
                            &mut ctx,
                            &mut c,
                        )?
                    } else {
                        HashSet::new()
                    };
                    if !ctx.timed_out {
                        for d in dirs {
                            if Instant::now() >= ctx.deadline {
                                ctx.timed_out = true;
                                break;
                            }
                            let full_dir = root.join(&d);
                            let is_empty = fs::read_dir(&full_dir)
                                .ok()
                                .is_some_and(|mut it| it.next().is_none());
                            if !is_empty {
                                continue;
                            }
                            let Ok(anchored) = open_dir_rel(&root_fd, &d, ctx.home_dev, ctx.uid)
                                .and_then(|f| f.metadata())
                            else {
                                continue;
                            };
                            let dir_aged = anchored.modified().ok().is_some_and(|m| m < ctx.cutoff);
                            if !pruned_parents.contains(&d) && !dir_aged {
                                continue;
                            }
                            match probe_open(&[full_dir.as_path()], &mut ctx, &mut c) {
                                Some(false) => {}
                                Some(true) => {
                                    c.protected_skipped += 1;
                                    continue;
                                }
                                None if ctx.timed_out => break,
                                None => continue,
                            }
                            let still_same =
                                fs::symlink_metadata(&full_dir).ok().is_some_and(|m| {
                                    !m.file_type().is_symlink()
                                        && m.is_dir()
                                        && m.dev() == ctx.home_dev
                                        && m.ino() == anchored.ino()
                                });
                            if !still_same {
                                c.protected_skipped += 1;
                                continue;
                            }
                            match rmdir_verified(&root_fd, &d, anchored.ino(), &ctx) {
                                Ok(()) => {
                                    c.removed_dirs += 1;
                                    if let Some(p) =
                                        d.parent().filter(|p| !p.as_os_str().is_empty())
                                    {
                                        pruned_parents.insert(p.to_path_buf());
                                    }
                                }
                                Err(e)
                                    if e.kind() == ErrorKind::PermissionDenied
                                        && e.raw_os_error().is_none() =>
                                {
                                    c.protected_skipped += 1;
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::NotFound
                                            | ErrorKind::DirectoryNotEmpty
                                            | ErrorKind::AlreadyExists
                                    ) => {}
                                Err(_) => c.unreadable += 1,
                            }
                        }
                    }
                    if let Some(log) = del_log.as_deref().filter(|_| c.removed_dirs > 0) {
                        let note = format!(
                            "min_days={min_days} files=0 dirs={} bytes=0",
                            c.removed_dirs
                        );
                        emit_audit(log, &root, 0, &note)?;
                    }
                }
                true
            }
        };
        totals.eligible_files += c.eligible_files;
        totals.eligible_bytes += c.eligible_bytes;
        totals.removed_files += c.removed_files;
        totals.removed_dirs += c.removed_dirs;
        totals.freed_bytes += c.freed_bytes;
        totals.artifact_eligible_files += c.artifact_eligible_files;
        totals.artifact_eligible_bytes += c.artifact_eligible_bytes;
        totals.artifact_removed_files += c.artifact_removed_files;
        totals.artifact_freed_bytes += c.artifact_freed_bytes;
        totals.protected_skipped += c.protected_skipped;
        totals.unreadable += c.unreadable;
        totals.recovery_required += c.recovery_required;
        totals.recovery_verified += c.recovery_verified;
        stores.push(StoreReport {
            root,
            exists,
            counts: c,
        });
    }
    let mode = if clean { "clean" } else { "preview" };
    let report = json!({
        "command": "session-prune",
        "mode": mode,
        "min_days": min_days,
        "cutoff_epoch": cutoff_epoch,
        "artifact_min_days": artifact_cutoff.map(|_| GEMINI_ARTIFACT_FLOOR_DAYS),
        "timed_out": ctx.timed_out,
        "stores": stores,
        "totals": totals,
    });
    let comp = match (ctx.timed_out, totals.unreadable > 0) {
        (true, _) => Completion::Partial("deadline"),
        (false, true) => Completion::Partial("unreadable"),
        (false, false) => Completion::Success,
    };
    job_receipt::publish_terminal(
        &state,
        "session-prune",
        started,
        comp,
        json!({"mode": mode, "min_days": min_days, "artifact_min_days": report["artifact_min_days"]}),
        report["totals"].clone(),
        json!({"stores": STORES.len()}),
    )?;
    Ok(report)
}

fn open_verified_parent(
    root_fd: &File,
    rel: &Path,
    ctx: &Ctx,
) -> io::Result<(Option<File>, CString)> {
    let comps: Vec<&OsStr> = rel
        .components()
        .map(|c| match c {
            Component::Normal(s) => Ok(s),
            _ => Err(bad("non-normal component")),
        })
        .collect::<io::Result<_>>()?;
    let (leaf, parents) = comps.split_last().ok_or_else(|| bad("empty rel path"))?;
    let parent = if parents.is_empty() {
        check_dir_fd(root_fd, ctx.home_dev, ctx.uid)?;
        None
    } else {
        let mut p = PathBuf::new();
        for seg in parents {
            p.push(seg);
        }
        Some(open_dir_rel(root_fd, &p, ctx.home_dev, ctx.uid)?)
    };
    Ok((
        parent,
        CString::new(leaf.as_bytes()).map_err(|_| bad("nul in leaf"))?,
    ))
}

fn fstat_matches_reg(
    parent_fd: libc::c_int,
    name: &CString,
    expected_ino: u64,
    cutoff: Option<SystemTime>,
    ctx: &Ctx,
) -> io::Result<Option<bool>> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(parent_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        let err = io::Error::last_os_error();
        return if err.kind() == ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(err)
        };
    }
    let is_reg = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
    let id_ok = is_reg
        && st.st_nlink == 1
        && i128::from(st.st_dev) == i128::from(ctx.home_dev)
        && st.st_uid == ctx.uid
        && st.st_ino == expected_ino;
    let Some(cutoff) = cutoff.filter(|_| id_ok) else {
        return Ok(Some(id_ok));
    };
    if st.st_mtime < 0 {
        return Ok(Some(false));
    }
    let mtime = UNIX_EPOCH
        + Duration::new(
            st.st_mtime as u64,
            u32::try_from(st.st_mtime_nsec).unwrap_or(0),
        );
    Ok(Some(mtime < cutoff))
}

fn stat_matches(
    parent_fd: libc::c_int,
    name: &CString,
    expected_ino: u64,
    artifact: bool,
    ctx: &Ctx,
) -> io::Result<bool> {
    let cutoff = if artifact {
        ctx.artifact_cutoff
    } else {
        Some(ctx.cutoff)
    };
    let Some(age) = cutoff else { return Ok(false) };
    Ok(fstat_matches_reg(parent_fd, name, expected_ino, Some(age), ctx)?.unwrap_or(false))
}

struct Staged {
    parent: Option<File>,
    leaf: CString,
    stage: CString,
    orig_rel: PathBuf,
    orig_path: PathBuf,
    stage_path: PathBuf,
    intent_path: PathBuf,
    bytes: u64,
    ino: u64,
    artifact: bool,
}

fn restore_staged(s: &Staged, root_fd: &File, c: &mut Counts) {
    let pfd = s
        .parent
        .as_ref()
        .map_or(root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
    match rename_exclusive(pfd, &s.stage, pfd, &s.leaf) {
        Ok(()) => {
            let _ = fs::remove_file(&s.intent_path);
        }
        Err(err) => {
            eprintln!(
                "diskm session-prune: restore failed ({err}); stranded {} (original {}, intent {})",
                s.stage_path.display(),
                s.orig_path.display(),
                s.intent_path.display()
            );
            c.unreadable += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_verified(
    root_fd: &File,
    store_rel: &str,
    root: &Path,
    rel: &Path,
    bytes: u64,
    expected_ino: u64,
    artifact: bool,
    ctx: &mut Ctx,
    c: &mut Counts,
) -> Option<Staged> {
    let (parent, leaf) = match open_verified_parent(root_fd, rel, ctx) {
        Ok(v) => v,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(_) => {
            c.unreadable += 1;
            return None;
        }
    };
    let pfd = parent
        .as_ref()
        .map_or(root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
    match stat_matches(pfd, &leaf, expected_ino, artifact, ctx) {
        Ok(true) => {}
        Ok(false) => {
            c.protected_skipped += 1;
            return None;
        }
        Err(_) => {
            c.unreadable += 1;
            return None;
        }
    }
    ctx.nonce += 1;
    let pid = std::process::id();
    let stage_str = format!(".diskm-prune.{pid}.{}", ctx.nonce);
    let Ok(stage) = CString::new(stage_str.as_str()) else {
        c.unreadable += 1;
        return None;
    };
    let stage_rel = rel
        .parent()
        .map_or_else(|| PathBuf::from(&stage_str), |p| p.join(&stage_str));
    let intent_path = ctx
        .intent_dir
        .join(format!("{pid}-{}-{}.json", ctx.started_ns, ctx.nonce));
    let intent = StageIntent {
        pid,
        store_rel: store_rel.to_string(),
        orig_rel: rel.to_path_buf(),
        stage_rel,
        ino: expected_ino,
        bytes,
        min_days: if artifact {
            GEMINI_ARTIFACT_FLOOR_DAYS
        } else {
            ctx.min_days
        },
    };
    let Ok(intent_bytes) = serde_json::to_vec(&intent) else {
        c.unreadable += 1;
        return None;
    };
    if create_once(&intent_path, &intent_bytes).is_err() {
        c.unreadable += 1;
        return None;
    }
    match rename_exclusive(pfd, &leaf, pfd, &stage) {
        Ok(()) => {}
        Err(e) => {
            let _ = fs::remove_file(&intent_path);
            if e.kind() != ErrorKind::NotFound {
                c.unreadable += 1;
            }
            return None;
        }
    }
    let orig_path = root.join(rel);
    let stage_path = orig_path
        .parent()
        .map_or_else(|| root.join(&stage_str), |p| p.join(&stage_str));
    let staged = Staged {
        parent,
        leaf,
        stage,
        orig_rel: rel.to_path_buf(),
        orig_path,
        stage_path,
        intent_path,
        bytes,
        ino: expected_ino,
        artifact,
    };
    let sfd = staged
        .parent
        .as_ref()
        .map_or(root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
    match stat_matches(sfd, &staged.stage, expected_ino, artifact, ctx) {
        Ok(true) => Some(staged),
        Ok(false) => {
            restore_staged(&staged, root_fd, c);
            c.protected_skipped += 1;
            None
        }
        Err(_) => {
            restore_staged(&staged, root_fd, c);
            c.unreadable += 1;
            None
        }
    }
}

fn rmdir_verified(root_fd: &File, rel: &Path, expected_ino: u64, ctx: &Ctx) -> io::Result<()> {
    let (parent_opt, leaf) = open_verified_parent(root_fd, rel, ctx)?;
    let pfd = parent_opt
        .as_ref()
        .map_or(root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(pfd, leaf.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let same_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
        && i128::from(st.st_dev) == i128::from(ctx.home_dev)
        && st.st_uid == ctx.uid
        && st.st_ino == expected_ino;
    if !same_dir {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "dir inode mismatch",
        ));
    }
    if unsafe { libc::unlinkat(pfd, leaf.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn probe_open(paths: &[&Path], ctx: &mut Ctx, c: &mut Counts) -> Option<bool> {
    if Instant::now() >= ctx.deadline {
        ctx.timed_out = true;
        return None;
    }
    match open_paths_any_until(paths, ctx.deadline) {
        Ok(v) => Some(v),
        Err(e) if e.kind() == ErrorKind::TimedOut => {
            ctx.timed_out = true;
            None
        }
        Err(_) => {
            c.unreadable += paths.len() as u64;
            None
        }
    }
}

fn same_staged_version(meta: &fs::Metadata, expected: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file()
        && meta.dev() == expected.dev()
        && meta.ino() == expected.ino()
        && meta.uid() == expected.uid()
        && meta.nlink() == expected.nlink()
        && meta.len() == expected.len()
        && meta.mtime() == expected.mtime()
        && meta.mtime_nsec() == expected.mtime_nsec()
        && meta.ctime() == expected.ctime()
        && meta.ctime_nsec() == expected.ctime_nsec()
}

fn staged_recovery_digest_matches(s: &Staged, ctx: &Ctx) -> io::Result<Option<fs::Metadata>> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let receipt = s.intent_path.with_extension("recovery");
    let proof: Value = serde_json::from_slice(&fs::read(receipt)?)?;
    let Some(expected) = proof["sha256"].as_str() else {
        return Ok(None);
    };
    if proof["retention_days"] != 60 || proof["uri"].as_str().is_none_or(|uri| !uri.contains('#')) {
        return Ok(None);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&s.stage_path)?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.dev() != ctx.home_dev
        || before.uid() != ctx.uid
        || before.ino() != s.ino
        || before.nlink() != 1
    {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let digest_matches = format!("{:x}", sha2::Sha256::digest(bytes)) == expected;
    let after = file.metadata()?;
    if !digest_matches || !same_staged_version(&after, &before) {
        return Ok(None);
    }
    Ok(Some(after))
}

fn unlink_staged_if_unchanged(
    parent_fd: libc::c_int,
    name: &CString,
    expected: &fs::Metadata,
) -> io::Result<Option<bool>> {
    use std::os::fd::FromRawFd;
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(e)
        };
    }
    let current = unsafe { File::from_raw_fd(fd) }.metadata()?;
    if !same_staged_version(&current, expected) {
        return Ok(Some(false));
    }
    // Keep the path-bound check adjacent to unlink so a replacement or rewrite
    // after recovery hashing is preserved.
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), 0) } == 0 {
        Ok(Some(true))
    } else {
        let e = io::Error::last_os_error();
        if e.kind() == ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(e)
        }
    }
}

fn remove_closed(
    root_fd: &File,
    store_rel: &str,
    root: &Path,
    cands: &[(PathBuf, u64, u64, bool)],
    del_log: Option<&Path>,
    ctx: &mut Ctx,
    c: &mut Counts,
) -> io::Result<HashSet<PathBuf>> {
    let mut pruned_parents = HashSet::new();
    for chunk in cands.chunks(64) {
        if Instant::now() >= ctx.deadline {
            ctx.timed_out = true;
            return Ok(pruned_parents);
        }
        let mut staged = Vec::new();
        for (rel, bytes, ino, artifact) in chunk {
            if Instant::now() >= ctx.deadline {
                ctx.timed_out = true;
                break;
            }
            let mut recovery_uri = None;
            let generated = *artifact
                || (root.ends_with(".gemini/antigravity-cli/brain") && gemini_artifact(rel));
            if !generated {
                c.recovery_required += 1;
                let Some(policy) = ctx.session_backup.as_ref() else {
                    c.protected_skipped += 1;
                    continue;
                };
                let reviewed_path = Path::new(store_rel).join(rel);
                if !policy.reviewed.contains_key(&reviewed_path) {
                    c.protected_skipped += 1;
                    continue;
                }
                let source = root.join(rel);
                let Ok(meta) = fs::symlink_metadata(&source) else {
                    c.unreadable += 1;
                    continue;
                };
                let identity = crate::scratch_file_transaction::FileIdentity::read(&meta);
                match policy.upload_retention(
                    &ctx.home,
                    &reviewed_path,
                    Path::new("gcloud"),
                    ctx.deadline,
                    identity,
                    60,
                ) {
                    Ok(uri) => recovery_uri = Some(uri),
                    Err(_) => {
                        c.protected_skipped += 1;
                        continue;
                    }
                }
            }
            if let Some(item) = stage_verified(
                root_fd, store_rel, root, rel, *bytes, *ino, *artifact, ctx, c,
            ) {
                if let Some(uri) = recovery_uri {
                    let expected = ctx
                        .session_backup
                        .as_ref()
                        .and_then(|p| p.reviewed.get(&Path::new(store_rel).join(rel)));
                    let bytes = fs::read(&item.stage_path);
                    let digest = bytes.ok().map(|b| format!("{:x}", sha2::Sha256::digest(b)));
                    if expected != digest.as_ref() || uri.is_empty() {
                        restore_staged(&item, root_fd, c);
                        c.protected_skipped += 1;
                        continue;
                    }
                    let receipt = item.intent_path.with_extension("recovery");
                    let proof = serde_json::to_vec(
                        &serde_json::json!({"store":store_rel,"relative":rel,"sha256":digest,"uri":uri,"retention_days":60}),
                    )?;
                    if create_once(&receipt, &proof).is_err() {
                        restore_staged(&item, root_fd, c);
                        c.unreadable += 1;
                        continue;
                    }
                    c.recovery_verified += 1;
                }
                staged.push(item);
            }
        }
        if staged.is_empty() {
            if ctx.timed_out {
                return Ok(pruned_parents);
            }
            continue;
        }
        let refs: Vec<&Path> = staged
            .iter()
            .flat_map(|s| [s.stage_path.as_path(), s.orig_path.as_path()])
            .collect();
        let Some(any_open) = probe_open(&refs, ctx, c) else {
            for s in &staged {
                restore_staged(s, root_fd, c);
            }
            if ctx.timed_out {
                return Ok(pruned_parents);
            }
            continue;
        };
        // A hold can arrive during discovery or the open-file probe. Serialize
        // the last check with hold writers until this batch is committed.
        let _lock = {
            let state = ctx
                .intent_dir
                .parent()
                .expect("intent directory has a parent");
            let fresh =
                crate::evidence_holds::UpdateLock::acquire_before(state, Some(ctx.deadline))
                    .and_then(|lock| {
                        job_receipt::read_json_if_exists(
                            &state.join("evidence-holds.json"),
                            16 << 20,
                        )
                        .map(|holds| (lock, holds))
                    });
            let Ok((lock, holds)) = fresh else {
                for s in &staged {
                    restore_staged(s, root_fd, c);
                }
                if Instant::now() >= ctx.deadline {
                    ctx.timed_out = true;
                } else {
                    c.unreadable += staged.len() as u64;
                }
                return Ok(pruned_parents);
            };
            if Instant::now() >= ctx.deadline {
                ctx.timed_out = true;
                for s in &staged {
                    restore_staged(s, root_fd, c);
                }
                return Ok(pruned_parents);
            }
            ctx.holds = holds;
            lock
        };
        let mut chunk_intents = Vec::new();
        let mut chunk_bytes = 0u64;
        let mut chunk_artifacts = 0u64;
        for s in &staged {
            if any_open {
                match probe_open(&[s.stage_path.as_path(), s.orig_path.as_path()], ctx, c) {
                    Some(false) => {}
                    Some(true) => {
                        restore_staged(s, root_fd, c);
                        c.protected_skipped += 1;
                        continue;
                    }
                    None => {
                        restore_staged(s, root_fd, c);
                        continue;
                    }
                }
            }
            let pfd = s
                .parent
                .as_ref()
                .map_or(root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
            let path_bound = fs::symlink_metadata(&s.stage_path).ok().is_some_and(|m| {
                !m.file_type().is_symlink() && m.dev() == ctx.home_dev && m.ino() == s.ino
            });
            let still_eligible = path_bound
                && !held(&s.orig_path, ctx.holds.as_ref())
                && matches!(
                    stat_matches(pfd, &s.stage, s.ino, s.artifact, ctx),
                    Ok(true)
                );
            if !still_eligible {
                restore_staged(s, root_fd, c);
                c.protected_skipped += 1;
                continue;
            }
            // Rebind the private recovery proof after all uploads, open checks,
            // and hold serialization, immediately before irreversible removal.
            let generated = s.artifact
                || (root.ends_with(".gemini/antigravity-cli/brain")
                    && gemini_artifact(&s.orig_rel));
            let verified_version = if generated {
                None
            } else {
                match staged_recovery_digest_matches(s, ctx) {
                    Ok(Some(version)) => Some(version),
                    _ => {
                        restore_staged(s, root_fd, c);
                        c.protected_skipped += 1;
                        continue;
                    }
                }
            };
            let removed = if let Some(version) = verified_version {
                unlink_staged_if_unchanged(pfd, &s.stage, &version)
            } else if unsafe { libc::unlinkat(pfd, s.stage.as_ptr(), 0) } == 0 {
                Ok(Some(true))
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(err)
                }
            };
            match removed {
                Ok(Some(true)) => {
                    c.removed_files += 1;
                    c.freed_bytes += s.bytes;
                    if s.artifact {
                        c.artifact_removed_files += 1;
                        c.artifact_freed_bytes += s.bytes;
                        chunk_artifacts += 1;
                    }
                    chunk_bytes += s.bytes;
                    chunk_intents.push(s.intent_path.clone());
                    for anc in s.orig_rel.ancestors().skip(1) {
                        if !anc.as_os_str().is_empty() {
                            pruned_parents.insert(anc.to_path_buf());
                        }
                    }
                }
                Ok(Some(false)) => {
                    restore_staged(s, root_fd, c);
                    c.protected_skipped += 1;
                }
                Ok(None) => {
                    let _ = fs::remove_file(&s.intent_path);
                    c.protected_skipped += 1;
                }
                Err(_) => {
                    restore_staged(s, root_fd, c);
                    c.unreadable += 1;
                }
            }
        }
        if !chunk_intents.is_empty() {
            if let Some(log) = del_log {
                let note = format!(
                    "min_days={} files={} dirs=0 bytes={chunk_bytes} artifacts={chunk_artifacts} artifact_days={GEMINI_ARTIFACT_FLOOR_DAYS}",
                    ctx.min_days, chunk_intents.len()
                );
                emit_audit(log, root, chunk_bytes, &note)?;
            }
            for intent in chunk_intents {
                let _ = fs::remove_file(intent);
            }
        }
        if ctx.timed_out {
            return Ok(pruned_parents);
        }
    }
    Ok(pruned_parents)
}

fn walk(
    root_fd: &File,
    root: &Path,
    rel: &Path,
    ctx: &mut Ctx,
    c: &mut Counts,
    cands: &mut Vec<(PathBuf, u64, u64, bool)>,
    dirs: &mut Vec<PathBuf>,
) {
    if Instant::now() >= ctx.deadline {
        ctx.timed_out = true;
        return;
    }
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let expected_ino = if rel.as_os_str().is_empty() {
        let Ok(m) = root_fd.metadata() else {
            c.unreadable += 1;
            return;
        };
        m.ino()
    } else {
        match open_dir_rel(root_fd, rel, ctx.home_dev, ctx.uid) {
            Ok(f) => {
                let Ok(m) = f.metadata() else {
                    c.unreadable += 1;
                    return;
                };
                m.ino()
            }
            Err(e)
                if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
                    || (e.kind() == ErrorKind::PermissionDenied && e.raw_os_error().is_none()) =>
            {
                c.protected_skipped += 1;
                return;
            }
            Err(_) => {
                c.unreadable += 1;
                return;
            }
        }
    };
    let Ok(dir_meta) = fs::symlink_metadata(&dir) else {
        c.unreadable += 1;
        return;
    };
    if expected_ino != dir_meta.ino() || dir_meta.dev() != ctx.home_dev || dir_meta.uid() != ctx.uid
    {
        c.protected_skipped += 1;
        return;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        c.unreadable += 1;
        return;
    };
    for entry in entries {
        if Instant::now() >= ctx.deadline {
            ctx.timed_out = true;
            return;
        }
        let Ok(entry) = entry else {
            c.unreadable += 1;
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let child_rel = rel.join(&name);
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            c.unreadable += 1;
            continue;
        };
        if meta.file_type().is_symlink() || meta.dev() != ctx.home_dev || meta.uid() != ctx.uid {
            c.protected_skipped += 1;
            continue;
        }
        if meta.is_dir() {
            if name_str.eq_ignore_ascii_case("memory") {
                c.protected_skipped += 1;
            } else {
                walk(root_fd, root, &child_rel, ctx, c, cands, dirs);
            }
        } else if meta.is_file() {
            if protected(&name_str) || meta.nlink() != 1 {
                c.protected_skipped += 1;
                continue;
            }
            let Ok(modified) = meta.modified() else {
                c.unreadable += 1;
                continue;
            };
            let gemini_generated = root.ends_with(Path::new(".gemini/antigravity-cli/brain"))
                && gemini_artifact(&child_rel);
            if held(&root.join(&child_rel), ctx.holds.as_ref()) {
                c.protected_skipped += 1;
                continue;
            }
            let artifact = gemini_generated && ctx.artifact_cutoff.is_some();
            let cutoff = if artifact {
                ctx.artifact_cutoff.unwrap_or(ctx.cutoff)
            } else {
                ctx.cutoff
            };
            if modified < cutoff {
                let bytes = meta.blocks().saturating_mul(512);
                c.eligible_files += 1;
                c.eligible_bytes += bytes;
                if artifact {
                    c.artifact_eligible_files += 1;
                    c.artifact_eligible_bytes += bytes;
                }
                cands.push((child_rel, bytes, meta.ino(), artifact));
            }
        }
    }
    if !rel.as_os_str().is_empty() {
        dirs.push(rel.to_path_buf());
    }
}

#[cfg(test)]
#[path = "../tests/unit/staged_unlink.rs"]
mod staged_unlink_tests;
