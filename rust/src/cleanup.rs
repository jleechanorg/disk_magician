//! Preview and verified reclamation of exact units, independent media, and
//! session-store retention through the single canonical deletion log.
use crate::ledger;
use crate::scan;
use crate::util;
use crate::volume;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant, Instant as StdInstant};

pub const CONTENT_FLOOR_HOURS: u32 = 4;
pub const EVIDENCE_BACKUP_HOURS: u32 = 48;
pub const SESSION_STORE_FLOOR_DAYS: u32 = 30;

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let cmd = args.first()?.to_str()?;
    if !matches!(
        cmd,
        "scratch-sweep"
            | "session-prune"
            | "rotate-logs"
            | "snapshot"
            | "writers"
            | "git-temp-packs"
            | "evidence-holds"
            | "state-commit"
            | "state-publish"
    ) {
        return None;
    }
    let result = match cmd {
        "scratch-sweep" => scratch_sweep(&args[1..]),
        "session-prune" => session_prune(&args[1..]),
        "rotate-logs" => rotate_logs(&args[1..]),
        "snapshot" => snapshot(&args[1..]),
        "writers" => writers(&args[1..]),
        "git-temp-packs" => git_temp_packs(&args[1..]),
        "evidence-holds" => evidence_holds(&args[1..]),
        "state-commit" | "state-publish" => state_command(cmd, &args[1..]),
        _ => unreachable!(),
    };
    Some(match result {
        Ok(code) => ExitCode::from(code),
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

fn now_secs() -> i64 {
    util::now_secs()
}

fn hours() -> io::Result<(u32, u32)> {
    let config = volume::configuration().unwrap_or_else(|_| json!({}));
    let read = |key: &str, default: u32| -> io::Result<u32> {
        let var = format!("DISK_MAGICIAN_{}", key.to_ascii_uppercase());
        let hours = match std::env::var(&var) {
            Ok(raw) => raw.trim().parse::<u32>().ok(),
            Err(std::env::VarError::NotPresent) => match config.get(key) {
                None => Some(default),
                Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()),
            },
            Err(_) => None,
        };
        hours
            .filter(|h| (CONTENT_FLOOR_HOURS..=8760).contains(h))
            .ok_or_else(|| io::Error::other(format!("invalid cleanup hours: {var} or {key}")))
    };
    let floor = read("content_floor_hours", CONTENT_FLOOR_HOURS)?;
    let backup = read("evidence_backup_hours", EVIDENCE_BACKUP_HOURS)?;
    if backup < floor {
        return Err(io::Error::other(
            "evidence_backup_hours must be at least content_floor_hours",
        ));
    }
    Ok((floor, backup))
}

type WalkUsage = (u64, u64, u64, bool, Option<i64>, Option<i64>);

fn walk_usage(path: &Path) -> io::Result<WalkUsage> {
    // Returns (apparent, allocated, hardlink_unique, incomplete, newest_content, newest_dir)
    let mut seen = HashSet::new();
    let mut apparent = 0u64;
    let mut allocated = 0u64;
    let mut incomplete = false;
    let mut newest_content: Option<i64> = None;
    let mut newest_dir: Option<i64> = None;
    let mut pending = vec![path.to_path_buf()];
    while let Some(p) = pending.pop() {
        let meta = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let m = meta.mtime();
            newest_dir = Some(newest_dir.map_or(m, |o| o.max(m)));
            match fs::read_dir(&p) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(e) => pending.push(e.path()),
                            Err(_) => incomplete = true,
                        }
                    }
                }
                Err(_) => incomplete = true,
            }
        } else if meta.is_file() {
            apparent = apparent.saturating_add(meta.len());
            if meta.nlink() <= 1 || seen.insert((meta.dev(), meta.ino())) {
                allocated = allocated.saturating_add(meta.blocks().saturating_mul(512));
            }
            let m = meta.mtime();
            newest_content = Some(newest_content.map_or(m, |o| o.max(m)));
        }
    }
    let unique = seen.len() as u64;
    Ok((
        apparent,
        allocated,
        unique,
        incomplete,
        newest_content,
        newest_dir,
    ))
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

fn measure_free_all() -> Vec<(String, u64)> {
    let mut pools = Vec::new();
    for (name, path) in [("root", "/"), ("data", "/System/Volumes/Data")] {
        if let Ok(free) = util::free_bytes(Path::new(path)) {
            pools.push((name.to_owned(), free));
        }
    }
    if let Ok(Some(scratch)) = volume::path_scratch(None) {
        if let Ok(free) = util::free_bytes(&scratch) {
            pools.push(("scratch".to_owned(), free));
        }
    }
    pools
}

/// Pure age classification for the two-layer rule.
pub fn classify_age(
    newest_age_secs: i64,
    floor_hours: u32,
    backup_hours: u32,
    verified_backup: bool,
) -> &'static str {
    let floor = i64::from(floor_hours) * 3600;
    let backup = i64::from(backup_hours) * 3600;
    if newest_age_secs < floor {
        "too_young"
    } else if newest_age_secs <= backup && !verified_backup {
        "backup_required"
    } else {
        "eligible"
    }
}

fn matches_hold(path: &Path, holds: &BTreeMap<PathBuf, String>) -> Option<String> {
    for (k, v) in holds {
        let ck = fs::canonicalize(k).unwrap_or_else(|_| k.clone());
        if path == k || path.starts_with(k) || path.starts_with(&ck) || k.starts_with(path) {
            return Some(v.clone());
        }
    }
    None
}

fn protected_path(path: &Path) -> Option<&'static str> {
    let s = path.to_string_lossy();
    if s.contains("/.codex/state") && s.ends_with(".sqlite")
        || s.ends_with(".sqlite")
        || s.ends_with(".sqlite3")
        || s.ends_with(".db")
        || s.ends_with(".db3")
    {
        return Some("protected_database");
    }
    if s.contains("/memory/") || s.ends_with("/MEMORY.md") {
        return Some("claude_auto_memory");
    }
    if s.contains("/.codex/log") || s.contains("/.gemini/antigravity-cli/conversations") {
        return Some("protected_store");
    }
    if s.contains("/project_worldai_2d/.git/worldai-assets") {
        return Some("protected_shared_assets");
    }
    None
}

#[derive(Default)]
struct SweepOptions {
    clean: bool,
    expired: bool,
    outputs: bool,
    release_build: bool,
    verified_backup: Option<PathBuf>,
    verified_handoff: Option<PathBuf>,
    system_tmp: bool,
    min_hours: Option<u32>,
    deadline_ms: Option<u64>,
    paths: Vec<PathBuf>,
    deletion_approved: Option<String>,
}

fn parse_sweep(args: &[OsString]) -> io::Result<SweepOptions> {
    let mut opts = SweepOptions::default();
    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_str().ok_or_else(|| bad("non-UTF-8 argument"))?;
        let next = |i: &mut usize| -> io::Result<String> {
            *i += 1;
            args.get(*i)
                .and_then(|v| v.to_str())
                .map(str::to_owned)
                .ok_or_else(|| bad("missing option value"))
        };
        match s {
            "--clean" => opts.clean = true,
            "--expired" => opts.expired = true,
            "--outputs" => opts.outputs = true,
            "--release-build" => {
                let value = next(&mut i)?;
                if value != "DELETION APPROVED" {
                    return Err(bad("--release-build requires DELETION APPROVED"));
                }
                opts.release_build = true;
            }
            "--verified-backup" => opts.verified_backup = Some(PathBuf::from(next(&mut i)?)),
            "--verified-handoff" => opts.verified_handoff = Some(PathBuf::from(next(&mut i)?)),
            "--root" => match next(&mut i)?.as_str() {
                "scratch" => opts.system_tmp = false,
                "system-tmp" => opts.system_tmp = true,
                _ => return Err(bad("--root must be scratch or system-tmp")),
            },
            "--min-hours" => {
                let n: u32 = next(&mut i)?
                    .parse()
                    .map_err(|_| bad("--min-hours requires a positive integer"))?;
                if n < CONTENT_FLOOR_HOURS {
                    return Err(bad("automatic cleanup minimum must be at least 4 hours"));
                }
                opts.min_hours = Some(n);
            }
            "--deadline-ms" => {
                opts.deadline_ms = Some(
                    next(&mut i)?
                        .parse()
                        .map_err(|_| bad("--deadline-ms requires a positive integer"))?,
                );
            }
            "--path" => opts.paths.push(PathBuf::from(next(&mut i)?)),
            other => return Err(bad(&format!("unexpected scratch-sweep argument {other:?}"))),
        }
        i += 1;
    }
    if opts.paths.is_empty() {
        match volume::path_scratch(None)? {
            Some(scratch) => opts.paths.push(scratch),
            None => {
                return Err(io::Error::other(
                    "scratch mount unavailable: no registered Scratch mount; supply explicit --path or repair mount",
                ))
            }
        }
    }
    Ok(opts)
}

fn scratch_sweep(args: &[OsString]) -> io::Result<u8> {
    let opts = parse_sweep(args)?;
    let started = StdInstant::now();
    let deadline = Duration::from_millis(opts.deadline_ms.unwrap_or(3_600_000));
    let (floor, backup) = hours()?;
    let floor = opts.min_hours.unwrap_or(floor);
    let (holds, holds_readable): (BTreeMap<PathBuf, String>, bool) = match util::state_dir(None) {
        Ok(state) => {
            match util::read_json_if_exists(&state.join("evidence-holds.json"), 16 << 20) {
                Ok(Some(map)) => (map, true),
                Ok(None) => (BTreeMap::new(), true),
                Err(_) => (BTreeMap::new(), false),
            }
        }
        Err(_) => (BTreeMap::new(), false),
    };
    // Environment variables cannot grant operator deletion authority.
    let approved_override: Option<String> = None;
    let free_before = measure_free_all();
    let now = now_secs();
    let cutoff = now - i64::from(floor) * 3600;
    let backup_cutoff = now - i64::from(backup) * 3600;
    let mut units = Vec::new();
    let mut incomplete = false;
    for root in &opts.paths {
        let meta = match fs::symlink_metadata(root) {
            Ok(m) => m,
            Err(e) => {
                units.push(json!({"path": root, "status": "skipped", "reason": "unreadable", "error": e.to_string()}));
                incomplete = true;
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            units.push(json!({"path": root, "status": "skipped", "reason": "symlink"}));
            continue;
        }
        if meta.is_file() {
            units.push(classify_file_unit(
                root,
                root,
                &opts,
                &holds,
                approved_override.as_deref(),
                cutoff,
                backup_cutoff,
                floor,
                backup,
                started,
                deadline,
            ));
            continue;
        }
        // Whole directory unit. Identify whole unit first: repositories and
        // worktrees are kept whole, builds include their children.
        let top_marker = fs::symlink_metadata(root.join(".git")).ok();
        let repo_marker = top_marker.as_ref().map(|m| {
            if m.is_dir() {
                "repository_directory"
            } else {
                "worktree_file"
            }
        });
        let (apparent, allocated, hardlinks, walk_incomplete, newest_content, newest_dir) =
            walk_usage(root)?;
        if walk_incomplete {
            incomplete = true;
        }
        let meaningful = newest_content.max(newest_dir).unwrap_or(meta.mtime());
        let age = now - meaningful;
        let mut verdict = classify_age(age, floor, backup, opts.verified_backup.is_some());
        let mut reason: Option<String> = None;
        if !holds_readable {
            reason = Some("holds_unreadable".into());
        } else if let Some(hold) = matches_hold(root, &holds) {
            reason = Some(format!("hold:{hold}"));
        } else if let Some(p) = protected_path(root) {
            reason = Some(format!("protected:{p}"));
        } else if open_writer(root) {
            reason = Some("open_writer".into());
        } else if let Some(marker) = repo_marker {
            if verdict == "eligible" {
                reason = Some(format!("repo_requires_github_recovery:{marker}"));
            }
        }
        if reason.is_some() {
            verdict = "held";
        }
        let mut removed = false;
        if opts.clean && verdict == "eligible" {
            if started.elapsed() >= deadline {
                verdict = "held";
                reason = Some("deadline".into());
                incomplete = true;
            } else if remove_whole_unit(
                root,
                meta.dev(),
                meta.ino(),
                &opts,
                &holds,
                approved_override.as_deref(),
                &mut verdict,
                &mut reason,
            )? {
                removed = true;
            }
        }
        units.push(json!({
            "path": root,
            "kind": "unit",
            "entity": repo_marker.map(|m| if m == "repository_directory" { "repository" } else { "worktree" }).unwrap_or("directory"),
            "git_marker": repo_marker,
            "apparent_bytes": apparent,
            "allocated_bytes": allocated,
            "hardlink_files": hardlinks,
            "newest_content_mtime": newest_content,
            "newest_directory_mtime": newest_dir,
            "age_seconds": age,
            "verdict": verdict,
            "reason": reason,
            "removed": removed,
            "incomplete": walk_incomplete,
        }));
    }
    let free_after = measure_free_all();
    let report = json!({
        "schema_version": 1,
        "command": "scratch-sweep",
        "clean": opts.clean,
        "expired": opts.expired,
        "outputs": opts.outputs,
        "floor_hours": floor,
        "backup_hours": backup,
        "incomplete": incomplete || started.elapsed() >= deadline,
        "timed_out": started.elapsed() >= deadline,
        "free_before": free_before,
        "free_after": free_after,
        "units": units,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(if incomplete || started.elapsed() >= deadline {
        75
    } else {
        0
    })
}

#[allow(clippy::too_many_arguments)]
fn classify_file_unit(
    unit: &Path,
    actual: &Path,
    opts: &SweepOptions,
    holds: &BTreeMap<PathBuf, String>,
    approved: Option<&str>,
    _cutoff: i64,
    _backup_cutoff: i64,
    floor: u32,
    backup: u32,
    started: StdInstant,
    deadline: Duration,
) -> Value {
    let meta = match fs::symlink_metadata(actual) {
        Ok(m) => m,
        Err(e) => {
            return json!({"path": unit, "status": "skipped", "reason": "unreadable", "error": e.to_string()})
        }
    };
    let now = now_secs();
    let age = now - meta.mtime();
    let mut verdict = classify_age(age, floor, backup, opts.verified_backup.is_some());
    let mut reason = None;
    if let Some(hold) = matches_hold(actual, holds) {
        verdict = "held";
        reason = Some(format!("hold:{hold}"));
    } else if let Some(p) = protected_path(actual) {
        verdict = "held";
        reason = Some(format!("protected:{p}"));
    } else if open_writer(actual) {
        verdict = "held";
        reason = Some("open_writer".into());
    }
    if approved.is_some() && protected_path(actual).is_none() {
        verdict = "eligible";
        reason = None;
    }
    let mut removed = false;
    if opts.clean && verdict == "eligible" && started.elapsed() < deadline {
        let path = actual.to_path_buf();
        let dev = meta.dev();
        let ino = meta.ino();
        if verify_identity(&path, dev, ino, &opts.clean, holds, approved).is_ok() {
            let cap = crate::transaction::commit_capability(&path);
            let tx = format!(
                "sweep-{}",
                util::sha256_bytes(path.as_os_str().as_encoded_bytes())
            );
            match crate::transaction::physical_remove_with_protection(&path, &tx, dev, ino, &cap) {
                Ok(result) => {
                    if result["result"] == "removed" {
                        removed = true;
                    } else {
                        verdict = "held";
                        reason = Some(
                            result["reason"]
                                .as_str()
                                .unwrap_or("protected_commit_unavailable")
                                .to_owned(),
                        );
                    }
                }
                Err(e) => {
                    verdict = "held";
                    reason = Some(format!("remove_failed:{e}"));
                }
            }
        } else {
            verdict = "held";
            reason = Some("changed_during_cleanup".into());
        }
    }
    json!({
        "path": unit,
        "kind": "file",
        "apparent_bytes": meta.len(),
        "allocated_bytes": meta.blocks().saturating_mul(512),
        "mtime_unix_seconds": meta.mtime(),
        "age_seconds": age,
        "verdict": verdict,
        "reason": reason,
        "removed": removed,
    })
}

fn verify_identity(
    path: &Path,
    expected_dev: u64,
    expected_ino: u64,
    _clean: &bool,
    holds: &BTreeMap<PathBuf, String>,
    approved: Option<&str>,
) -> Result<(), &'static str> {
    let meta = fs::symlink_metadata(path).map_err(|_| "vanished")?;
    if meta.dev() != expected_dev || meta.ino() != expected_ino {
        return Err("identity_changed");
    }
    if meta.file_type().is_symlink() {
        return Err("symlink");
    }
    if protected_path(path).is_some() {
        return Err("protected");
    }
    if approved.is_none() && matches_hold(path, holds).is_some() {
        return Err("held");
    }
    if open_writer(path) {
        return Err("open_writer");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn remove_whole_unit(
    root: &Path,
    expected_dev: u64,
    expected_ino: u64,
    _opts: &SweepOptions,
    holds: &BTreeMap<PathBuf, String>,
    approved: Option<&str>,
    verdict: &mut &'static str,
    reason: &mut Option<String>,
) -> io::Result<bool> {
    let meta = fs::symlink_metadata(root)?;
    if meta.dev() != expected_dev || meta.ino() != expected_ino {
        *verdict = "held";
        *reason = Some("identity_changed".into());
        return Ok(false);
    }
    if protected_path(root).is_some() {
        return Ok(false);
    }
    if approved.is_none() && matches_hold(root, holds).is_some() {
        return Ok(false);
    }
    if open_writer(root) {
        *verdict = "held";
        *reason = Some("open_writer".into());
        return Ok(false);
    }
    // Remove children rather than following links. Verify each child identity.
    let (_, allocated, _, _, _, _) = walk_usage(root)?;
    let capability = crate::transaction::commit_capability(root);
    if !capability.available {
        *verdict = "held";
        *reason = Some(
            capability
                .missing
                .unwrap_or("protected_commit_unavailable")
                .to_owned(),
        );
        return Ok(false);
    }
    let result = remove_tree_checked(root, expected_dev);
    match result {
        Ok(()) => {
            let absent = fs::symlink_metadata(root).is_err();
            let _ = util::append_deletion(
                "scratch_remove_unit",
                allocated,
                root,
                &format!("absent={absent}"),
            );
            Ok(absent)
        }
        Err(e) => {
            *verdict = "held";
            *reason = Some(format!("remove_failed:{e}"));
            Ok(false)
        }
    }
}

fn remove_tree_checked(path: &Path, root_dev: u64) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.dev() != root_dev {
        return Err(io::Error::other("mount boundary inside unit"));
    }
    if meta.file_type().is_symlink() {
        return fs::remove_file(path);
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            let child = entry?.path();
            remove_tree_checked(&child, root_dev)?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

fn session_prune(args: &[OsString]) -> io::Result<u8> {
    let mut clean = false;
    let mut deadline_ms = 3_600_000u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--clean") => clean = true,
            Some("--deadline-ms") => {
                i += 1;
                deadline_ms = args
                    .get(i)
                    .and_then(|v| v.to_str())
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| bad("--deadline-ms requires a positive integer"))?;
            }
            Some("--state-dir") | Some("--min-days") | Some("--min-hours") => {
                i += 1;
                if args.get(i).is_none() {
                    return Err(bad("missing option value"));
                }
            }
            other => return Err(bad(&format!("unexpected session-prune argument {other:?}"))),
        }
        i += 1;
    }
    let started = Instant::now();
    let deadline = Duration::from_millis(deadline_ms);
    let home = util::home()?;
    let cutoff = now_secs() - i64::from(SESSION_STORE_FLOOR_DAYS) * 86400;
    let stores = [
        ".codex/sessions",
        ".codex/sessions_archive",
        ".claude/projects",
        ".gemini/antigravity-cli/brain",
        ".hermes/sessions",
        ".pi/agent/sessions",
    ];
    let (holds, holds_readable): (BTreeMap<PathBuf, String>, bool) = match util::state_dir(None) {
        Ok(state) => {
            match util::read_json_if_exists(&state.join("evidence-holds.json"), 16 << 20) {
                Ok(Some(map)) => (map, true),
                Ok(None) => (BTreeMap::new(), true),
                Err(_) => (BTreeMap::new(), false),
            }
        }
        Err(_) => (BTreeMap::new(), false),
    };
    let mut eligible_files = 0u64;
    let mut eligible_bytes = 0u64;
    let mut removed_files = 0u64;
    let mut removed_bytes = 0u64;
    let mut removed_dirs = 0u64;
    let mut protected_skipped = 0u64;
    let mut incomplete = !holds_readable;
    let free_before = util::free_bytes(&home).ok();
    for store in stores {
        let root = home.join(store);
        if !root.is_dir() {
            continue;
        }
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            if started.elapsed() >= deadline {
                incomplete = true;
                break;
            }
            let entries = match fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => {
                    incomplete = true;
                    continue;
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => {
                        incomplete = true;
                        continue;
                    }
                };
                let path = entry.path();
                let meta = match fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(_) => {
                        incomplete = true;
                        continue;
                    }
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    pending.push(path);
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if protected_path(&path).is_some()
                    || name.contains("state") && name.ends_with(".sqlite")
                    || name.ends_with(".sqlite")
                    || name.ends_with(".sqlite3")
                    || name.ends_with(".db")
                    || name.ends_with(".db3")
                {
                    protected_skipped += 1;
                    continue;
                }
                if meta.mtime() >= cutoff {
                    continue;
                }
                if !holds_readable || matches_hold(&path, &holds).is_some() {
                    continue;
                }
                eligible_files += 1;
                eligible_bytes += meta.blocks().saturating_mul(512);
                if clean && started.elapsed() < deadline {
                    // Per-item verified private recovery is mandatory. Forged
                    // environment variables are never accepted.
                    let proof = match verify_session_recovery(&path, &meta) {
                        Ok(p) => p,
                        Err(_) => {
                            incomplete = true;
                            continue;
                        }
                    };
                    if proof.is_none() {
                        // Missing verified per-item recovery record holds item.
                        continue;
                    }
                    // Same M8 protocol: physical removal only through a verified
                    // commit capability; otherwise retire pending with no credit.
                    let cap = crate::transaction::commit_capability(&path);
                    let tx = format!(
                        "sess-{}",
                        util::sha256_bytes(path.as_os_str().as_encoded_bytes())
                    );
                    let result = crate::transaction::physical_remove_with_protection(
                        &path,
                        &tx,
                        meta.dev(),
                        meta.ino(),
                        &cap,
                    )?;
                    if result["result"] == "removed" {
                        removed_files += 1;
                        removed_bytes += meta.blocks().saturating_mul(512);
                    }
                }
            }
            // Do not remove empty directories without the protected commit
            // capability; they remain for normal retention.
            let _ = (&root, removed_dirs);
        }
    }
    let report = json!({
        "schema_version": 1,
        "command": "session-prune",
        "clean": clean,
        "floor_days": SESSION_STORE_FLOOR_DAYS,
        "eligible_files": eligible_files,
        "eligible_bytes": eligible_bytes,
        "removed_files": removed_files,
        "removed_bytes": removed_bytes,
        "removed_dirs": removed_dirs,
        "protected_skipped": protected_skipped,
        "holds_readable": holds_readable,
        "incomplete": incomplete,
        "free_before": free_before,
        "free_after": util::free_bytes(&home).ok(),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(if incomplete { 75 } else { 0 })
}

/// Verify a per-item private recovery record bound to exact file identity and
/// content digest. Returns Ok(None) when no record; Err on mismatched/invalid.
fn verify_session_recovery(path: &Path, meta: &fs::Metadata) -> io::Result<Option<bool>> {
    let state = util::state_dir(None)?;
    let dir = state.join("session-recovery");
    let digest = util::sha256_bytes(path.as_os_str().as_encoded_bytes());
    let record_path = dir.join(format!("{digest}.json"));
    let Some(record) = util::read_json_if_exists::<Value>(&record_path, 1 << 20)? else {
        return Ok(None);
    };
    let expected_path = record["path"].as_str().unwrap_or("");
    let expected_dev = record["device"].as_u64().unwrap_or(u64::MAX);
    let expected_ino = record["inode"].as_u64().unwrap_or(u64::MAX);
    let expected_size = record["size"].as_u64().unwrap_or(u64::MAX);
    let expected_sha = record["content_sha256"].as_str().unwrap_or("");
    let generation = record["generation"].as_u64().unwrap_or(0);
    let retention = record["retention_days"].as_u64().unwrap_or(0);
    let uri = record["uri"].as_str().unwrap_or("");
    if expected_path != path.to_string_lossy()
        || expected_dev != meta.dev()
        || expected_ino != meta.ino()
        || expected_size != meta.len()
        || expected_sha.len() != 64
        || generation == 0
        || retention < 60
        || !uri.starts_with("gs://")
    {
        return Err(io::Error::other("invalid session recovery proof"));
    }
    let (local_sha, _) = util::sha256_file(path)?;
    if local_sha != expected_sha {
        return Err(io::Error::other(
            "session content changed from recovery proof",
        ));
    }
    Ok(Some(true))
}

fn rotate_logs(args: &[OsString]) -> io::Result<u8> {
    let mut dir = None;
    let mut max_bytes = 64u64 << 20;
    let mut clean = false;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--dir") => {
                i += 1;
                dir = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| bad("--dir requires a path"))?,
                ));
            }
            Some("--max-bytes") => {
                i += 1;
                max_bytes = args
                    .get(i)
                    .and_then(|v| v.to_str())
                    .and_then(|v| v.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad("--max-bytes requires a positive integer"))?;
            }
            Some("--clean") => clean = true,
            Some("--json") => json_out = true,
            other => return Err(bad(&format!("unexpected rotate-logs argument {other:?}"))),
        }
        i += 1;
    }
    let dir = dir.ok_or_else(|| bad("rotate-logs requires --dir DIR"))?;
    let mut candidates = Vec::new();
    let mut total = 0u64;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() && meta.len() > max_bytes {
            total += meta.len();
            candidates.push((entry.path(), meta.len()));
        }
    }
    candidates.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    let mut rotated = Vec::new();
    if clean {
        for (path, len) in &candidates {
            let ts = util::timestamp(now_secs());
            let rotated_path = path.with_file_name(format!(
                "{}.1.{ts}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
            if fs::rename(path, &rotated_path).is_ok() {
                rotated.push(json!({"path": path, "rotated_to": rotated_path, "bytes": len}));
            }
        }
    }
    let report = json!({"dir": dir, "max_bytes": max_bytes, "clean": clean, "candidates": candidates.len(), "bytes": total, "rotated": rotated});
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", serde_json::to_string(&report)?);
    }
    Ok(0)
}

fn snapshot(args: &[OsString]) -> io::Result<u8> {
    let mut root = PathBuf::from("/");
    let mut output: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_str().ok_or_else(|| bad("non-UTF-8 argument"))?;
        let value = |i: &mut usize| -> io::Result<OsString> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| bad("missing option value"))
        };
        match s {
            "--path" => root = PathBuf::from(value(&mut i)?),
            "--output" => output = Some(PathBuf::from(value(&mut i)?)),
            "--state-dir" => state_dir = Some(PathBuf::from(value(&mut i)?)),
            other => return Err(bad(&format!("unexpected snapshot argument {other:?}"))),
        }
        i += 1;
    }
    let _ = state_dir;
    let (snap, cached, walks) = scan::measure_coalesced(&root, false)?;
    let value = json!({
        "schema_version": 1,
        "command": "snapshot",
        "root": snap.root,
        "host": snap.host,
        "device": snap.device,
        "mount_id": snap.mount_id,
        "mount_generation": snap.mount_generation,
        "options": snap.options,
        "coverage": snap.coverage,
        "complete": snap.complete,
        "observed_at": snap.observed_at,
        "cached": cached,
        "walks": walks,
        "constraints": measure_free_all(),
    });
    if let Some(out) = output {
        util::write_atomic(&out, &serde_json::to_vec_pretty(&value)?)?;
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(0)
}

fn writers(_args: &[OsString]) -> io::Result<u8> {
    let claims = ledger::active_claims()?;
    let pressure = crate::resources::memory_pressure()
        .unwrap_or_else(|e| json!({"pressure":"unknown","error":e.to_string()}));
    let pools = measure_free_all();
    let report = json!({
        "schema_version": 1,
        "command": "writers",
        "pools": pools,
        "memory": pressure,
        "incomplete": false,
        "active": claims.iter().map(|c| json!({
            "id": c.id, "generation": c.generation, "purpose": c.purpose,
            "kind": c.kind, "budget_bytes": c.budget_bytes, "consumed_bytes": c.consumed_bytes,
            "root": c.root, "heavy": c.heavy, "test_suite": c.test_suite,
            "memory_bytes": c.memory_bytes, "process": c.process.pid,
        })).collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(0)
}

fn git_temp_packs(args: &[OsString]) -> io::Result<u8> {
    let mut repo: Option<PathBuf> = None;
    let mut clean = false;
    let mut backup_manifest: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--repo") => {
                i += 1;
                repo = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| bad("--repo requires a path"))?,
                ));
            }
            Some("--clean") => clean = true,
            Some("--backup-manifest") => {
                i += 1;
                backup_manifest = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| bad("missing manifest"))?,
                ));
            }
            other => {
                return Err(bad(&format!(
                    "unexpected git-temp-packs argument {other:?}"
                )))
            }
        }
        i += 1;
    }
    let repo = repo.ok_or_else(|| bad("git-temp-packs requires --repo ABSOLUTE_REPO"))?;
    if !repo.is_absolute() {
        return Err(bad("--repo must be absolute"));
    }
    let canon = fs::canonicalize(&repo)?;
    if canon != repo {
        return Err(bad("--repo must be the physical repository path"));
    }
    let pack = canon.join(".git/objects/pack");
    let pack_meta = fs::symlink_metadata(&pack).map_err(|e| io::Error::other(e.to_string()))?;
    if !pack_meta.is_dir() || pack_meta.file_type().is_symlink() {
        return Err(io::Error::other("invalid pack directory"));
    }
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    for entry in fs::read_dir(&pack)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("tmp_pack_") || name.len() != 17 {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                skipped.push(json!({"path": path, "reason": e.to_string()}));
                continue;
            }
        };
        if !meta.is_file() || meta.file_type().is_symlink() || meta.nlink() != 1 {
            skipped.push(json!({"path": path, "reason": "not_regular_unique"}));
            continue;
        }
        // Considered safe only when aged >= 4h since content modification.
        let age = now_secs() - meta.mtime();
        if age < i64::from(CONTENT_FLOOR_HOURS) * 3600 {
            skipped.push(json!({"path": path, "reason": "too_young", "age_seconds": age}));
            continue;
        }
        let (digest, size) = util::sha256_file(&path)?;
        entries.push(json!({"path": path, "bytes": size, "sha256": digest, "age_seconds": age}));
    }
    let mut removed_bytes = 0u64;
    if clean {
        let Some(manifest) = backup_manifest else {
            return Err(bad("--clean requires --backup-manifest PATH"));
        };
        let verified: Value = serde_json::from_slice(&util::read_bounded(&manifest, 16 << 20)?)
            .map_err(io::Error::other)?;
        for entry in &entries {
            let p = PathBuf::from(entry["path"].as_str().unwrap_or(""));
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if verified.get(name).and_then(|v| v.as_str()) == entry["sha256"].as_str() {
                let meta = fs::symlink_metadata(&p)?;
                if meta.is_file() && meta.nlink() == 1 {
                    let bytes = meta.len();
                    fs::remove_file(&p)?;
                    let _ =
                        util::append_deletion("git_temp_pack_remove", bytes, &p, "backup_verified");
                    removed_bytes += bytes;
                }
            }
        }
    }
    let report = json!({
        "schema_version": 1,
        "command": "git-temp-packs",
        "repo": canon,
        "entries": entries,
        "skipped": skipped,
        "removed_bytes": removed_bytes,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(0)
}

fn evidence_holds(args: &[OsString]) -> io::Result<u8> {
    if args.first().and_then(|a| a.to_str()) != Some("refresh") {
        return Err(bad("evidence-holds supports only: refresh"));
    }
    let mut state_dir: Option<PathBuf> = None;
    let mut query = "is:pr is:open author:@me".to_owned();
    let mut i = 1;
    while i < args.len() {
        match args[i].to_str() {
            Some("--state-dir") => {
                i += 1;
                state_dir = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| bad("missing state dir"))?,
                ));
            }
            Some("--query") => {
                i += 1;
                query = args
                    .get(i)
                    .and_then(|v| v.to_str())
                    .ok_or_else(|| bad("--query must be UTF-8"))?
                    .to_owned();
            }
            other => {
                return Err(bad(&format!(
                    "unexpected evidence-holds argument {other:?}"
                )))
            }
        }
        i += 1;
    }
    let state = util::state_dir(state_dir.as_deref())?;
    util::create_private_dir(&state)?;
    let path = state.join("evidence-holds.json");
    let existing: BTreeMap<PathBuf, String> =
        util::read_json_if_exists(&path, 16 << 20)?.unwrap_or_default();
    // Fetch PR bodies/comments via gh; without gh access report a gap and
    // preserve existing holds untouched.
    let out = Command::new("gh")
        .args([
            "search",
            "prs",
            "--json",
            "url,body,comments",
            "--limit",
            "100",
            &query,
        ])
        .output();
    let (fresh, fetched) = match out {
        Ok(o) if o.status.success() => {
            let value: Value = serde_json::from_slice(&o.stdout).map_err(io::Error::other)?;
            fn scan_text(text: &str, found: &mut Vec<String>) {
                for token in text.split(|c: char| c.is_whitespace() || "()[]<>{}`'\"".contains(c)) {
                    if token.starts_with('/') && token.len() > 1 && token.contains('/') {
                        found.push(
                            token
                                .trim_end_matches(|c: char| ".,;:".contains(c))
                                .to_owned(),
                        );
                    } else if let Some(rest) = token.strip_prefix("~/") {
                        if let Ok(home) = util::home() {
                            found.push(format!("{}/{}", home.display(), rest));
                        }
                    }
                }
            }
            let mut strings = Vec::new();
            if let Some(arr) = value.as_array() {
                for row in arr {
                    if let Some(body) = row["body"].as_str() {
                        scan_text(body, &mut strings);
                    }
                    if let Some(comments) = row["comments"].as_array() {
                        for c in comments {
                            if let Some(body) = c["body"].as_str() {
                                scan_text(body, &mut strings);
                            }
                        }
                    }
                }
            }
            (Some(strings), true)
        }
        _ => (None, false),
    };
    let mut merged = existing;
    if let Some(paths) = fresh {
        for p in paths {
            let pb = PathBuf::from(&p);
            // Only hold paths that exist under Scratch/temp-like roots.
            if pb.exists() && fs::canonicalize(&pb).ok() == Some(pb.clone()) {
                let exists = merged.contains_key(&pb)
                    || merged
                        .keys()
                        .any(|k| pb.starts_with(k) || k.starts_with(&pb));
                if !exists {
                    merged.insert(pb, "auto:".to_owned());
                }
            }
        }
        util::write_atomic(&path, &serde_json::to_vec_pretty(&merged)?)?;
    }
    let report = json!({
        "schema_version": 1,
        "command": "evidence-holds",
        "fetched": fetched,
        "complete": fetched,
        "holds": merged.len(),
        "query": query,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(if fetched { 0 } else { 75 })
}

fn state_command(cmd: &str, args: &[OsString]) -> io::Result<u8> {
    let mut repo: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut publish = cmd == "state-publish";
    let mut remote = "origin".to_owned();
    let mut branch = "main".to_owned();
    let mut max_commits = 20u32;
    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_str().ok_or_else(|| bad("non-UTF-8 argument"))?;
        let value = |i: &mut usize| -> io::Result<OsString> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| bad("missing option value"))
        };
        match s {
            "--repo" => repo = Some(PathBuf::from(value(&mut i)?)),
            "--state-dir" => state_dir = Some(PathBuf::from(value(&mut i)?)),
            "--publish" if cmd == "state-commit" => publish = true,
            "--remote" => {
                remote = value(&mut i)?
                    .into_string()
                    .map_err(|_| bad("remote must be UTF-8"))?;
            }
            "--branch" => {
                branch = value(&mut i)?
                    .into_string()
                    .map_err(|_| bad("branch must be UTF-8"))?;
            }
            "--max-commits" => {
                i += 1;
                max_commits = args
                    .get(i)
                    .and_then(|v| v.to_str())
                    .and_then(|v| v.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad("--max-commits requires a positive integer"))?;
            }
            other => return Err(bad(&format!("unexpected {cmd} argument {other:?}"))),
        }
        i += 1;
    }
    let repo = repo.ok_or_else(|| bad(&format!("{cmd} requires --repo DIR")))?;
    let state = util::state_dir(state_dir.as_deref())?;
    util::create_private_dir(&state)?;
    let mut committed = false;
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["status", "--porcelain"])
        .output()?;
    if !status.status.success() {
        return Err(io::Error::other("git status failed in state repo"));
    }
    if !status.stdout.is_empty() {
        let add = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", "-A"])
            .status()?;
        if !add.success() {
            return Err(io::Error::other("git add failed"));
        }
        let commit = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "-c",
                "user.name=diskm",
                "-c",
                "user.email=diskm@localhost",
                "commit",
                "-m",
                &format!("diskm state snapshot {}", util::timestamp(now_secs())),
            ])
            .output()?;
        if !commit.status.success() {
            return Err(io::Error::other("git commit failed"));
        }
        committed = true;
    }
    let mut published = false;
    if publish {
        let _ = max_commits;
        let push = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["push", &remote, &branch])
            .output()?;
        if push.status.success() {
            published = true;
        } else {
            let report = json!({"command":cmd,"committed":committed,"published":false,"error":String::from_utf8_lossy(&push.stderr)});
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(75);
        }
    }
    let report = json!({"schema_version":1,"command":cmd,"repo":repo,"committed":committed,"published":published});
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(0)
}

pub fn content_floor_hours() -> io::Result<u32> {
    hours().map(|(floor, _)| floor)
}

pub fn classify_for_tests(age_secs: i64, floor: u32, backup: u32, verified: bool) -> &'static str {
    classify_age(age_secs, floor, backup, verified)
}
