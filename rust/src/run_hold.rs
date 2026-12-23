//! Durable evidence holds owned by a managed `diskm run`.
//!
//! A run that fails, or finishes without publishing its evidence, exits with
//! its hold in place. `expire` is what ends those holds: it archives the run to
//! private storage, verifies the upload and only then releases the hold.

use crate::evidence_holds::Holds;
use crate::job_receipt::{self, Completion};
use crate::scratch_lease::{self, OwnerProcessState};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

const HOLDS_FILE: &str = "evidence-holds.json";
/// Value prefix of a hold taken by `diskm run --kind evidence`.
pub const RUN: &str = "diskm-run:";

fn update(root: &Path, id: &str, add: bool) -> io::Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid run id",
        ));
    }
    // A release may name a run that is already gone, so only a new hold needs
    // a live directory.
    let root = if add {
        root.canonicalize()?
    } else {
        root.to_path_buf()
    };
    if add && (!root.is_dir() || root.parent().is_none()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "run root must be a directory",
        ));
    }
    let state = job_receipt::state_dir(None)?;
    fs::create_dir_all(&state)?;
    let _lock = crate::evidence_holds::UpdateLock::acquire(&state)?;
    let path = state.join(HOLDS_FILE);
    let mut holds: Holds =
        job_receipt::read_json_if_exists(&path, 16 * 1024 * 1024)?.unwrap_or_default();
    let reason = format!("{RUN}{id}");
    if add {
        match holds.get(&root) {
            Some(existing) if existing != &reason => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "run path already has another hold",
                ));
            }
            _ => {
                holds.insert(root.clone(), reason);
            }
        }
    } else if holds.get(&root).is_some_and(|existing| existing == &reason) {
        holds.remove(&root);
    }
    let temporary: PathBuf = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(&holds).map_err(io::Error::other)?)?;
    file.sync_all()?;
    fs::rename(&temporary, &path)?;
    Ok(())
}

pub(crate) fn hold(root: &Path, id: &str) -> io::Result<()> {
    update(root, id, true)
}

pub(crate) fn release(root: &Path, id: &str) -> io::Result<()> {
    update(root, id, false)
}

/// Copies one run (second argument: its path under Scratch) to durable storage
/// and returns the verified receipt.
pub type Archiver<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<Value>;

pub struct Expiry<'a> {
    pub scratch: &'a Path,
    /// Held runs that an active open pull request still links to.
    pub active: &'a BTreeSet<PathBuf>,
    /// Content at or after this time (nanoseconds since the epoch) is fresh.
    pub cutoff: i64,
    pub deadline: Instant,
    pub archive: Archiver<'a>,
}

/// Archive and release every expired run hold. Manual holds are never read.
pub fn expire(expiry: &Expiry) -> io::Result<Value> {
    let holds: Holds = job_receipt::read_json_if_exists(
        &job_receipt::state_dir(None)?.join(HOLDS_FILE),
        16 * 1024 * 1024,
    )?
    .unwrap_or_default();
    let (mut released, mut kept) = (Vec::new(), Vec::new());
    for (path, value) in &holds {
        let Some(id) = value.strip_prefix(RUN) else {
            continue;
        };
        match expire_one(expiry, path) {
            Ok(receipt) => {
                release(path, id)?;
                released.push(json!({"path": path, "archive": receipt}));
            }
            Err(reason) => kept.push(json!({"path": path, "reason": reason})),
        }
    }
    Ok(json!({"released": released, "kept": kept}))
}

/// The archive receipt when the hold may end, otherwise why it stays.
fn expire_one(expiry: &Expiry, path: &Path) -> Result<Value, &'static str> {
    let relative = path
        .strip_prefix(expiry.scratch)
        .ok()
        .filter(|relative| relative.starts_with("runs"))
        .ok_or("outside_scratch")?;
    let device = match fs::symlink_metadata(path) {
        Ok(info) => std::os::unix::fs::MetadataExt::dev(&info),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Value::Null),
        Err(_) => return Err("unreadable"),
    };
    if expiry.active.contains(path) {
        return Err("active_pr");
    }
    let bundle = scratch_lease::lookup_bundle_under_root(path, expiry.scratch)
        .map_err(|_| "lease_unavailable")?;
    if matches!(
        bundle.owner_process_state,
        OwnerProcessState::Live | OwnerProcessState::Unavailable
    ) {
        return Err("live_or_unknown_owner");
    }
    let before = crate::scratch_expired::observe(path, device, expiry.deadline, expiry.cutoff);
    if Instant::now() >= expiry.deadline {
        return Err("deadline");
    }
    if !before.complete {
        return Err("incomplete");
    }
    if before.newest >= expiry.cutoff {
        return Err("fresh");
    }
    let receipt = (expiry.archive)(path, relative).map_err(|error| {
        eprintln!("diskm: archive {}: {error}", path.display());
        "archive_failed"
    })?;
    // The upload may outlast the deadline; the recheck gets its own budget.
    let after = crate::scratch_expired::observe(
        path,
        device,
        Instant::now() + crate::time_windows::PREVIEW_CHECK_WINDOW,
        expiry.cutoff,
    );
    if !after.complete || after.digest != before.digest {
        return Err("changed_during_archive");
    }
    Ok(receipt)
}

/// The scheduled pass that follows a successful hold refresh.
pub fn expire_scheduled(active: &BTreeSet<PathBuf>) -> io::Result<(Value, u8)> {
    let Some(scratch) = crate::verified_scratch_volume(None, false)? else {
        return Ok((Value::Null, 0));
    };
    let started = SystemTime::now();
    let home = std::env::var_os("HOME").map_or_else(PathBuf::new, PathBuf::from);
    let config = crate::volume_config::configuration(&home)?;
    let destination = config["evidence_archive_uri"].as_str();
    let hours = crate::time_windows::EVIDENCE_RUN_HOLD_HOURS;
    let result = expire(&Expiry {
        scratch: &scratch.canonicalize()?,
        active,
        cutoff: crate::preview::current_cutoff(hours)? * 1_000_000_000,
        deadline: Instant::now() + crate::time_windows::EVIDENCE_ARCHIVE_DEADLINE,
        archive: &|path, relative| {
            let uri = destination
                .ok_or_else(|| io::Error::other("evidence_archive_uri is not configured"))?;
            crate::run_handoff::archive(path, relative, uri)
        },
    })?;
    let unfinished = result["kept"].as_array().is_some_and(|kept| {
        kept.iter().any(|row| {
            !matches!(
                row["reason"].as_str(),
                Some("fresh" | "active_pr" | "live_or_unknown_owner")
            )
        })
    });
    let receipt = job_receipt::publish_terminal(
        &job_receipt::state_dir(None)?,
        "evidence-run-holds",
        started,
        if unfinished {
            Completion::Partial("expired_runs_still_held")
        } else {
            Completion::Success
        },
        json!({"idle_hours": hours, "destination": destination}),
        result.clone(),
        json!({}),
    )?;
    let code = if unfinished { 75 } else { 0 };
    Ok((json!({"result": result, "receipt": receipt}), code))
}
