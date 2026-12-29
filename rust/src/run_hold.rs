//! Durable evidence holds owned by a managed `diskm run`.

use crate::evidence_holds::Holds;
use crate::job_receipt;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const HOLDS_FILE: &str = "evidence-holds.json";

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
    let root = root.canonicalize()?;
    if !root.is_dir() || root.parent().is_none() {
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
    let reason = format!("diskm-run:{id}");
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
    crate::evidence_holds::write_atomic(&path, &holds)
}

pub(crate) fn hold(root: &Path, id: &str) -> io::Result<()> {
    update(root, id, true)
}

pub(crate) fn release(root: &Path, id: &str) -> io::Result<()> {
    update(root, id, false)
}

// Only the managed producer's own terminal journal can retire its hold.
// The normal cleaner still rechecks content, leases, holds and open users.
pub(crate) fn expired(
    state: &Path,
    root: &Path,
    path: &Path,
    reason: &str,
    cutoff: i64,
    deadline: std::time::Instant,
) -> Option<()> {
    let lease = terminal(state, root, path, None, reason, cutoff, deadline)?;
    let seen = crate::scratch_expired::observe(path, lease.device, deadline, cutoff);
    (seen.complete
        && crate::scratch_expired::content_time(&seen) < cutoff
        && !crate::scratch_file_transaction::open_paths_any_until(&[path], deadline).ok()?)
    .then_some(())
}

// An explicit owner clearance can accompany an already finished lease. Ordinary
// automatic expiry still only retires the producer's unfinished held journal.
pub(crate) fn terminal(
    state: &Path,
    root: &Path,
    path: &Path,
    actual: Option<&Path>,
    reason: &str,
    cutoff: i64,
    deadline: std::time::Instant,
) -> Option<crate::scratch_lease::BundleLease> {
    let handoff = actual.is_some();
    let staged = actual.filter(|p| *p != path);
    use crate::scratch_lease::{lookup_bundle_at, BundleKind, OwnerProcessState};
    use serde_json::Value;
    let id = reason.strip_prefix("diskm-run:run-")?;
    let (pid, nonce) = id.split_once('-')?;
    let pid = pid.parse::<u32>().ok()?;
    let nonce = nonce.parse::<u64>().ok()?;
    if id != format!("{pid}-{nonce}") || deadline <= std::time::Instant::now() {
        return None;
    }
    let log = state.join("managed-runs").join(format!("{id}.jsonl"));
    let meta = fs::symlink_metadata(&log).ok()?;
    let modified = crate::scan::time_epoch_nanos(meta.modified().ok()?)?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || if handoff {
            modified > cutoff
        } else {
            modified >= cutoff
        }
    {
        return None;
    }
    let bundle = lookup_bundle_at(path, root, staged).ok()?;
    let lease = bundle.lease;
    if lease.owner.pid != pid
        || if handoff {
            lease.created_epoch_nanos > cutoff
        } else {
            lease.created_epoch_nanos >= cutoff
        }
        || lease.kind != BundleKind::Evidence
        || bundle
            .finish
            .as_ref()
            .is_some_and(|f| !handoff || f.finished_epoch_nanos > cutoff)
        || bundle.owner_process_state != OwnerProcessState::Exited
    {
        return None;
    }
    let bytes = job_receipt::read_bounded(&log, 1 << 20).ok()?;
    let mut events = serde_json::Deserializer::from_slice(&bytes).into_iter::<Value>();
    let start = events.next()?.ok()?;
    let end = events.next()?.ok()?;
    let key = format!("run-{id}");
    let matches_run = |event: &Value| {
        event["root"] == path.to_str().unwrap_or_default()
            && event.get("run_key").unwrap_or(&event["id"]) == &key
    };
    if events.next().is_some()
        || start["id"] != end["id"]
        || !matches_run(&start)
        || !matches_run(&end)
        || start["event"] != "admitted"
        || start["kind"] != "evidence"
        || end["event"] != "held"
    {
        return None;
    }
    match (end["reason"].as_str()?, end["child_status"].as_u64()?) {
        ("producer_failed", 1..=255) | ("handoff_required", 0) => (),
        _ => return None,
    }
    Some(lease)
}
