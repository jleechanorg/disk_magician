//! Standing >90d retention pruning for agent session stores.

use crate::job_receipt::{self, Completion};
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

const PROTECTED_EXTS: &[&str] = &[
    ".sqlite",
    ".sqlite-wal",
    ".sqlite-shm",
    ".db",
    ".db-wal",
    ".db-shm",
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

struct WalkCtx {
    home_dev: u64,
    uid: u32,
    cutoff: SystemTime,
    clean: bool,
    deadline: Instant,
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "session-prune" {
        return None;
    }
    Some(match run(&args[1..]) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            ExitCode::from(if report["timed_out"] == true { 75 } else { 0 })
        }
        Err(error) => {
            eprintln!("diskm session-prune: {error}");
            ExitCode::from(if error.kind() == ErrorKind::InvalidInput {
                2
            } else {
                1
            })
        }
    })
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, msg)
}

fn is_protected_file(name: &str) -> bool {
    if name == "MEMORY.md" {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    PROTECTED_EXTS.iter().any(|ext| lower.ends_with(ext))
        || matches!(
            lower.as_str(),
            "settings.json" | "settings.local.json" | ".gitignore"
        )
}

fn run(args: &[OsString]) -> io::Result<Value> {
    let (mut clean, mut min_days) = (false, SESSION_STORE_FLOOR_DAYS);
    let (mut deadline_dur, mut state_dir) = (EXPIRED_SWEEP_DEADLINE, None::<PathBuf>);
    let mut it = args.iter();
    let val = |it: &mut std::slice::Iter<'_, OsString>, flag: &str| -> io::Result<String> {
        it.next()
            .and_then(|v| v.to_str())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| bad(flag))
    };
    while let Some(arg) = it.next() {
        match arg.to_str().ok_or_else(|| bad("non-UTF-8 arg"))? {
            "--clean" => clean = true,
            "--min-days" => {
                min_days = val(&mut it, "--min-days")?
                    .parse::<u32>()
                    .ok()
                    .filter(|d| *d >= SESSION_STORE_FLOOR_DAYS)
                    .ok_or_else(|| bad("--min-days must be >= SESSION_STORE_FLOOR_DAYS"))?;
            }
            "--deadline-ms" => {
                let ms = val(&mut it, "--deadline-ms")?
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad("bad --deadline-ms"))?;
                deadline_dur = Duration::from_millis(ms);
            }
            "--state-dir" => state_dir = Some(PathBuf::from(val(&mut it, "--state-dir")?)),
            other => return Err(bad(other)),
        }
    }
    let started = SystemTime::now();
    let cutoff = started
        .checked_sub(Duration::from_secs(u64::from(min_days) * 86_400))
        .ok_or_else(|| io::Error::other("cutoff underflow"))?;
    let cutoff_epoch = cutoff
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let home = fs::canonicalize(PathBuf::from(
        std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?,
    ))?;
    let ctx = WalkCtx {
        home_dev: fs::symlink_metadata(&home)?.dev(),
        uid: unsafe { libc::geteuid() },
        cutoff,
        clean,
        deadline: Instant::now() + deadline_dur,
    };

    let (mut totals, mut stores, mut timed_out) = (Counts::default(), Vec::new(), false);
    for rel in STORES {
        let root = home.join(rel);
        let mut c = Counts::default();
        let exists = fs::symlink_metadata(&root).ok().is_some_and(|m| {
            !m.file_type().is_symlink()
                && m.is_dir()
                && m.dev() == ctx.home_dev
                && m.uid() == ctx.uid
                && fs::canonicalize(&root).ok().as_deref() == Some(root.as_path())
        });
        if exists {
            walk(&root, &root, &ctx, &mut c, &mut timed_out);
        }
        if clean && c.removed_files > 0 {
            if let (Ok(log), Ok(ts)) = (
                deletion_log_path(),
                job_receipt::timestamp(SystemTime::now()),
            ) {
                let safe = root.to_string_lossy().replace(['\t', '\r', '\n'], " ");
                let row = format!(
                    "{ts}\tdiskm-session-prune\tsession_prune\t{}\t{safe}\tmin_days={min_days} files={}\n",
                    c.freed_bytes, c.removed_files
                );
                let _ = flush_audit(&mut Some((log, row)), false);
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
    let report = json!({
        "command": "session-prune",
        "mode": if clean { "clean" } else { "preview" },
        "min_days": min_days,
        "cutoff_epoch": cutoff_epoch,
        "timed_out": timed_out,
        "stores": stores,
        "totals": totals,
    });
    if let Ok(state) = job_receipt::state_dir(state_dir.as_deref()) {
        let comp = if timed_out {
            Completion::Partial("deadline")
        } else {
            Completion::Success
        };
        let _ = job_receipt::publish_terminal(
            &state,
            "session-prune",
            started,
            comp,
            json!({"mode": report["mode"], "min_days": min_days}),
            report["totals"].clone(),
            json!({"stores": STORES.len()}),
        );
    }
    Ok(report)
}

fn walk(dir: &Path, root: &Path, ctx: &WalkCtx, counts: &mut Counts, timed_out: &mut bool) {
    if Instant::now() >= ctx.deadline {
        *timed_out = true;
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        counts.unreadable += 1;
        return;
    };
    for entry in entries {
        if Instant::now() >= ctx.deadline {
            *timed_out = true;
            return;
        }
        let Ok(entry) = entry else {
            counts.unreadable += 1;
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            counts.unreadable += 1;
            continue;
        };
        if meta.file_type().is_symlink() || meta.dev() != ctx.home_dev || meta.uid() != ctx.uid {
            counts.protected_skipped += 1;
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if meta.is_dir() {
            if name_str == "memory" {
                counts.protected_skipped += 1;
            } else {
                walk(&path, root, ctx, counts, timed_out);
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if is_protected_file(&name_str) {
            counts.protected_skipped += 1;
            continue;
        }
        let Ok(modified) = meta.modified() else {
            counts.unreadable += 1;
            continue;
        };
        if modified < ctx.cutoff {
            let bytes = meta.blocks().saturating_mul(512);
            counts.eligible_files += 1;
            counts.eligible_bytes += bytes;
            if ctx.clean && fs::remove_file(&path).is_ok() {
                counts.removed_files += 1;
                counts.freed_bytes += bytes;
            }
        }
    }
    if ctx.clean && dir != root && !*timed_out {
        let _ = fs::remove_dir(dir);
    }
}
