//! Standing >90d retention pruning for agent session stores.

use crate::job_receipt::{self, Completion};
use crate::scratch_file_transaction::open_paths_any_until;
use crate::scratch_target::{deletion_log_path, flush_audit};
use crate::time_windows::{EXPIRED_SWEEP_DEADLINE, SESSION_STORE_FLOOR_DAYS};
use serde::Serialize;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STORES: &[&str] = &[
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
    freed_bytes: u64,
    protected_skipped: u64,
    unreadable: u64,
}

#[derive(Serialize)]
struct StoreReport {
    root: PathBuf,
    exists: bool,
    #[serde(flatten)]
    counts: Counts,
}

struct Ctx {
    home_dev: u64,
    uid: u32,
    cutoff: SystemTime,
    deadline: Instant,
    timed_out: bool,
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

fn protected(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    name == "MEMORY.md"
        || low.contains(".sqlite")
        || low.contains(".db")
        || matches!(
            low.as_str(),
            "settings.json" | "settings.local.json" | ".gitignore"
        )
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

fn run(args: &[OsString]) -> io::Result<Value> {
    let (mut clean, mut min_days) = (false, SESSION_STORE_FLOOR_DAYS);
    let (mut budget, mut state_dir) = (EXPIRED_SWEEP_DEADLINE, None::<PathBuf>);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.to_str().ok_or_else(|| bad("non-UTF-8 arg"))? {
            "--clean" => clean = true,
            "--min-days" => min_days = parse_pos(&mut it, "--min-days", SESSION_STORE_FLOOR_DAYS)?,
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
    let started = SystemTime::now();
    let state = job_receipt::state_dir(state_dir.as_deref())?;
    if fs::symlink_metadata(&state).is_ok_and(|m| !m.is_dir()) {
        return Err(io::Error::other("state directory is not a directory"));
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
    let cutoff_epoch = cutoff
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let home_os = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?;
    let home = fs::canonicalize(PathBuf::from(home_os))?;
    let mut ctx = Ctx {
        home_dev: fs::symlink_metadata(&home)?.dev(),
        uid: unsafe { libc::geteuid() },
        cutoff,
        deadline: Instant::now() + budget,
        timed_out: false,
    };

    let (mut totals, mut stores) = (Counts::default(), Vec::new());
    for rel in STORES {
        let root = home.join(rel);
        let (mut c, mut cands, mut dirs) = (Counts::default(), Vec::new(), Vec::new());
        let exists = match fs::symlink_metadata(&root) {
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(_) => {
                c.unreadable += 1;
                false
            }
            Ok(m)
                if !m.file_type().is_symlink()
                    && m.is_dir()
                    && m.dev() == ctx.home_dev
                    && m.uid() == ctx.uid
                    && fs::canonicalize(&root).ok().as_deref() == Some(root.as_path()) =>
            {
                walk(&root, &root, &mut ctx, &mut c, &mut cands, &mut dirs);
                if clean && !cands.is_empty() {
                    remove_closed(&cands, &mut ctx, &mut c);
                    if !ctx.timed_out {
                        dirs.into_iter().for_each(|d| {
                            let _ = fs::remove_dir(d);
                        });
                    }
                }
                true
            }
            Ok(_) => {
                c.protected_skipped += 1;
                false
            }
        };
        if let Some(log) = del_log.as_ref().filter(|_| c.removed_files > 0) {
            let ts = job_receipt::timestamp(SystemTime::now())?;
            let safe = root.to_string_lossy().replace(['\t', '\r', '\n'], " ");
            let row = format!(
                "{ts}\tdiskm-session-prune\tsession_prune\t{}\t{safe}\tmin_days={min_days} files={}\n",
                c.freed_bytes, c.removed_files
            );
            if let Err(err) = flush_audit(&mut Some((log.clone(), row.clone())), false) {
                eprintln!("diskm session-prune: audit log failed ({err}); pending row: {row}");
                return Err(err);
            }
        }
        totals.eligible_files += c.eligible_files;
        totals.eligible_bytes += c.eligible_bytes;
        totals.removed_files += c.removed_files;
        totals.freed_bytes += c.freed_bytes;
        totals.protected_skipped += c.protected_skipped;
        totals.unreadable += c.unreadable;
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
        json!({"mode": mode, "min_days": min_days}),
        report["totals"].clone(),
        json!({"stores": STORES.len()}),
    )?;
    Ok(report)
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

fn remove_closed(cands: &[(PathBuf, u64)], ctx: &mut Ctx, c: &mut Counts) {
    for chunk in cands.chunks(64) {
        let refs: Vec<&Path> = chunk.iter().map(|(p, _)| p.as_path()).collect();
        let Some(any_open) = probe_open(&refs, ctx, c) else {
            if ctx.timed_out {
                return;
            }
            continue;
        };
        for (path, bytes) in chunk {
            if any_open {
                match probe_open(&[path.as_path()], ctx, c) {
                    Some(false) => {}
                    Some(true) => {
                        c.protected_skipped += 1;
                        continue;
                    }
                    None if ctx.timed_out => return,
                    None => continue,
                }
            }
            if fs::remove_file(path).is_ok() {
                c.removed_files += 1;
                c.freed_bytes += *bytes;
            }
        }
    }
}

fn walk(
    dir: &Path,
    root: &Path,
    ctx: &mut Ctx,
    c: &mut Counts,
    cands: &mut Vec<(PathBuf, u64)>,
    dirs: &mut Vec<PathBuf>,
) {
    if Instant::now() >= ctx.deadline {
        ctx.timed_out = true;
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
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
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            c.unreadable += 1;
            continue;
        };
        if meta.file_type().is_symlink() || meta.dev() != ctx.home_dev || meta.uid() != ctx.uid {
            c.protected_skipped += 1;
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if meta.is_dir() {
            if name_str == "memory" {
                c.protected_skipped += 1;
            } else {
                walk(&path, root, ctx, c, cands, dirs);
            }
        } else if meta.is_file() {
            if protected(&name_str) {
                c.protected_skipped += 1;
                continue;
            }
            let Ok(modified) = meta.modified() else {
                c.unreadable += 1;
                continue;
            };
            if modified < ctx.cutoff {
                let bytes = meta.blocks().saturating_mul(512);
                c.eligible_files += 1;
                c.eligible_bytes += bytes;
                cands.push((path, bytes));
            }
        }
    }
    if dir != root {
        dirs.push(dir.to_path_buf());
    }
}
