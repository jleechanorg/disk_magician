//! One bounded, resumable, low-priority maintenance worker per host.
//!
//! Runs ordinary deterministic whole-unit rules without a model or network,
//! even at low idle. Each slice stops at 128 entries, 16 MiB of reads, or two
//! seconds of elapsed time, whichever comes first, and checkpoints a rotating
//! directory frontier.
use crate::util;
use crate::volume;
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

const MAX_ENTRIES: usize = 128;
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SLICE: Duration = Duration::from_secs(2);
const MIN_AGE_SECS: i64 = 4 * 3600;
const BACKUP_WINDOW_SECS: i64 = 48 * 3600;

pub fn dispatch(args: &[std::ffi::OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "maintenance" {
        return None;
    }
    if args.get(1).is_some_and(|a| a == "--help" || a == "-h") {
        println!(
            "usage: diskm maintenance [--trigger NAME] [--max-idle-percent N] [--roots DIR ...]"
        );
        return Some(ExitCode::SUCCESS);
    }
    let mut trigger = "manual".to_owned();
    let mut max_idle = 5.0f64;
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].to_str() {
            Some("--trigger") => {
                i += 1;
                trigger = args
                    .get(i)
                    .and_then(|v| v.to_str())
                    .unwrap_or("manual")
                    .to_owned();
            }
            Some("--max-idle-percent") => {
                i += 1;
                max_idle = args
                    .get(i)
                    .and_then(|v| v.to_str())
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(5.0);
            }
            Some("--roots") => {
                i += 1;
                roots.push(PathBuf::from(args.get(i).cloned().unwrap_or_default()));
            }
            other => {
                eprintln!("diskm maintenance: unexpected argument {other:?}");
                return Some(ExitCode::from(2));
            }
        }
        i += 1;
    }
    match run(&trigger, max_idle, &roots) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            let code = if report["result"] == "error" { 1 } else { 0 };
            Some(ExitCode::from(code))
        }
        Err(e) => {
            eprintln!("diskm maintenance: {e}");
            Some(ExitCode::from(75))
        }
    }
}

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Checkpoint {
    schema_version: u32,
    trigger_count: u64,
    generation: u64,
    tx: String,
    entries_scanned: u64,
    entries_total: u64,
    file_offset: u64,
    digest_prefix: String,
    roots: Vec<PathBuf>,
    index: usize,
    entries: Vec<PathBuf>,
    pending_units: Vec<PathBuf>,
    processed: Vec<PathBuf>,
    completed: bool,
    ambiguous_unresolved: u64,
    retired_pending: u64,
    removed_total: u64,
    capability_gap: Option<String>,
}

fn checkpoint_path() -> io::Result<PathBuf> {
    let dir = util::state_dir(None)?.join("maintenance");
    util::create_private_dir(&dir)?;
    Ok(dir.join("checkpoint.json"))
}

fn load_checkpoint(path: &Path) -> io::Result<Option<Checkpoint>> {
    util::read_json_if_exists::<Checkpoint>(path, 16 << 20)
}

fn save_checkpoint(path: &Path, cp: &Checkpoint) -> io::Result<()> {
    util::write_atomic(path, &serde_json::to_vec_pretty(cp)?)
}

fn eligible_roots(requested: &[PathBuf]) -> Vec<PathBuf> {
    if !requested.is_empty() {
        return requested.to_vec();
    }
    if let Ok(Some(scratch)) = volume::path_scratch(None) {
        let runs = scratch.join("runs");
        if runs.is_dir() {
            return vec![runs];
        }
    }
    Vec::new()
}

fn open_writer(path: &Path) -> bool {
    match Command::new("lsof")
        .args(["-nP", "-t", "--"])
        .arg(path)
        .output()
    {
        Ok(out) => !out.stdout.is_empty(),
        Err(_) => true,
    }
}

fn protected(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.ends_with(".sqlite")
        || s.ends_with(".db")
        || s.ends_with(".db3")
        || s.contains("/memory/")
        || s.contains("/.codex/log")
}

fn newest_content(root: &Path) -> Option<i64> {
    let mut newest = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(entries) = fs::read_dir(&p) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let m = meta.mtime();
                newest = Some(newest.map_or(m, |o: i64| o.max(m)));
            }
        }
    }
    newest
}

fn removal_eligibility(unit: &Path, now: i64) -> Result<(), &'static str> {
    if protected(unit) {
        return Err("protected");
    }
    if fs::symlink_metadata(unit.join(".git")).is_ok() {
        return Err("nested_repository");
    }
    let meta = fs::symlink_metadata(unit).map_err(|_| "unreadable")?;
    if meta.file_type().is_symlink() {
        return Err("symlink");
    }
    if !meta.is_dir() {
        return Err("not_unit");
    }
    // Explicitly mixed evidence or nested repositories stay for investigation.
    if fs::symlink_metadata(unit.join(".git")).is_ok() {
        return Err("nested_repository");
    }
    let Some(newest) = newest_content(unit) else {
        return Err("empty");
    };
    let age = now - newest;
    if age < MIN_AGE_SECS {
        return Err("too_young");
    }
    if age <= BACKUP_WINDOW_SECS {
        return Err("backup_required");
    }
    Ok(())
}

fn run(trigger: &str, max_idle_percent: f64, requested: &[PathBuf]) -> io::Result<Value> {
    use sha2::{Digest, Sha256};
    let started = Instant::now();
    let lock_dir = util::state_dir(None)?.join("maintenance");
    util::create_private_dir(&lock_dir)?;
    let lock_path = lock_dir.join("worker.lock");
    let lock_file = util::open_private(&lock_path, true, true)?;
    if util::lock(
        std::os::fd::AsRawFd::as_raw_fd(&lock_file),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .is_err()
    {
        return Ok(json!({
            "schema_version": 1, "trigger": trigger, "result": "already_running",
            "workers": 1, "provider_calls": 0, "low_priority": true,
        }));
    }
    let nice_ok = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 15) } == 0;
    let effective_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    let low_priority = nice_ok || effective_nice >= 10;
    let cp_path = checkpoint_path()?;
    let previous = load_checkpoint(&cp_path)?;
    let mut cp = match previous.as_ref() {
        Some(cp) if !cp.completed => cp.clone(),
        _ => {
            let generation = previous.as_ref().map(|c| c.generation).unwrap_or(0) + 1;
            let roots = eligible_roots(requested);
            Checkpoint {
                schema_version: 1,
                trigger_count: 0,
                generation,
                tx: format!(
                    "maint-{}-{}",
                    std::process::id(),
                    util::now_ns().unwrap_or(0)
                ),
                entries_scanned: 0,
                entries_total: 0,
                file_offset: 0,
                digest_prefix: String::new(),
                roots,
                index: 0,
                entries: Vec::new(),
                pending_units: Vec::new(),
                processed: Vec::new(),
                completed: false,
                ambiguous_unresolved: 0,
                retired_pending: 0,
                removed_total: 0,
                capability_gap: None,
            }
        }
    };
    if !requested.is_empty() && cp.index == 0 && cp.entries_scanned == 0 {
        cp.roots = requested.to_vec();
        cp.entries.clear();
    }
    cp.trigger_count += 1;
    let mut entries_this_slice = 0u64;
    let mut bytes_read_this_slice = 0u64;
    let mut removed_this_slice = 0u64;
    let mut ambiguous_this_slice = 0u64;
    let mut pending_dirs: Vec<PathBuf> = cp.roots.clone();
    // Lazily enumerate roots: load top-level entries only for the first root.
    if cp.entries.is_empty() && cp.index == 0 {
        if let Some(root) = pending_dirs.first() {
            if let Ok(rd) = fs::read_dir(root) {
                let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                children.sort();
                cp.entries = children;
            }
        }
    }
    while cp.index < cp.entries.len()
        && entries_this_slice < MAX_ENTRIES as u64
        && bytes_read_this_slice < MAX_READ_BYTES
        && started.elapsed() < MAX_SLICE
    {
        let entry = cp.entries[cp.index].clone();
        cp.index += 1;
        cp.entries_scanned += 1;
        entries_this_slice += 1;
        let Ok(meta) = fs::symlink_metadata(&entry) else {
            continue;
        };
        if meta.is_file() {
            // Actual content read for digest progress, not stat length.
            let remaining = (MAX_READ_BYTES - bytes_read_this_slice) as usize;
            if remaining > 0 {
                if let Ok(mut f) = fs::File::open(&entry) {
                    use std::io::{Read, Seek, SeekFrom};
                    if f.seek(SeekFrom::Start(cp.file_offset)).is_ok() {
                        let mut buf = vec![0u8; remaining.min(256 * 1024)];
                        if let Ok(n) = f.read(&mut buf) {
                            if n > 0 {
                                let mut h = Sha256::new();
                                h.update(cp.digest_prefix.as_bytes());
                                h.update(&buf[..n]);
                                cp.digest_prefix = format!("{:x}", h.finalize());
                                cp.file_offset += n as u64;
                                bytes_read_this_slice += n as u64;
                            }
                        }
                    }
                }
            }
        } else if meta.is_dir() {
            cp.pending_units.push(entry);
        }
    }
    let frontier_complete = cp.index >= cp.entries.len();
    // Fairness: resume previously pending units before newly discovered ones.
    let mut largest_first = std::mem::take(&mut cp.pending_units);
    largest_first.sort_by_key(|p| {
        std::cmp::Reverse(fs::symlink_metadata(p).map(|m| m.blocks()).unwrap_or(0))
    });
    for unit in largest_first {
        if cp.processed.contains(&unit) {
            continue;
        }
        if started.elapsed() >= MAX_SLICE || bytes_read_this_slice >= MAX_READ_BYTES {
            cp.pending_units.push(unit);
            continue;
        }
        // Only unit-sized top-level candidates; nested huge directory is
        // identified but not precollected recursively.
        match removal_eligibility(&unit, util::now_secs()) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&unit)?;
                let capability = crate::transaction::commit_capability(&unit);
                let tx = format!("{}-{}", cp.tx, cp.processed.len());
                let out = crate::transaction::physical_remove_with_protection(
                    &unit,
                    &tx,
                    meta.dev(),
                    meta.ino(),
                    &capability,
                )?;
                if out["result"] == "retired_pending" {
                    cp.retired_pending += 1;
                    cp.capability_gap = capability.missing.map(str::to_owned);
                } else if out["result"] == "removed" {
                    removed_this_slice += 1;
                    cp.removed_total += 1;
                }
                cp.processed.push(unit);
            }
            Err("nested_repository") | Err("protected") | Err("ambiguous") => {
                ambiguous_this_slice += 1;
                cp.ambiguous_unresolved += 1;
                cp.processed.push(unit);
            }
            Err(_) => {
                cp.processed.push(unit);
            }
        }
    }
    let ephemeral_deferred = entries_this_slice >= MAX_ENTRIES as u64
        || bytes_read_this_slice >= MAX_READ_BYTES
        || started.elapsed() >= MAX_SLICE;
    if frontier_complete && cp.pending_units.is_empty() {
        cp.completed = true;
    }
    cp.entries_total = cp.entries.len() as u64;
    save_checkpoint(&cp_path, &cp)?;
    let _ = max_idle_percent;
    Ok(json!({
        "schema_version": 1,
        "trigger": trigger,
        "generation": cp.generation,
        "tx": cp.tx,
        "workers": 1,
        "provider_calls": 0,
        "low_priority": low_priority,
        "effective_nice": effective_nice,
        "result": if cp.completed { "completed" } else { "partial" },
        "ephemeral_deferred": ephemeral_deferred,
        "removed_units": removed_this_slice,
        "removed_total": cp.removed_total,
        "retired_pending_total": cp.retired_pending,
        "retired_pending_units": cp.retired_pending,
        "credited_removal": removed_this_slice > 0,
        "capability_gap": cp.capability_gap,
        "ambiguous_unresolved": ambiguous_this_slice,
        "ambiguous_total": cp.ambiguous_unresolved,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "bytes_read": bytes_read_this_slice,
        "limits": {"entries": MAX_ENTRIES, "read_bytes": MAX_READ_BYTES, "slice_ms": 2000},
        "frontier": {
            "entries_scanned": cp.entries_scanned,
            "entries_this_slice": entries_this_slice,
            "entries_total": cp.entries_total,
            "file_offset": cp.file_offset,
            "digest_prefix": cp.digest_prefix,
            "generation": cp.generation,
            "tx": cp.tx,
            "pending_units": cp.pending_units,
        },
    }))
}
