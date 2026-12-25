//! Lightweight per-directory growth history for unmanaged home data.
//!
//! This is an inventory signal, not a deletion verdict. It samples direct
//! children of selected roots and persists allocated bytes and newest mtime.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ROOTS: &[&str] = &["work", "Scratch", ".worktrees", ".cache", "projects"];
const MAX_ENTRIES: usize = 20_000;
const SCAN_BUDGET: Duration = Duration::from_secs(2);
const BUCKETS_PER_RUN: usize = 4;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Sample {
    allocated_bytes: u64,
    newest_epoch: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Baseline {
    captured_epoch: u64,
    entries: BTreeMap<String, Sample>,
}

/// Compare the current inventory with the prior run and persist it for next time.
///
/// Roots are sampled one level deep so a single huge repository cannot make an
/// hourly report unbounded. `state_dir` should be the native Disk Magician state.
pub fn run(home: &Path, state_dir: &Path, now: SystemTime) -> io::Result<Value> {
    let path = state_dir.join("growth/baseline.json");
    let cursor_path = state_dir.join("growth/cursor.json");
    let old = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Baseline>(&bytes).ok());
    let epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let prior_age = old
        .as_ref()
        .map(|sample| epoch.saturating_sub(sample.captured_epoch));
    let mut cursor = fs::read(&cursor_path).ok().and_then(|b| serde_json::from_slice::<usize>(&b).ok()).unwrap_or(0);
    let (current, complete_names, next_cursor, coverage_complete) = collect(home, cursor)?;
    cursor = next_cursor;
    let mut deltas = Vec::new();
    if let Some(old) = &old {
        for (name, sample) in &current {
            if !complete_names.contains(name) { continue; }
            let Some(previous) = old.entries.get(name) else { continue; };
            let delta = sample
                .allocated_bytes
                .saturating_sub(previous.allocated_bytes);
            if delta > 0 {
                deltas.push(json!({
                    "path": name,
                    "allocated_bytes": sample.allocated_bytes,
                    "previous_allocated_bytes": previous.allocated_bytes,
                    "growth_bytes": delta,
                    "newest_epoch": sample.newest_epoch,
                }));
            }
        }
    }
    deltas.sort_by_key(|entry| std::cmp::Reverse(entry["growth_bytes"].as_u64().unwrap_or(0)));
    fs::create_dir_all(path.parent().expect("baseline has parent"))?;
    let mut entries = old.map_or_else(BTreeMap::new, |baseline| baseline.entries);
    for (name, sample) in current { if complete_names.contains(&name) { entries.insert(name, sample); } }
    let next = Baseline { captured_epoch: epoch, entries };
    crate::preview::write_checkpoint(&path, &next)?;
    crate::preview::write_checkpoint(&cursor_path, &cursor)?;
    Ok(json!({
        "status": if old.is_some() { "compared" } else { "baseline_created" },
        "captured_epoch": epoch,
        "baseline_age_seconds": prior_age,
        "baseline_fresh": prior_age.is_some_and(|age| age <= 48 * 60 * 60),
        "coverage_complete": coverage_complete,
        "sampled_directories": next.entries.len(),
        "sampled_this_run": complete_names.len(),
        "growth": deltas,
        "note": "growth is a triage signal and grants no deletion authority"
    }))
}

struct Inventory {
    entries: BTreeMap<String, Sample>,
    complete: bool,
}

fn collect(home: &Path, cursor: usize) -> io::Result<(BTreeMap<String, Sample>, Vec<String>, usize, bool)> {
    let mut entries = BTreeMap::new();
    let mut complete = true;
    let deadline = Instant::now() + SCAN_BUDGET;
    // Include every direct home child, so escaped outputs such as pr6-standalone
    // remain visible even when they were written outside the named work roots.
    let mut paths = Vec::new();
    for child in fs::read_dir(home)? {
        let child = match child {
            Ok(child) => child,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let root = child.path();
        if root
            .file_name()
            .is_some_and(|name| ROOTS.iter().any(|known| name == *known))
        {
            let children = match fs::read_dir(&root) {
                Ok(children) => children,
                Err(_) => {
                    complete = false;
                    continue;
                }
            };
            for child in children {
                if entries.len() >= MAX_ENTRIES || Instant::now() >= deadline {
                    complete = false;
                    break;
                }
                let child = match child {
                    Ok(child) => child,
                    Err(_) => {
                        complete = false;
                        continue;
                    }
                };
                paths.push(child.path());
            }
        } else {
            paths.push(root);
        }
    }
    paths.sort();
    if paths.is_empty() { return Ok((entries, Vec::new(), 0, true)); }
    let start = cursor % paths.len();
    let count = BUCKETS_PER_RUN.min(paths.len());
    let mut complete_names = Vec::new();
    for offset in 0..count {
        if Instant::now() >= deadline { complete = false; break; }
        let path = &paths[(start + offset) % paths.len()];
        let key = path.to_string_lossy().into_owned();
        match measure(path, deadline, fs::metadata(home)?.dev()) {
            Ok(sample) => { entries.insert(key.clone(), sample); complete_names.push(key); }
            Err(_) => complete = false,
        }
    }
    Ok((entries, complete_names, (start + count) % paths.len(), complete && count == paths.len()))
}

fn measure(path: &Path, deadline: Instant, device: u64) -> io::Result<Sample> {
    let mut sample = Sample::default();
    let mut stack = vec![PathBuf::from(path)];
    let mut seen = 0usize;
    while let Some(path) = stack.pop() {
        seen += 1;
        if seen > MAX_ENTRIES || Instant::now() >= deadline {
            return Err(io::Error::other("scan budget"));
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || meta.dev() != device {
            continue;
        }
        sample.newest_epoch = sample.newest_epoch.max(
            meta.modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs()),
        );
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                stack.push(entry?.path());
            }
        } else if meta.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                sample.allocated_bytes += meta.blocks().saturating_mul(512);
            }
            #[cfg(not(unix))]
            {
                sample.allocated_bytes += meta.len();
            }
        }
    }
    Ok(sample)
}
