//! Bounded apply orchestration for one digest-bound Scratch manifest.

use crate::job_receipt::read_json_if_exists;
use crate::scratch_file_transaction::{self, FileIdentity, Outcome};
use crate::scratch_lease::{self, BundleKind, FinishOutcome, OwnerProcessState};
use crate::scratch_recovery::{self, RecoveryHint};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

#[cfg(test)]
#[path = "../tests/unit/scratch_batch.rs"]
mod scratch_batch;

#[cfg(test)]
static IO_COUNTERS: [std::sync::atomic::AtomicUsize; 3] = [
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
];

// Match the existing quarantine actuator's 256 MiB manifest limit.
const MAX_MANIFEST_BYTES: u64 = 256 * 1024 * 1024;
const REMOVE_BATCH_SIZE: usize = 32;
const STATE_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Deserialize)]
struct Manifest {
    version: u8,
    root: Root,
    before_epoch_seconds: i64,
    entries: Vec<Entry>,
    #[serde(default)]
    private_sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
struct Root {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[derive(Clone, Debug, Deserialize)]
struct Entry {
    path: String,
    kind: String,
    dev: Option<u64>,
    ino: Option<u64>,
    size: Option<u64>,
    mtime_ns: Option<i64>,
    ctime_ns: Option<i64>,
}

impl Entry {
    fn file_identity(&self) -> io::Result<FileIdentity> {
        let unavailable = || io::Error::other("manifest lacks exact file identity");
        let modified = self.mtime_ns.ok_or_else(unavailable)?;
        let changed = self.ctime_ns.ok_or_else(unavailable)?;
        Ok(FileIdentity {
            device: self.dev.ok_or_else(unavailable)?,
            inode: self.ino.ok_or_else(unavailable)?,
            size: self.size.ok_or_else(unavailable)?,
            modified_seconds: modified.div_euclid(1_000_000_000),
            modified_nanoseconds: modified.rem_euclid(1_000_000_000),
            changed_seconds: changed.div_euclid(1_000_000_000),
            changed_nanoseconds: changed.rem_euclid(1_000_000_000),
            link_count: 1,
        })
    }
}

pub enum RecoveryAction {
    Acknowledge(String),
    Restore(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Receipt {
    pub path: String,
    pub result: String,
    pub used_before_bytes: u64,
    pub used_after_bytes: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StagedEntry {
    path: String,
    stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stage_identity: Option<(u64, u64)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ResumeState {
    version: u8,
    manifest_sha256: String,
    target_used_bytes: u64,
    root: Root,
    filesystem_id: String,
    pending_paths: VecDeque<String>,
    receipts: Vec<Receipt>,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    in_flight_quarantine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_stage_identity: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    native_batch: Vec<StagedEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_audit: Option<(PathBuf, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_audits: Vec<(PathBuf, String)>,
    used_before_bytes: Option<u64>,
    used_after_bytes: Option<u64>,
}

#[derive(Serialize)]
pub struct Report {
    pub status: String,
    pub complete: bool,
    pub target_reached: bool,
    pub target_used_bytes: u64,
    pub used_before_bytes: Option<u64>,
    pub used_after_bytes: Option<u64>,
    pub pending_paths: Vec<String>,
    pub receipts: Vec<Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_recovery_stage: Option<String>,
}

pub(crate) struct Selection<'a> {
    pub(crate) paths: &'a [String],
    pub(crate) all_entries: bool,
    pub(crate) reviewed_sha256: Option<&'a str>,
}

fn read_manifest(path: &Path, digest: &str) -> io::Result<Manifest> {
    // Hash and parse the same bytes, even if the path is replaced after open.
    let bytes = crate::job_receipt::read_bounded(path, MAX_MANIFEST_BYTES)?;
    if format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(io::Error::other("manifest digest mismatch"));
    }
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if manifest.version != 1 {
        return Err(io::Error::other("unsupported manifest version"));
    }
    Ok(manifest)
}

fn mounted_usage(root: &Root, filesystem_id: Option<&str>) -> io::Result<(String, u64)> {
    #[cfg(test)]
    IO_COUNTERS[2].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if scratch_lease::is_temp_root(&root.path) {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root.path)?;
        let meta = directory.metadata()?;
        let id = format!("system-tmp:{}:{}", root.dev, root.ino);
        if (meta.dev(), meta.ino()) != (root.dev, root.ino)
            || filesystem_id.is_some_and(|value| value != id)
        {
            return Err(io::Error::other("managed temp root identity changed"));
        }
        let mut volume = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::fstatvfs(directory.as_raw_fd(), volume.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let volume = unsafe { volume.assume_init() };
        let bytes =
            volume.f_blocks.saturating_sub(volume.f_bfree) as u128 * volume.f_frsize as u128;
        return Ok((id, u64::try_from(bytes).map_err(io::Error::other)?));
    }
    #[cfg(target_os = "linux")]
    {
        crate::volume_linux::mounted_usage(&root.path, root.dev, root.ino, filesystem_id)
    }
    #[cfg(target_os = "macos")]
    {
        crate::volume_macos::mounted_usage(&root.path, root.dev, root.ino, filesystem_id)
    }
}

pub(crate) fn measure_usage(path: &Path, device: u64) -> io::Result<u64> {
    let root = Root {
        path: path.to_path_buf(),
        dev: device,
        ino: fs::symlink_metadata(path)?.ino(),
    };
    mounted_usage(&root, None).map(|(_, used)| used)
}

fn stage_pid_dead(stage: &str) -> io::Result<bool> {
    let pid: libc::pid_t = stage
        .strip_prefix(".diskm-remove-")
        .and_then(|stage| stage.split_once('-'))
        .and_then(|(pid, _)| pid.parse().ok())
        .filter(|pid| *pid > 1)
        .ok_or_else(|| io::Error::other("native stage producer identity unavailable"))?;
    Ok(unsafe { libc::kill(pid, 0) } == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
}

fn audit_stage(row: &str) -> Option<&str> {
    row.trim_end_matches('\n').rsplit('\t').next()
}

fn stage_present(root: &Path, rel: &Path, stage: &str) -> io::Result<bool> {
    if !stage.starts_with(".diskm-remove-") || Path::new(stage).components().count() != 1 {
        return Err(io::Error::other("invalid native recovery stage name"));
    }
    let p = if scratch_file_transaction::root_stage(OsStr::new(stage)) {
        root.join(stage)
    } else if !rel.as_os_str().is_empty()
        && rel.components().all(|c| matches!(c, Component::Normal(_)))
    {
        root.join(rel).with_file_name(stage)
    } else {
        return Err(io::Error::other("invalid recovery relative path"));
    };
    match fs::symlink_metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn retired_if_stale(resume: &Path, s: &mut ResumeState) -> io::Result<Option<String>> {
    let Err(err) = mounted_usage(&s.root, Some(&s.filesystem_id)) else {
        return Ok(None);
    };
    let same_dev = if !scratch_lease::is_temp_root(&s.root.path)
        && err.to_string() == "Scratch root or filesystem identity changed"
    {
        #[cfg(target_os = "linux")]
        let d =
            crate::volume_linux::verified_mount_dev(&s.root.path, s.root.ino, &s.filesystem_id)?;
        #[cfg(target_os = "macos")]
        let d =
            crate::volume_macos::verified_mount_dev(&s.root.path, s.root.ino, &s.filesystem_id)?;
        d
    } else {
        None
    };
    retire_if_stale_with_dev(resume, s, err, same_dev)
}

fn retire_if_stale_with_dev(
    resume: &Path,
    s: &mut ResumeState,
    err: io::Error,
    same_dev: Option<u64>,
) -> io::Result<Option<String>> {
    let msg = err.to_string();
    let changed = matches!(
        msg.as_str(),
        "Scratch root or filesystem identity changed" | "managed temp root identity changed"
    );
    if !changed || s.in_flight_quarantine_id.is_some() {
        return Err(err);
    }
    let mut staged: Vec<_> = s
        .native_batch
        .iter()
        .map(|b| (b.path.as_str(), b.stage.as_str(), b.stage_identity))
        .collect();
    if let Some(st) = s.native_stage.as_deref() {
        let rel = s
            .status
            .strip_prefix("applying:")
            .ok_or_else(|| io::Error::other(msg.clone()))?;
        staged.push((rel, st, s.native_stage_identity));
    }
    let mut to_remove = Vec::new();
    for (rel, st, id) in staged {
        if stage_present(&s.root.path, Path::new(rel), st)? {
            let Some(p) = (match (same_dev, id) {
                (Some(dev), Some((rd, ino))) if rd == s.root.dev => {
                    scratch_file_transaction::pin_orphaned_root_stage(
                        &s.root.path,
                        (dev, s.root.ino),
                        Path::new(rel),
                        OsStr::new(st),
                        ino,
                    )?
                }
                _ => None,
            }) else {
                return Err(err);
            };
            to_remove.push((p, s.root.path.join(st), st.to_owned()));
        }
    }
    flush_state_audits(s, true)?;
    for (pinned, path, name) in to_remove {
        pinned.remove()?;
        if let (Ok(log), Ok(ts)) = (
            deletion_log_path(),
            crate::job_receipt::timestamp(std::time::SystemTime::now()),
        ) {
            let clean = path.to_string_lossy().replace(['\t', '\r', '\n'], " ");
            let row = format!("{ts}\tdiskm\torphaned_root_stage_retire\t0\t{clean}\t{name}\n");
            let _ = flush_audit(&mut Some((log, row)), false);
        }
    }
    s.native_batch.clear();
    s.native_stage = None;
    s.native_stage_identity = None;
    s.status = format!("retired:{msg}");
    write_state(resume, s, false)?;
    Ok(Some(msg))
}

pub(crate) fn recover_sweeps(state: &Path, root: &Path) -> io::Result<Vec<serde_json::Value>> {
    use serde_json::json;
    let attempts = match fs::read_dir(state.join("sweeps")) {
        Ok(attempts) => attempts,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut results = Vec::new();
    for attempt in attempts {
        let attempt = match attempt {
            Ok(attempt) => attempt,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        match attempt.file_type() {
            Ok(kind) if kind.is_dir() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let path = attempt.path();
        let resume = path.join("resume.json");
        let recover = || -> io::Result<Option<serde_json::Value>> {
            let Some(mut saved) = read_json_if_exists::<ResumeState>(&resume, MAX_MANIFEST_BYTES)?
            else {
                return Ok(None);
            };
            if saved.root.path != root {
                return Ok(None);
            }
            if !saved.native_batch.is_empty() {
                if !stage_pid_dead(&saved.native_batch[0].stage)? {
                    return Ok(None);
                }
                let manifest = read_manifest(&path.join("manifest.json"), &saved.manifest_sha256)?;
                if let Some(msg) = retired_if_stale(&resume, &mut saved)? {
                    return Ok(Some(json!({"attempt":path,"retired_stale_metadata":msg})));
                }
                let used = saved
                    .used_after_bytes
                    .or(saved.used_before_bytes)
                    .unwrap_or(0);
                let mut restored = Vec::new();
                for staged in std::mem::take(&mut saved.native_batch) {
                    let entry = manifest
                        .entries
                        .iter()
                        .find(|e| e.path == staged.path && e.kind == "regular_file")
                        .ok_or_else(|| {
                            io::Error::other("native batch recovery requires an exact file entry")
                        })?;
                    if scratch_file_transaction::restore_exact(
                        &saved.root.path,
                        saved.root.dev,
                        saved.root.ino,
                        Path::new(&staged.path),
                        entry.file_identity()?,
                        OsStr::new(&staged.stage),
                        staged.stage_identity,
                    )?
                    .is_some()
                    {
                        saved.pending_paths.retain(|p| p != &staged.path);
                        saved.receipts.push(Receipt {
                            path: staged.path.clone(),
                            result: "kept:restored".into(),
                            used_before_bytes: used,
                            used_after_bytes: Some(used),
                        });
                        restored.push(staged.path);
                    }
                }
                flush_state_audits(&mut saved, true)?;
                saved.status = settled_status(&saved, used, "in_progress");
                write_state(&resume, &saved, false)?;
                return Ok(Some(json!({"attempt":path,"restored_batch":restored})));
            }
            let audit_stage = saved
                .pending_audit
                .as_ref()
                .or_else(|| saved.pending_audits.first())
                .and_then(|(_, row)| audit_stage(row));
            let Some(stage) = saved.native_stage.as_deref().or(audit_stage) else {
                return Ok(None);
            };
            if !stage_pid_dead(stage)? {
                return Ok(None);
            }
            if audit_stage.is_some() {
                flush_state_audits(&mut saved, true)?;
                write_state(&resume, &saved, false)?;
                return Ok(Some(json!({"attempt":path,"audit_replayed":true})));
            }
            let Some(relative) = saved.status.strip_prefix("applying:").map(str::to_owned) else {
                return Ok(None);
            };
            if let Some(msg) = retired_if_stale(&resume, &mut saved)? {
                return Ok(Some(json!({"attempt":path,"retired_stale_metadata":msg})));
            }
            apply(
                &path.join("manifest.json"),
                &saved.manifest_sha256,
                &resume,
                saved.target_used_bytes,
                &[],
                false,
                Some(&RecoveryAction::Restore(relative.clone())),
            )?;
            Ok(Some(json!({"attempt":path,"restored":relative})))
        };
        match recover() {
            Ok(Some(result)) => results.push(result),
            Ok(None) => {}
            Err(error) => results.push(json!({"attempt":path,"error":error.to_string()})),
        }
    }
    Ok(results)
}

fn write_state(path: &Path, state: &ResumeState, create: bool) -> io::Result<()> {
    #[cfg(test)]
    IO_COUNTERS[0].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if fs::canonicalize(parent)? != parent {
        return Err(io::Error::other("resume-state parent must be canonical"));
    }
    if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(io::Error::other("resume state must be a regular file"));
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let temp = parent.join(format!(
        ".scratch-target-{}-{nonce}.tmp",
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    let result = (|| {
        serde_json::to_writer(&mut file, state).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        if create {
            fs::hard_link(&temp, path)?;
            fs::remove_file(&temp)?;
        } else {
            fs::rename(&temp, path)?;
        }
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn apply(
    manifest_path: &Path,
    digest: &str,
    resume_path: &Path,
    target_used_bytes: u64,
    selected_paths: &[String],
    all_entries: bool,
    recovery: Option<&RecoveryAction>,
) -> io::Result<Report> {
    apply_with_deadline(
        manifest_path,
        digest,
        resume_path,
        target_used_bytes,
        Selection {
            reviewed_sha256: None,
            paths: selected_paths,
            all_entries,
        },
        recovery,
        None,
    )
}

pub(crate) fn apply_with_deadline(
    manifest_path: &Path,
    digest: &str,
    resume_path: &Path,
    target_used_bytes: u64,
    selection: Selection<'_>,
    recovery: Option<&RecoveryAction>,
    deadline: Option<std::time::Instant>,
) -> io::Result<Report> {
    if target_used_bytes == 0 {
        return Err(io::Error::other("target used bytes must be positive"));
    }
    let resume_parent = resume_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let resume_name = resume_path
        .file_name()
        .ok_or_else(|| io::Error::other("resume state needs a filename"))?;
    let canonical_resume = fs::canonicalize(resume_parent)?.join(resume_name);
    let resume_path = canonical_resume.as_path();
    let manifest = read_manifest(manifest_path, digest)?;
    if resume_path.starts_with(&manifest.root.path) {
        return Err(io::Error::other("resume state must be outside Scratch"));
    }
    if fs::canonicalize(manifest_path)?.as_path() == resume_path {
        return Err(io::Error::other("resume state cannot replace the manifest"));
    }
    let existing_state = read_json_if_exists::<ResumeState>(resume_path, MAX_MANIFEST_BYTES)?;
    if let Some(state) = &existing_state {
        if state.version != 1
            || state.manifest_sha256 != digest
            || state.target_used_bytes != target_used_bytes
            || state.root != manifest.root
        {
            return Err(io::Error::other("resume state identity mismatch"));
        }
    }
    let new_checkpoint = existing_state.is_none();
    if existing_state.is_some() && (selection.all_entries || !selection.paths.is_empty()) {
        return Err(io::Error::other(
            "resume uses the persisted exact selection",
        ));
    }
    if let Some(action) = recovery {
        let path = match action {
            RecoveryAction::Acknowledge(path) | RecoveryAction::Restore(path) => path.as_str(),
        };
        if selection.all_entries || !selection.paths.is_empty() {
            return Err(io::Error::other(
                "restored acknowledgment cannot select candidates",
            ));
        }
        let state = existing_state
            .ok_or_else(|| io::Error::other("restored acknowledgment needs a saved checkpoint"))?;
        if state.status.strip_prefix("applying:") != Some(path)
            || state.pending_paths.front().map(String::as_str) != Some(path)
        {
            return Err(io::Error::other(
                "restored path must match the in-flight entry",
            ));
        }
        let captured = if matches!(action, RecoveryAction::Restore(_)) {
            let stage = state
                .native_stage
                .as_deref()
                .ok_or_else(|| io::Error::other("checkpoint has no native recovery stage"))?;
            let entry = manifest
                .entries
                .iter()
                .find(|entry| entry.path == path && entry.kind == "regular_file")
                .ok_or_else(|| io::Error::other("native recovery requires an exact file entry"))?;
            mounted_usage(&state.root, Some(&state.filesystem_id))?;
            scratch_file_transaction::restore_exact(
                &state.root.path,
                state.root.dev,
                state.root.ino,
                Path::new(path),
                entry.file_identity()?,
                OsStr::new(stage),
                state.native_stage_identity,
            )?
        } else {
            None
        };
        return acknowledge_restored(state, &manifest.entries, path, resume_path, captured);
    }
    let existing_state = match existing_state {
        Some(state) if state.status.starts_with("applying:") || !state.native_batch.is_empty() => {
            return Ok(report_recovery_required(state, &manifest.entries));
        }
        other => other,
    };
    // Private authorization is single-use. Only the scheduled caller holding
    // a live upload proof may start it. Recovery may restore but never retry.
    if manifest.private_sha256.as_deref() != selection.reviewed_sha256
        || (manifest.private_sha256.is_some()
            && (existing_state.is_some() || manifest.entries.len() != 1))
    {
        return Err(io::Error::other(
            "private handoff requires fresh qualification and upload",
        ));
    }
    let initial_paths = if existing_state.is_none() {
        Some(selected_manifest_paths(
            &manifest,
            selection.paths,
            selection.all_entries,
        )?)
    } else {
        None
    };
    let measured = mounted_usage(
        &manifest.root,
        existing_state
            .as_ref()
            .map(|state| state.filesystem_id.as_str())
            .filter(|id| !id.is_empty()),
    );
    let mut state = existing_state.unwrap_or_else(|| ResumeState {
        version: 1,
        manifest_sha256: digest.to_owned(),
        target_used_bytes,
        root: manifest.root,
        filesystem_id: String::new(),
        pending_paths: initial_paths.unwrap_or_default().into(),
        receipts: Vec::new(),
        status: "in_progress".into(),
        in_flight_quarantine_id: None,
        native_stage: None,
        native_stage_identity: None,
        native_batch: Vec::new(),
        pending_audit: None,
        pending_audits: Vec::new(),
        used_before_bytes: None,
        used_after_bytes: None,
    });
    flush_state_audits(&mut state, true)?;
    let (filesystem_id, start_used) = match measured {
        Ok(usage) => usage,
        Err(error) => {
            state.status = format!("deferred:{error}");
            state.used_after_bytes = None;
            write_state(resume_path, &state, new_checkpoint)?;
            return Ok(report(state));
        }
    };
    if !state.filesystem_id.is_empty() && state.filesystem_id != filesystem_id {
        return Err(io::Error::other("resume Scratch identity changed"));
    }
    state.filesystem_id = filesystem_id;
    state.used_before_bytes.get_or_insert(start_used);
    if new_checkpoint {
        state.used_after_bytes = Some(start_used);
    }

    if state
        .receipts
        .iter()
        .any(|receipt| receipt.used_after_bytes.is_none())
    {
        for receipt in &mut state.receipts {
            receipt.used_after_bytes.get_or_insert(start_used);
        }
        state.used_after_bytes = Some(start_used);
        state.status = settled_status(&state, start_used, "in_progress");
        write_state(resume_path, &state, false)?;
    }
    let mut create = new_checkpoint;
    let mut used = start_used;
    let entries: std::collections::HashMap<_, _> = manifest
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let (mut deadline_expired, max_checks, mut checked, mut since_flush) =
        (false, state.pending_paths.len(), 0usize, 0usize);
    let mut last_flush = std::time::Instant::now();
    let flush_state = |s: &mut ResumeState, status: String, used: u64, create: &mut bool| {
        s.used_after_bytes = Some(used);
        s.status = status;
        let res = write_state(resume_path, s, *create);
        if res.is_ok() {
            *create = false;
        }
        res
    };
    while checked < max_checks && used > state.target_used_bytes {
        if deadline.is_some_and(|limit| std::time::Instant::now() >= limit) {
            deadline_expired = true;
            break;
        }
        let target_gap = used.saturating_sub(state.target_used_bytes);
        let (mut est_bytes, mut batch) = (0u64, Vec::new());
        while batch.len() < REMOVE_BATCH_SIZE && checked < max_checks {
            if !batch.is_empty() && est_bytes >= target_gap {
                break;
            }
            if deadline.is_some_and(|limit| std::time::Instant::now() >= limit) {
                deadline_expired = true;
                break;
            }
            let Some(path) = state.pending_paths.pop_front() else {
                break;
            };
            checked += 1;
            let entry = entries
                .get(path.as_str())
                .ok_or_else(|| io::Error::other("checkpoint path is missing from the manifest"))?;
            match cleanup_policy(
                &state.root,
                entry,
                manifest.before_epoch_seconds,
                selection.reviewed_sha256.is_some(),
            ) {
                Err(reason) => {
                    if reason.starts_with("deferred:") {
                        state.pending_paths.push_back(path.clone());
                    }
                    state.receipts.push(Receipt {
                        path,
                        result: reason.into(),
                        used_before_bytes: used,
                        used_after_bytes: Some(used),
                    });
                    since_flush += 1;
                    if batch.is_empty()
                        && (since_flush >= REMOVE_BATCH_SIZE
                            || last_flush.elapsed() >= STATE_FLUSH_INTERVAL)
                    {
                        flush_state(&mut state, "in_progress".into(), used, &mut create)?;
                        since_flush = 0;
                        last_flush = std::time::Instant::now();
                    }
                }
                Ok(expected) => {
                    let nonce = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_err(io::Error::other)?
                        .as_nanos();
                    let stage = format!(
                        ".diskm-remove-{}-root-{nonce}-{}",
                        std::process::id(),
                        batch.len()
                    );
                    est_bytes = est_bytes.saturating_add(entry.size.unwrap_or(0));
                    batch.push((path, expected, stage));
                }
            }
        }
        if batch.is_empty() {
            continue;
        }
        for (p, _, _) in batch.iter().rev() {
            state.pending_paths.push_front(p.clone());
        }
        if deadline_expired || deadline.is_some_and(|limit| std::time::Instant::now() >= limit) {
            deadline_expired = true;
            break;
        }
        let log = deletion_log_path()?;
        let timestamp = crate::job_receipt::timestamp(std::time::SystemTime::now())?;
        let root = state.root.clone();
        let batch_items: Vec<_> = batch
            .iter()
            .map(|(p, e, s)| scratch_file_transaction::BatchItem {
                relative: Path::new(p),
                expected: *e,
                stage_name: OsStr::new(s),
                media: !scratch_lease::is_temp_root(&root.path)
                    && !Path::new(p).starts_with("runs"),
                reviewed_sha256: selection.reviewed_sha256,
            })
            .collect();
        let (mut bound, mut bind_failed) = (vec![None; batch.len()], false);
        let outcomes = scratch_file_transaction::remove_batch(
            &root.path,
            (root.dev, root.ino),
            &batch_items,
            deadline,
            |bindings| {
                let staged: Vec<_> = bindings
                    .iter()
                    .map(|&(idx, id)| {
                        bound[idx] = Some(id);
                        StagedEntry {
                            path: batch[idx].0.clone(),
                            stage: batch[idx].2.clone(),
                            stage_identity: Some(id),
                        }
                    })
                    .collect();
                let status = format!("applying:{}", staged[0].path);
                state.native_batch = staged;
                flush_state(&mut state, status, used, &mut create)
                    .inspect_err(|_| bind_failed = true)
            },
        );
        let Ok(outcomes) = outcomes else {
            if bind_failed {
                state.native_batch.clear();
                state.status = "in_progress".into();
            }
            return Ok(report_recovery_required(state, &manifest.entries));
        };
        state.pending_paths.drain(..batch.len());
        let (mut any_removed, mut unresolved) = (false, Vec::new());
        for (idx, ((path, _, stage), outcome)) in batch.into_iter().zip(outcomes).enumerate() {
            let result = match outcome {
                Outcome::Removed {
                    parent_synced: true,
                    allocated_bytes,
                } => {
                    any_removed = true;
                    let field = root
                        .path
                        .join(&path)
                        .to_string_lossy()
                        .replace('\t', "\\t")
                        .replace('\r', "\\r")
                        .replace('\n', "\\n");
                    state.pending_audits.push((
                        log.clone(),
                        format!(
                            "{timestamp}\tdiskm\tremove\t{}\t{field}\t{stage}\n",
                            allocated_bytes.div_ceil(1024)
                        ),
                    ));
                    "removed"
                }
                Outcome::AlreadyAbsent => "already-absent",
                Outcome::PermissionDenied => "kept:permission-denied",
                Outcome::Changed | Outcome::RestoredMismatch => "kept:file-identity-changed",
                Outcome::DeferredOpen { .. } => "deferred:open-file",
                Outcome::DeferredCheck { .. } => "deferred:open-file-check-unavailable",
                Outcome::Unsupported { reason } if reason == "unsafe-staging-root" => {
                    "kept:unsafe-staging-root"
                }
                Outcome::Unsupported { .. } => "kept:native-file-unsupported",
                Outcome::Removed {
                    parent_synced: false,
                    ..
                }
                | Outcome::RecoveryRequired { .. } => {
                    unresolved.push(StagedEntry {
                        path,
                        stage,
                        stage_identity: bound[idx],
                    });
                    continue;
                }
            };
            if result.starts_with("deferred:") {
                state.pending_paths.push_back(path.clone());
            }
            state.receipts.push(Receipt {
                path,
                result: result.into(),
                used_before_bytes: used,
                used_after_bytes: (result != "removed").then_some(used),
            });
        }
        deadline_expired |= deadline.is_some_and(|limit| std::time::Instant::now() >= limit);
        if !unresolved.is_empty() {
            for s in unresolved.iter().rev() {
                state.pending_paths.push_front(s.path.clone());
            }
            let status = format!("applying:{}", unresolved[0].path);
            state.native_batch = unresolved;
            let _ = flush_state(&mut state, status, used, &mut create);
            let _ = flush_audits(&mut state.pending_audits, false);
            return Ok(report_recovery_required(state, &manifest.entries));
        }
        state.native_batch.clear();
        let next = if any_removed {
            "receipt_pending_usage"
        } else {
            "in_progress"
        };
        flush_state(&mut state, next.into(), used, &mut create)?;
        since_flush = 0;
        last_flush = std::time::Instant::now();
        flush_audits(&mut state.pending_audits, false)?;
        if any_removed {
            match mounted_usage(&state.root, Some(&state.filesystem_id)) {
                Ok((_, measured)) => used = measured,
                Err(error) => {
                    state.status = format!("deferred:{error}");
                    state.used_after_bytes = None;
                    write_state(resume_path, &state, false)?;
                    return Ok(report(state));
                }
            }
            for receipt in &mut state.receipts {
                receipt.used_after_bytes.get_or_insert(used);
            }
        }
    }
    state.used_after_bytes = Some(used);
    state.status = if deadline_expired {
        "deferred:deadline".into()
    } else {
        settled_status(&state, used, "deferred:pending-paths")
    };
    write_state(resume_path, &state, create)?;
    Ok(report(state))
}

pub(crate) fn deletion_log_path() -> io::Result<PathBuf> {
    if let Some(path) =
        std::env::var_os("DISK_MAGICIAN_DELETION_LOG").filter(|path| !path.is_empty())
    {
        return Ok(path.into());
    }
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unavailable"))?;
    let sub = if cfg!(target_os = "linux") {
        ".local/state/disk-magician/deletions.log"
    } else {
        "Library/Logs/disk-magician-deletions.log"
    };
    Ok(PathBuf::from(home).join(sub))
}

pub(crate) fn flush_audit(pending: &mut Option<(PathBuf, String)>, replay: bool) -> io::Result<()> {
    let Some(item) = pending.take() else {
        return Ok(());
    };
    let mut batch = vec![item];
    let result = flush_audits(&mut batch, replay);
    if result.is_err() {
        *pending = batch.into_iter().next();
    }
    result
}

fn flush_state_audits(state: &mut ResumeState, replay: bool) -> io::Result<()> {
    let mut all: Vec<_> = state
        .pending_audit
        .iter()
        .chain(state.pending_audits.iter())
        .cloned()
        .collect();
    flush_audits(&mut all, replay)?;
    state.pending_audit = None;
    state.pending_audits.clear();
    Ok(())
}

pub(crate) fn flush_audits(pending: &mut Vec<(PathBuf, String)>, replay: bool) -> io::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let mut grouped = std::collections::BTreeMap::<PathBuf, Vec<&str>>::new();
    for (path, row) in pending.iter() {
        grouped.entry(path.clone()).or_default().push(row.as_str());
    }
    for (path, rows) in grouped {
        #[cfg(test)]
        IO_COUNTERS[1].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let mut log = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        if !log.metadata()?.is_file() {
            return Err(io::Error::other("deletion log must be a regular file"));
        }
        let mut existing = std::collections::HashSet::new();
        if replay {
            let mut reader = io::BufReader::new(&log);
            let (mut line, mut partial) = (Vec::new(), None);
            while reader.read_until(b'\n', &mut line)? > 0 {
                if line.ends_with(b"\n") {
                    existing.insert(std::mem::take(&mut line));
                } else {
                    partial = Some(std::mem::take(&mut line));
                }
            }
            if let Some(prev) = partial {
                if let Some((row, suffix)) = rows
                    .iter()
                    .find_map(|r| r.as_bytes().strip_prefix(prev.as_slice()).map(|s| (*r, s)))
                {
                    log.write_all(suffix)?;
                    existing.insert(row.as_bytes().to_vec());
                } else {
                    log.write_all(b"\n")?;
                }
            }
        }
        let mut buf = Vec::new();
        for row in rows {
            if !existing.contains(row.as_bytes()) {
                buf.extend_from_slice(row.as_bytes());
            }
        }
        if !buf.is_empty() {
            log.write_all(&buf)?;
        }
        log.sync_all()?;
    }
    pending.clear();
    Ok(())
}

fn selected_manifest_paths(
    manifest: &Manifest,
    selected: &[String],
    all_entries: bool,
) -> io::Result<Vec<String>> {
    let paths: Vec<String> = if all_entries {
        if !selected.is_empty() {
            return Err(io::Error::other("--all cannot be combined with --path"));
        }
        manifest
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    } else {
        selected.to_vec()
    };
    let mut manifest_paths = std::collections::HashMap::new();
    for entry in &manifest.entries {
        if manifest_paths
            .insert(entry.path.as_str(), entry.kind.as_str())
            .is_some()
        {
            return Err(io::Error::other("duplicate manifest entry"));
        }
    }
    if paths.is_empty()
        || paths.iter().collect::<std::collections::HashSet<_>>().len() != paths.len()
        || paths.iter().any(|path| {
            !matches!(
                manifest_paths.get(path.as_str()).copied(),
                Some("regular_file" | "managed_run" | "directory")
            )
        })
    {
        return Err(io::Error::other(
            "select unique paths present in the manifest",
        ));
    }
    Ok(paths)
}

fn restored_entry_metadata(root: &Root, relative: &str) -> io::Result<fs::Metadata> {
    let root_metadata = fs::symlink_metadata(&root.path)?;
    if !root_metadata.is_dir() || root_metadata.dev() != root.dev || root_metadata.ino() != root.ino
    {
        return Err(io::Error::other("Scratch root identity changed"));
    }
    crate::scratch_manifest::entry_metadata(&root.path, Path::new(relative), root.dev)
}

pub(crate) fn check_build_lease(root: &Path, relative: &Path) -> Result<(), &'static str> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("deferred:home-unavailable")?;
    let media_roots = if scratch_lease::is_temp_root(root) {
        Vec::new()
    } else {
        crate::scratch_expired::independent_media_roots(&home, root)
            .map_err(|_| "deferred:independent-media-config")?
    };
    check_build_lease_with_media_roots(root, relative, &media_roots)
}

pub(crate) fn check_build_lease_with_media_roots(
    root: &Path,
    relative: &Path,
    media_roots: &[PathBuf],
) -> Result<(), &'static str> {
    check_ownership(root, relative, media_roots, None)
}

pub(crate) fn staged_media_guard(
    root: &Path,
    relative: &Path,
    staged: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<crate::evidence_holds::UpdateLock, &'static str> {
    let state = crate::job_receipt::state_dir(None).map_err(|_| "deferred:evidence-holds")?;
    let lock =
        crate::evidence_holds::UpdateLock::acquire_before(&state, Some(std::time::Instant::now()))
            .map_err(|_| "deferred:evidence-holds")?;
    let home = std::env::var_os("HOME").ok_or("deferred:home-unavailable")?;
    let roots = crate::scratch_expired::independent_media_roots(Path::new(&home), root)
        .map_err(|_| "deferred:independent-media-config")?;
    // The batch probe preceded the ownership checks. Reject any later
    // opener before binding the final inode and bytes.
    let open = scratch_file_transaction::open_file_processes_batch_until(
        &[staged],
        scratch_file_transaction::bounded_probe_deadline(deadline),
    )
    .map_err(|_| "deferred:open-probe")?;
    if open.len() != 1 || !open[0].is_empty() {
        return Err("deferred:open-file");
    }
    check_ownership(root, relative, &roots, Some(staged))?;
    Ok(lock)
}

fn check_ownership(
    root: &Path,
    relative: &Path,
    media_roots: &[PathBuf],
    staged: Option<&Path>,
) -> Result<(), &'static str> {
    let path = root.join(relative);
    let state = crate::job_receipt::state_dir(None).map_err(|_| "deferred:evidence-holds")?;
    let holds = read_json_if_exists::<std::collections::HashMap<PathBuf, String>>(
        &state.join("evidence-holds.json"),
        MAX_MANIFEST_BYTES,
    )
    .map_err(|_| "deferred:evidence-holds")?;
    if holds.is_some_and(|holds| {
        holds
            .keys()
            .any(|held| crate::scratch_expired::held_under(&path, held))
    }) {
        return Err("kept:pr-evidence");
    }
    // A process can use the directory between opening individual captures.
    // A failed process-table scan is not evidence that the directory is idle.
    if let Some(media_root) = media_roots.iter().find(|r| path.starts_with(r)) {
        match scratch_lease::live_cwd_in(media_root) {
            Ok(false) => {}
            Ok(true) => return Err("kept:live-working-directory"),
            Err(_) => return Err("deferred:working-directory-check"),
        }
        // A legacy or pending producer lease may cover the directory even
        // when no process currently has the particular capture open.
        for ancestor in path.ancestors().take_while(|p| *p != root) {
            match scratch_lease::legacy_lease(ancestor, staged.filter(|_| ancestor == path), true) {
                Ok(None) => {}
                Ok(Some(_)) => return Err("kept:live-or-unknown-owner"),
                Err(_) => return Err("deferred:lease-unavailable"),
            }
        }
        let check_path = if staged.is_some() {
            path.parent().ok_or("kept:independent-media-escape")?
        } else {
            &path
        };
        let canonical = check_path
            .canonicalize()
            .map_err(|_| "deferred:identity-unavailable")?;
        if !canonical.starts_with(media_root) {
            return Err("kept:independent-media-escape");
        }
        let mut directories = std::collections::HashSet::new();
        let mut current = root.to_path_buf();
        for component in check_path
            .strip_prefix(root)
            .map_err(|_| "kept:independent-media-escape")?
            .components()
        {
            if !matches!(component, Component::Normal(_)) {
                return Err("kept:independent-media-escape");
            }
            current.push(component);
            let part =
                fs::symlink_metadata(&current).map_err(|_| "deferred:identity-unavailable")?;
            if part.file_type().is_symlink() || part.dev() != root_dev_for_media(root)? {
                return Err("kept:independent-media-escape");
            }
            if part.is_dir() {
                directories.insert(part.ino());
                for marker in [".git", "CACHEDIR.TAG"] {
                    match fs::symlink_metadata(current.join(marker)) {
                        Ok(_) => return Err("kept:independent-media-repository"),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => return Err("deferred:independent-media-repository"),
                    }
                }
            }
        }
        let meta = fs::symlink_metadata(staged.unwrap_or(&path))
            .map_err(|_| "deferred:identity-unavailable")?;
        let root_dev = root_dev_for_media(root)?;
        if scratch_lease::moved_bundle(root, &directories)
            .map_err(|_| "deferred:lease-unavailable")?
        {
            return Err("kept:atomic-build");
        }
        if !meta.is_file() || meta.dev() != root_dev {
            return Err("kept:independent-media-identity");
        }
        if meta.nlink() != 1 {
            return Err("kept:hardlink");
        }
        if !matches!(
            path.extension()
                .and_then(OsStr::to_str)
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some(
                "png"
                    | "jpg"
                    | "jpeg"
                    | "webp"
                    | "gif"
                    | "mp4"
                    | "mov"
                    | "webm"
                    | "mkv"
                    | "wav"
                    | "mp3"
                    | "flac"
            )
        ) {
            return Err("kept:independent-media-type");
        }
        if meta.uid() != unsafe { libc::geteuid() }
            || !crate::scratch_sweep::disposable_output(relative)
        {
            return Err("kept:independent-media-identity");
        }
        return Ok(());
    }
    if staged.is_some() {
        return Err("kept:independent-media-config");
    }
    let bundle = build_bundle(root, relative)?;
    if bundle != root.join(relative) {
        match scratch_lease::lookup_bundle_under_root(&bundle, root) {
            Ok(verified) if matches!(verified.lease.kind, BundleKind::Build) => {
                return Err("kept:atomic-build");
            }
            Ok(verified) if matches!(verified.lease.kind, BundleKind::TempFile) => {}
            Ok(_) => return Err("kept:protected-bundle-kind"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err("kept:atomic-build");
            }
            Err(_) => return Err("deferred:lease-unavailable"),
        }
    }
    check_completed_build(root, &bundle)
}

fn root_dev_for_media(root: &Path) -> Result<u64, &'static str> {
    fs::symlink_metadata(root)
        .map(|metadata| metadata.dev())
        .map_err(|_| "deferred:root-unavailable")
}

pub(crate) fn build_bundle(root: &Path, relative: &Path) -> Result<PathBuf, &'static str> {
    let parts: Vec<_> = relative.components().collect();
    if let [Component::Normal(name)] = parts.as_slice() {
        if name.as_encoded_bytes().starts_with(b"diskm-temp-") && scratch_lease::is_temp_root(root)
        {
            return Ok(root.join(name));
        }
    }
    if parts.len() < 5
        || parts[0].as_os_str() != "runs"
        || parts.iter().any(|part| {
            !matches!(part, std::path::Component::Normal(_))
                || part.as_os_str().as_encoded_bytes().starts_with(b".")
                || part.as_os_str() == "evidence"
        })
    {
        return Err("kept:unmanaged-or-protected");
    }
    Ok(root.join(parts[..4].iter().collect::<PathBuf>()))
}

pub fn check_completed_build(root: &Path, bundle: &Path) -> Result<(), &'static str> {
    let verified = match scratch_lease::lookup_bundle_under_root(bundle, root) {
        Ok(verified) => verified,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return check_legacy_build(bundle),
        Err(_) => return Err("deferred:lease-unavailable"),
    };
    if !matches!(
        verified.lease.kind,
        BundleKind::Build | BundleKind::TempFile
    ) {
        return Err("kept:protected-bundle-kind");
    }
    // A build run is disposable by its own declaration: completed, explicitly
    // abandoned, or never finished by an owner that has since exited (checked
    // below) all qualify. A temp file still needs an explicit completion.
    let finished = match (&verified.lease.kind, &verified.finish) {
        (BundleKind::Build, None) => true,
        (BundleKind::Build, Some(finish)) => matches!(
            finish.outcome,
            FinishOutcome::Completed | FinishOutcome::Abandoned
        ),
        (_, finish) => finish
            .as_ref()
            .is_some_and(|finish| finish.outcome == FinishOutcome::Completed),
    };
    if !finished {
        return Err("kept:build-not-completed");
    }
    match verified.owner_process_state {
        OwnerProcessState::Live => Err("kept:producer-still-live"),
        OwnerProcessState::Unavailable => Err("deferred:producer-identity-unavailable"),
        OwnerProcessState::Exited | OwnerProcessState::IdentityChanged => Ok(()),
    }?;
    if matches!(verified.lease.kind, BundleKind::Build)
        && scratch_lease::live_cwd_in(&verified.lease.filepath)
            .map_err(|_| "deferred:consumer-scan")?
    {
        return Err("kept:live-working-directory");
    }
    Ok(())
}

/// Runs leased by the retired Python allocator follow the same rule as native
/// build runs: a build run whose owner has exited qualifies unless a live
/// process works in it.
fn check_legacy_build(bundle: &Path) -> Result<(), &'static str> {
    match scratch_lease::legacy_lease(bundle, None, false) {
        Ok(None) => Err("kept:lease-missing"),
        Ok(Some(
            scratch_lease::LegacyLease::OtherKind | scratch_lease::LegacyLease::Worktree { .. },
        )) => Err("kept:protected-bundle-kind"),
        Ok(Some(scratch_lease::LegacyLease::Build { owner_live: true })) => {
            Err("kept:producer-still-live")
        }
        Ok(Some(scratch_lease::LegacyLease::Build { owner_live: false })) => {
            if scratch_lease::live_cwd_in(bundle).map_err(|_| "deferred:consumer-scan")? {
                Err("kept:live-working-directory")
            } else {
                Ok(())
            }
        }
        Err(_) => Err("deferred:lease-unavailable"),
    }
}

// A younger requested age requires the separate verified private-copy path.
pub(crate) fn ordinary_cutoff(requested: i64) -> io::Result<i64> {
    Ok(requested.min(crate::preview::current_cutoff(
        crate::time_windows::CONTENT_FLOOR_HOURS,
    )?))
}

fn cleanup_policy(
    root: &Root,
    entry: &Entry,
    cutoff: i64,
    verified: bool,
) -> Result<FileIdentity, &'static str> {
    if entry.kind != "regular_file" {
        return Err("kept:native-file-only");
    }
    let relative = Path::new(&entry.path);
    if let Some(reason) =
        crate::preview::check_verdict_path(&root.path, &root.path.join(relative), root.dev)
    {
        return Err(if reason == "missing" {
            "already-absent"
        } else {
            reason
        });
    }
    check_build_lease(&root.path, relative)?;
    let cutoff = if !verified && !scratch_lease::is_temp_root(&root.path) {
        ordinary_cutoff(cutoff).map_err(|_| "deferred:clock")?
    } else {
        cutoff
    };
    let metadata = match restored_entry_metadata(root, &entry.path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err("already-absent"),
        Err(_) => return Err("deferred:identity-unavailable"),
    };
    let modified = i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec());
    let changed = i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec());
    if !metadata.is_file()
        || metadata.nlink() != 1
        || entry.dev != Some(metadata.dev())
        || entry.ino != Some(metadata.ino())
        || entry.size != Some(metadata.size())
        || entry.mtime_ns.map(i128::from) != Some(modified)
        || entry.ctime_ns.map(i128::from) != Some(changed)
    {
        return Err("kept:file-identity-changed");
    }
    if modified >= i128::from(cutoff) * 1_000_000_000 {
        return Err("kept:recent-activity");
    }
    if !verified {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "deferred:clock")?
            .as_secs() as i64;
        if private_media_backup_window(
            &root.path,
            &root.path.join(relative),
            metadata.mtime(),
            now,
        )? {
            return Err("kept:private-backup-required");
        }
    }
    entry
        .file_identity()
        .map_err(|_| "deferred:identity-unavailable")
}

pub(crate) fn private_media_backup_window(
    root: &Path,
    path: &Path,
    mtime_seconds: i64,
    now_seconds: i64,
) -> Result<bool, &'static str> {
    let home = std::env::var_os("HOME").ok_or("deferred:media-root-config")?;
    let media_roots = crate::scratch_expired::independent_media_roots(Path::new(&home), root)
        .map_err(|_| "deferred:media-root-config")?;
    let is_media = media_roots.iter().any(|media| path.starts_with(media));
    let age = now_seconds.saturating_sub(mtime_seconds);
    Ok(is_media
        && age >= i64::from(crate::time_windows::AUTOMATIC_CLEANUP_MIN_HOURS) * 3600
        && age <= 48 * 3600)
}

fn acknowledge_restored(
    mut state: ResumeState,
    entries: &[Entry],
    relative: &str,
    resume_path: &Path,
    captured: Option<FileIdentity>,
) -> io::Result<Report> {
    let relative_path = Path::new(relative);
    if relative.is_empty()
        || !relative_path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err(io::Error::other("invalid restored manifest path"));
    }
    let entry = entries
        .iter()
        .find(|entry| entry.path == relative)
        .ok_or_else(|| io::Error::other("restored path is missing from the manifest"))?;
    let identity = entry
        .dev
        .zip(entry.ino)
        .filter(|(dev, _)| *dev == state.root.dev)
        .ok_or_else(|| io::Error::other("restored entry identity unavailable"))?;
    let (filesystem_id, used) = mounted_usage(&state.root, Some(state.filesystem_id.as_str()))?;
    let path = state.root.path.join(relative_path);
    if let Some(stage) = state.native_stage.as_ref() {
        if stage_present(&state.root.path, relative_path, stage)? {
            return Err(io::Error::other("native recovery stage is still present"));
        }
    } else if !scratch_recovery::restore_is_settled(&path, identity)? {
        return Err(io::Error::other("quarantine recovery is still unresolved"));
    }
    let metadata = restored_entry_metadata(&state.root, relative)?;
    let expected_type = match entry.kind.as_str() {
        "regular_file" => metadata.is_file(),
        "managed_run" => metadata.is_dir(),
        _ => false,
    };
    let modified = i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec());
    let original_matches = expected_type
        && (metadata.dev(), metadata.ino()) == identity
        && entry.size == Some(metadata.size())
        && entry.mtime_ns.map(i128::from) == Some(modified);
    if !original_matches
        && !captured.is_some_and(|file| {
            metadata.is_file() && file.matches_after_rename(FileIdentity::read(&metadata))
        })
    {
        return Err(io::Error::other(
            "restored path differs from the nominated entry",
        ));
    }
    let used_before = state
        .used_after_bytes
        .or(state.used_before_bytes)
        .unwrap_or(used);
    state.filesystem_id = filesystem_id;
    state.used_after_bytes = Some(used);
    state.pending_paths.pop_front();
    state.in_flight_quarantine_id = None;
    state.native_stage = None;
    state.native_stage_identity = None;
    state.receipts.push(Receipt {
        path: relative.to_owned(),
        result: if original_matches {
            "kept:restored"
        } else {
            "kept:restored-replacement"
        }
        .into(),
        used_before_bytes: used_before,
        used_after_bytes: Some(used),
    });
    state.status = settled_status(&state, used, "in_progress");
    write_state(resume_path, &state, false)?;
    Ok(report(state))
}

fn settled_status(state: &ResumeState, used: u64, pending: &str) -> String {
    if used <= state.target_used_bytes {
        "target_reached"
    } else if state.pending_paths.is_empty() {
        "queue_exhausted"
    } else {
        pending
    }
    .into()
}

fn report(state: ResumeState) -> Report {
    let target_reached = state.status == "target_reached";
    let complete = target_reached || state.status == "queue_exhausted";
    Report {
        status: state.status,
        complete,
        target_reached,
        target_used_bytes: state.target_used_bytes,
        used_before_bytes: state.used_before_bytes,
        used_after_bytes: state.used_after_bytes,
        pending_paths: state.pending_paths.into_iter().collect(),
        receipts: state.receipts,
        recovery: None,
        native_recovery_stage: state
            .native_stage
            .or_else(|| state.native_batch.first().map(|s| s.stage.clone())),
    }
}

fn report_recovery_required(state: ResumeState, entries: &[Entry]) -> Report {
    let recovery = state
        .pending_paths
        .front()
        .filter(|_| state.native_stage.is_none() && state.native_batch.is_empty())
        .map(|path| {
            let identity = entries
                .iter()
                .find(|entry| &entry.path == path)
                .and_then(|entry| entry.dev.zip(entry.ino));
            scratch_recovery::hint(
                &state.root.path,
                path,
                identity,
                state.in_flight_quarantine_id.as_deref(),
            )
        });
    let mut report = report(state);
    report.status = if report.native_recovery_stage.is_some() {
        "recovery_required:check the recorded native stage before resume"
    } else {
        "recovery_required:check exact in-flight quarantine before resume"
    }
    .into();
    report.recovery = recovery;
    report
}
