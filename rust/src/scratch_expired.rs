//! Hourly removal of Scratch folders whose newest content is past the floor.

use crate::scan::{created_epoch_nanos as born, time_epoch_nanos as epoch_ns};
#[cfg(target_os = "macos")]
pub use crate::scratch_file_transaction::owner_clear;
use crate::scratch_file_transaction::rename_noreplace;
pub use crate::scratch_file_transaction::{
    open_paths, open_paths_any, open_paths_any_with, open_paths_any_with_timeout,
    open_pids_in_proc, open_pids_in_proc_batch, run_capture,
};
use crate::scratch_lease::{self, BundleKind, LegacyLease, OwnerProcessState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::hash::{BuildHasher, BuildHasherDefault as Hashes, DefaultHasher};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use std::{collections::BTreeMap, fs};

/// What one complete walk of a unit saw.
#[derive(Default)]
pub struct Observation {
    owner: Option<u32>,
    trash_dirs: std::collections::HashSet<u64>,
    protected_data: bool,
    jsonl_data: bool,
    dot_git: bool,
    rust_object_collision: bool,
    handoff_only_artifact: bool,
    pub newest: i64,
    pub newest_file: i64,
    // Build age is independent of inode status changes (e.g. sibling hardlink removal).
    // Keep ctime in the scan digest and transaction checks for concurrent mutations.
    build_content: i64,
    pub start: i64,  // wall clock when the walk began
    pub digest: u64, // every entry's path, inode, times and size; any change differs
    pub tally: crate::expired_report::Tally,
    pub complete: bool,
    pub gaps: Vec<String>,
    pub repos: Vec<PathBuf>,
}

fn nanos(seconds: i64, fraction: i64) -> i64 {
    seconds * 1_000_000_000 + fraction
}

fn mtime(info: &fs::Metadata) -> i64 {
    nanos(info.mtime(), info.mtime_nsec())
}

fn sig(path: &Path, i: &fs::Metadata) -> u64 {
    let parts = (path, i.ino(), mtime(i), i.ctime(), i.ctime_nsec(), i.len());
    Hashes::<DefaultHasher>::default().hash_one(parts)
}

/// Walk `unit` completely. Any gap makes the result incomplete.
pub fn observe(unit: &Path, device: u64, deadline: Instant, cutoff: i64) -> Observation {
    inspect(unit, device, deadline, cutoff, None)
}
fn inspect(
    unit: &Path,
    device: u64,
    deadline: Instant,
    cutoff: i64,
    owner: Option<u32>,
) -> Observation {
    let mut found = Observation {
        owner,
        complete: true,
        start: epoch_ns(SystemTime::now()).unwrap_or(i64::MAX),
        ..Observation::default()
    };
    found.tally.cutoff = cutoff;
    if unit.to_str().is_none() {
        let path = unit.display();
        found.gaps.push(format!("{path}: non-UTF-8 name"));
    }
    match fs::symlink_metadata(unit) {
        Ok(info) => {
            (found.newest, found.digest) = (mtime(&info), sig(unit, &info));
            found.build_content = mtime(&info);
            if info.is_dir() {
                if owner.is_some() {
                    found.trash_dirs.insert(info.ino());
                }
                walk(unit, device, deadline, &mut found);
            } else {
                found.newest_file = found.newest.max(nanos(info.ctime(), info.ctime_nsec()));
                found.tally.add(&info);
            }
        }
        Err(error) => found.gaps.push(format!("{}: {error}", unit.display())),
    }
    found.complete = found.gaps.is_empty();
    found
}

/// macOS denies reads of its own `TemporaryItems` with EPERM; not a gap.
pub fn expected_denial(path: &Path, error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EPERM) && path.ends_with("TemporaryItems")
}

fn walk(dir: &Path, device: u64, deadline: Instant, found: &mut Observation) {
    if Instant::now() >= deadline {
        found.gaps.push(format!("{}: deadline", dir.display()));
        return;
    }
    let Ok(entries) = fs::read_dir(dir).inspect_err(|e| {
        if found.owner.is_some() || !expected_denial(dir, e) {
            found.gaps.push(format!("{}: {e}", dir.display()));
        }
    }) else {
        return;
    };
    let mut bare = [false; 3];
    for entry in entries {
        if Instant::now() >= deadline {
            found.gaps.push(format!("{}: deadline", dir.display()));
            return;
        }
        let g = &mut found.gaps;
        let Ok(entry) = entry else {
            g.push(format!("{}: unreadable entry", dir.display()));
            continue;
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            g.push(format!("{}: non-UTF-8 name", path.display()));
            continue;
        };
        let info = match fs::symlink_metadata(&path).map_err(|e| e.to_string()) {
            Ok(info) if info.dev() == device => info,
            other => {
                let why = other.err().unwrap_or_else(|| "other device".into());
                found.gaps.push(format!("{}: {why}", path.display()));
                continue;
            }
        };
        let base = collision_base(name).to_ascii_lowercase();
        let object = found.owner.is_none()
            && info.is_file()
            && info.nlink() == 1
            && !base.contains(".sqlite")
            && !name.starts_with('.')
            && name.ends_with(".rcgu.o")
            && crate::session_prune::has_db_ext(&name.to_ascii_lowercase())
            && mach_object(&path);
        found.rust_object_collision |= object;
        let xcode_db = found.owner.is_none()
            && info.is_file()
            && crate::owner_handoff::is_xcode_build_db(&path);
        let nm_memory = found.owner.is_none()
            && info.is_dir()
            && crate::owner_handoff::is_node_modules_memory_dir(&path);
        found.handoff_only_artifact |= xcode_db || nm_memory;
        if base.ends_with(".jsonl") {
            found.jsonl_data = true;
        }
        // A cache sentinel has no gitdir pointer. Include its inode in the
        // ordinary walk so a replacement before staging invalidates the plan.
        let git_marker = name.eq_ignore_ascii_case(".git")
            && !(info.is_file() && info.len() == 0 && info.nlink() == 1);
        if git_marker {
            found.dot_git = true;
        }
        if !found.protected_data {
            let lowered = PathBuf::from(path.as_os_str().to_ascii_lowercase());
            let mut stores = crate::session_prune::STORES.iter();
            let hard_name = (base == "memory" && !nm_memory)
                || (crate::session_prune::protected_data(&base) && !object && !xcode_db);
            found.protected_data = hard_name
                || stores.any(|s| lowered.ends_with(s))
                || lowered.ends_with(".codex/log")
                || lowered.ends_with(".gemini/antigravity-cli/conversations");
        }
        if let Some(uid) = found.owner {
            if uid != info.uid() {
                g.push(format!("{}: foreign owner", path.display()));
                continue;
            }
            if info.is_dir() {
                found.trash_dirs.insert(info.ino());
            }
        } else if git_marker {
            if info.is_dir() || info.is_file() {
                found.repos.push(path);
            }
            continue;
        }
        let directory = info.is_dir() || info.is_symlink();
        bare[0] |= name.eq_ignore_ascii_case("HEAD") && !info.is_dir();
        bare[1] |= name.eq_ignore_ascii_case("objects") && directory;
        bare[2] |= name.eq_ignore_ascii_case("refs") && directory;
        let changed = mtime(&info).max(nanos(info.ctime(), info.ctime_nsec()));
        found.build_content = found
            .build_content
            .max(mtime(&info))
            .max(born(&info).unwrap_or(0));
        found.newest = found.newest.max(changed);
        found.digest = found.digest.wrapping_add(sig(&path, &info));
        if info.is_dir() {
            found.newest_file = found.newest_file.max(born(&info).unwrap_or(0));
            walk(&path, device, deadline, found);
        } else {
            found.newest_file = found.newest_file.max(changed);
            found.tally.add(&info);
        }
    }
    if bare == [true; 3] {
        found.repos.push(dir.to_path_buf());
    }
}

/// Default protection outside the verified completed-build exception.
pub fn lease_protects(_kind: &BundleKind, owner: &OwnerProcessState) -> Option<&'static str> {
    use OwnerProcessState::{Live, Unavailable};
    matches!(owner, Live | Unavailable).then_some("kept:live-or-unknown-owner")
}

/// The lease verdict for the run recorded at `run` whose directory is now at
/// `actual` (the same path unless it is staged).
fn run_lease(root: &Path, run: &Path, actual: &Path) -> Option<&'static str> {
    // Only runs and direct system temporary files have a stable original name.
    if !run.starts_with(root.join("runs")) && run.parent() != Some(root) {
        return None;
    }
    match scratch_lease::lookup_bundle_at(run, root, (run != actual).then_some(actual)) {
        Ok(f) => {
            // Qualifying completed builds already returned in lease_of.
            return lease_protects(&f.lease.kind, &f.owner_process_state).or_else(|| {
                matches!(f.lease.kind, BundleKind::Build).then_some("build-not-ready")
            });
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // A replaced path is a known keep, not an incomplete filesystem probe.
        Err(e) if e.kind() == io::ErrorKind::InvalidData && run == actual => {
            return Some("lease-identity-mismatch")
        }
        Err(_) => return Some("deferred:probe-error:lease-unavailable"),
    }
    legacy_verdict(scratch_lease::legacy_lease(run, Some(actual), true))
}
fn legacy_verdict(result: io::Result<Option<LegacyLease>>) -> Option<&'static str> {
    match result {
        Ok(None) => None,
        Ok(Some(LegacyLease::Build { owner_live: false })) => Some("kept:unfinished-build"),
        Ok(Some(_)) => Some("kept:live-or-unknown-owner"),
        Err(_) => Some("deferred:probe-error:lease-unavailable"),
    }
}

/// Injection points for tests (lease, open, after_stage, crash, before_observe).
#[allow(clippy::type_complexity)]
pub struct Hooks {
    pub lease: Box<dyn Fn(&Path, &Path, &Path) -> Option<&'static str>>,
    pub open: Box<dyn Fn(&[&Path], Duration) -> io::Result<bool>>,
    pub after_stage: Box<dyn Fn(&Path, &Path)>,
    pub before_finish: Box<dyn Fn(&Path)>,
    pub crash: Box<dyn Fn(&str) -> bool>,
    pub before_observe: Option<fn(&Path)>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            lease: Box::new(run_lease),
            open: Box::new(crate::scratch_file_transaction::open_paths_any_with_timeout),
            after_stage: Box::new(|_, _| {}),
            before_finish: Box::new(|_| {}),
            crash: Box::new(|_| false),
            before_observe: None,
        }
    }
}

pub struct Run {
    pub root: PathBuf,
    pub paths: Vec<PathBuf>,
    pub device: u64,
    /// Content newer than this (nanoseconds since the epoch) is fresh.
    pub cutoff: i64,
    pub observed_now: i64,
    pub build_cutoff: Option<i64>,
    pub backup_cutoff: Option<i64>,
    pub release_build: bool,
    pub verified_backup: Option<(PathBuf, String)>,
    handoff: Option<crate::owner_handoff::Handoff>,
    scheduled: BTreeMap<PathBuf, Option<crate::owner_handoff::Handoff>>,
    pub clean: bool,
    pub deadline: Instant,
    pub log: PathBuf,
    pub holds: PathBuf,
    pub hooks: Hooks,
    pub system_tmp: bool,
    pub outputs: bool,
    pub owner_uid: Option<u32>,
    resume_hint: Option<PathBuf>,
}

impl Run {
    // Verify recovery against the exact run before any staged removal.
    pub fn load_handoff(&mut self, manifest: &Path) -> io::Result<()> {
        let [path] = self.paths.as_slice() else {
            return Err(io::Error::other("one evidence run required"));
        };
        if self.release_build || self.system_tmp || self.outputs || self.verified_backup.is_some() {
            return Err(io::Error::other("invalid handoff mode"));
        }
        let h = crate::owner_handoff::Handoff::load(manifest, path, &self.root)?;
        let holds = read_hold_entries(&self.holds)?;
        if !self.cleared(&h, path, &holds) {
            return Err(io::Error::other(
                "unverified recovery, mismatched run or conflicting hold",
            ));
        }
        h.verify(path, self.deadline, true)?;
        self.handoff = Some(h);
        Ok(())
    }

    fn handoff_for(&self, path: &Path) -> Option<&crate::owner_handoff::Handoff> {
        self.handoff
            .as_ref()
            .filter(|h| h.run == path && self.paths.as_slice() == [path])
            .or_else(|| self.scheduled.get(path)?.as_ref())
    }

    /// Discover and apply automatic recovery in the same order as the timer.
    pub fn scheduled_sweep(&mut self) -> io::Result<Report> {
        self.discover_handoffs()?;
        sweep(self)
    }

    // Load the recovery inventory for each atomic run.
    pub fn discover_handoffs(&mut self) -> io::Result<()> {
        if self.outputs || self.system_tmp || self.release_build || self.verified_backup.is_some() {
            return Ok(());
        }
        let state = self
            .holds
            .parent()
            .ok_or_else(|| io::Error::other("no state"))?;
        let dir = state.join("owner-clearances");
        let policy = if self.clean {
            crate::auto_recovery::policy()?
        } else {
            None
        };
        if policy.is_none() && !dir.try_exists()? {
            return Ok(());
        }
        let now = Instant::now();
        let prepare_end = now + self.deadline.saturating_duration_since(now) / 2;
        let holds = read_hold_entries(&self.holds)?;
        for path in candidates(self)?.0 {
            if Instant::now() >= self.deadline {
                break;
            }
            if (!self.paths.is_empty() && !self.paths.contains(&path))
                || !path.starts_with(self.root.join("runs"))
                || path.strip_prefix(&self.root).unwrap().components().count() != 4
            {
                continue;
            }
            let Some(id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let mut manifest = dir.join(format!("{id}.json"));
            if !manifest.try_exists()? {
                let Some(policy) = &policy else {
                    continue;
                };
                if Instant::now() >= prepare_end {
                    continue;
                }
                match self.prepare_recovery(&path, state, &holds, policy, prepare_end) {
                    Ok(Some(new)) => manifest = new,
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("diskm: recovery deferred {id}: {e}");
                        continue;
                    }
                }
            }
            let load = || -> io::Result<_> {
                let h = crate::owner_handoff::Handoff::load(&manifest, &path, &self.root)?;
                let bundle = scratch_lease::lookup_bundle_under_root(&path, &self.root)?;
                if !matches!(bundle.lease.kind, BundleKind::Evidence | BundleKind::Build)
                    || !self.cleared(&h, &path, &holds)
                {
                    return Err(io::Error::other("unreleased run"));
                }
                // Apply verifies just before staging. Preview must prove recovery too.
                if !self.clean {
                    h.verify(&path, self.deadline, true)?;
                }
                Ok(h)
            };
            let result = load();
            if let Err(e) = &result {
                eprintln!("diskm: retained {id}: {e}");
            }
            self.scheduled.insert(path, result.ok());
        }
        Ok(())
    }

    fn prepare_recovery(
        &self,
        path: &Path,
        state: &Path,
        holds: &BTreeMap<PathBuf, String>,
        policy: &crate::run_handoff::PrivateMedia,
        end: Instant,
    ) -> io::Result<Option<PathBuf>> {
        if holds
            .keys()
            .any(|p| p != path && (held_under(path, p) || held_under(p, path)))
        {
            return Ok(None);
        }
        if !policy
            .reviewed
            .keys()
            .any(|p| self.root.join(p).starts_with(path))
        {
            return Ok(None);
        }
        let bundle = scratch_lease::lookup_bundle_under_root(path, &self.root)?;
        let lease = &bundle.lease;
        let build = lease.kind == BundleKind::Build;
        if !matches!(lease.kind, BundleKind::Build | BundleKind::Evidence)
            || !matches!(
                bundle.owner_process_state,
                OwnerProcessState::Exited | OwnerProcessState::IdentityChanged
            )
        {
            return Ok(None);
        }
        let key = if let Some(reason) = holds.get(path) {
            if crate::run_hold::terminal(
                state,
                &self.root,
                path,
                Some(path),
                reason,
                self.cutoff,
                end,
            )
            .is_none()
            {
                return Ok(None);
            }
            reason.trim_start_matches("diskm-run:")
        } else {
            &lease.bundle_id
        };
        let seen = observe(path, self.device, end, self.cutoff);
        if !seen.complete
            || seen.protected_data
            || !seen.repos.is_empty()
            || seen.dot_git
            || seen.jsonl_data
            || seen.handoff_only_artifact
            || unit_protection(self, path).is_some()
            || content_time(&seen) > self.cutoff
            || (build
                && (!needs_backup(self, path, &seen)
                    || completed_build_ready(self, path, path, &seen) != Some(true)))
            || crate::scratch_file_transaction::open_paths_any_until(&[path], end)?
        {
            return Ok(None);
        }
        crate::auto_recovery::prepare(&self.root, path, state, key, policy, end)
    }

    fn cleared(
        &self,
        h: &crate::owner_handoff::Handoff,
        actual: &Path,
        holds: &BTreeMap<PathBuf, String>,
    ) -> bool {
        let Some(state) = self.holds.parent() else {
            return false;
        };
        if !h.approved(state)
            || holds
                .keys()
                .any(|p| p != &h.run && (held_under(p, &h.run) || held_under(&h.run, p)))
        {
            return false;
        }
        if crate::owner_handoff::cache_parent(&h.run).as_deref() == Some(&self.root) {
            return !holds.contains_key(&h.run)
                && crate::preview::repository_ancestor(&self.root, &self.root).is_none()
                && fs::symlink_metadata(actual)
                    .is_ok_and(|m| m.is_dir() && m.dev() == self.device && m.uid() == uid(self));
        }
        let reason = format!("diskm-run:{}", h.run_key);
        if let Some(existing) = holds.get(&h.run) {
            // A private producer manifest uses its lease ID. The independently
            // recorded journal key must also resolve to that very same lease.
            crate::run_hold::terminal(
                state,
                &self.root,
                &h.run,
                Some(actual),
                existing,
                self.cutoff,
                self.deadline,
            )
            .is_some_and(|lease| {
                existing == &reason
                    || (h.run_key == lease.bundle_id
                        && h.files.values().all(|e| e.recovery == "private"))
            })
        } else {
            let staged = (actual != h.run).then_some(actual);
            scratch_lease::lookup_bundle_at(&h.run, &self.root, staged).is_ok_and(|bundle| {
                let exited = matches!(
                    bundle.owner_process_state,
                    OwnerProcessState::Exited | OwnerProcessState::IdentityChanged
                );
                let key_ok = h.run_key == bundle.lease.bundle_id
                    || h.run_key == format!("run-{}", bundle.lease.bundle_id);
                let age_ok = match bundle.lease.kind {
                    BundleKind::Evidence => {
                        bundle.lease.created_epoch_nanos < self.cutoff
                            && bundle
                                .finish
                                .as_ref()
                                .is_none_or(|f| f.finished_epoch_nanos <= self.cutoff)
                    }
                    BundleKind::Build => {
                        let bcut = self.build_cutoff.unwrap_or(self.cutoff);
                        bundle.lease.created_epoch_nanos < bcut
                    }
                    _ => false,
                };
                exited && key_ok && age_ok
            })
        }
    }

    fn blocked(&self, path: &Path, actual: &Path, holds: &BTreeMap<PathBuf, String>) -> bool {
        if let Some(h) = self.handoff_for(path) {
            return !self.cleared(h, actual, holds);
        }
        holds
            .keys()
            .any(|p| held_under(p, path) || held_under(path, p))
    }

    pub fn new(root: &Path, device: u64, cutoff: i64) -> Self {
        Self {
            // Use one spelling for probe byte prefixes and staged lease keys.
            root: root.components().collect(),
            paths: Vec::new(),
            device,
            cutoff,
            observed_now: epoch_ns(SystemTime::now()).unwrap_or(0),
            build_cutoff: None,
            backup_cutoff: None,
            release_build: false,
            verified_backup: None,
            handoff: None,
            scheduled: BTreeMap::new(),
            clean: false,
            deadline: Instant::now() + crate::time_windows::EXPIRED_SWEEP_DEADLINE,
            log: PathBuf::new(),
            holds: PathBuf::new(),
            hooks: Hooks::default(),
            system_tmp: false,
            outputs: false,
            owner_uid: None,
            resume_hint: None,
        }
    }
}

fn resume_order(paths: &mut [PathBuf], hint: Option<&Path>) {
    let Some(index) = hint.and_then(|hint| paths.iter().position(|path| path == hint)) else {
        return;
    };
    paths.rotate_left(index);
}

fn read_resume_hint(path: &Path) -> Option<PathBuf> {
    crate::job_receipt::read_json_if_exists::<PathBuf>(path, 16_384)
        .ok()
        .flatten()
}

fn restore_parent_matches(run: &Run, original: &Path, identity: Option<(u64, u64)>) -> bool {
    let trash = in_trash(run, original);
    if !trash && identity.is_none() {
        return true;
    }
    match identity {
        Some(id) => parent_identity(run, original) == Some(id),
        None => false,
    }
}

fn parent_identity(run: &Run, original: &Path) -> Option<(u64, u64)> {
    let parent = original.parent()?;
    let m = fs::symlink_metadata(parent).ok()?;
    let canonical = fs::canonicalize(parent).ok()?;
    (m.is_dir() && m.uid() == uid(run) && m.dev() == run.device && canonical == parent)
        .then_some((m.dev(), m.ino()))
}

fn probe_open(run: &Run, paths: &[&Path]) -> io::Result<bool> {
    let remaining = run.deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "sweep deadline"));
    }
    let limit = crate::time_windows::OPEN_FILE_PROBE_TIMEOUT.min(remaining);
    (run.hooks.open)(paths, limit)
}

#[derive(Default)]
pub struct Plan {
    pub removals: Vec<PathBuf>,
    pub metadata: BTreeMap<PathBuf, (u64, bool)>, // digest and required completed lease
    pub kept: Vec<(PathBuf, String)>,
    pub timed_out: bool,
    pub units: Vec<Value>,
    pub unreadable_sources: Vec<String>,
    /// Linux only: exact held paths -> live holder PIDs observed for deferred:open-file.
    pub holder_pids: BTreeMap<PathBuf, Vec<u32>>,
}

// Staging moves the original, so the hold must also match without canonicalization.
pub(crate) fn held_under(path: &Path, parent: &Path) -> bool {
    let folded = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    path.starts_with(parent)
        || (cfg!(target_os = "macos") && folded(path).starts_with(folded(parent)))
}

pub(crate) fn read_hold_entries(path: &Path) -> io::Result<BTreeMap<PathBuf, String>> {
    if existing(path)?.is_none() {
        return Ok(BTreeMap::new());
    }
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn sorted_children(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut c = fs::read_dir(dir)?
        .filter(|e| !matches!(e,Err(err) if err.kind()==io::ErrorKind::NotFound))
        .map(|e| e.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    c.sort();
    Ok(c)
}

// Authority: AGENTS.md Scratch expired-sweep scope, plus the user's request
// to register Scratch/evidence/ and judge its descendants independently.
const DEFAULT_CANDIDATE_CONTAINERS: &[&str] = &[
    "tmp",
    "mirrors",
    "worldarchitect.ai",
    "worldarchitect.ai/unknown",
    "evidence",
    "evidence/worldai2d",
    "mirror-output",
];

fn uid(run: &Run) -> u32 {
    run.owner_uid.unwrap_or_else(|| unsafe { libc::geteuid() })
}

fn tmp_keep(path: &Path, owner: u32, dev: u64) -> io::Result<bool> {
    let b = path.file_name().unwrap_or_default().as_encoded_bytes();
    let pfx = "com.apple.,tmux-,ssh-,systemd-private-,snap-private-tmp";
    let skip = b.starts_with(b".") || pfx.split(',').any(|p| b.starts_with(p.as_bytes()));
    let keep = |m: fs::Metadata| {
        m.uid() == owner && m.dev() == dev && (m.is_file() || m.is_dir() || m.is_symlink())
    };
    Ok(!skip && existing(path)?.is_some_and(keep))
}

/// Hidden top-level entries are skipped except the operator's own Scratch
/// Trash (operator request 2026-12-16). Never enumerate the shared parent.
fn trash_dirs(run: &Run) -> [PathBuf; 3] {
    let owner = uid(run);
    [
        format!(".Trashes/{owner}"),
        format!(".Trash-{owner}/files"),
        format!(".Trash-{owner}/info"),
    ]
    .map(|p| run.root.join(p))
}
fn in_trash(run: &Run, path: &Path) -> bool {
    let matches = |p: &Path| trash_dirs(run).iter().any(|d| d == p);
    !run.system_tmp && path.parent().is_some_and(matches)
}
fn trash_owner(run: &Run, path: &Path) -> Option<u32> {
    in_trash(run, path).then(|| uid(run))
}
fn trash_items(run: &Run, found: &mut Vec<PathBuf>, gaps: &mut Vec<PathBuf>) {
    for dir in trash_dirs(run) {
        let parent = dir.parent().unwrap();
        let shared = parent.ends_with(".Trashes");
        // A non-searchable shared macOS metadata directory is outside our namespace.
        if shared && fs::symlink_metadata(parent).is_ok_and(|m| m.mode() & 0o111 == 0) {
            continue;
        }
        let owned =
            |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && m.uid() == uid(run));
        match crate::preview::check_path(&run.root, &dir, run.device) {
            Some("deferred:metadata") => gaps.push(dir),
            None if owned(&dir) && (shared || owned(parent)) => match sorted_children(&dir) {
                Ok(items) => found.extend(items),
                Err(_) => gaps.push(dir),
            },
            _ => {}
        }
    }
}

// Only independent, explicitly enrolled media may be processed file by file.
fn media_files(run: &Run) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?;
    let roots = independent_media_roots(Path::new(&home), &run.root)?;
    let (mut files, mut gaps) = (Vec::new(), Vec::new());
    let mut pending = Vec::new();
    for root in roots {
        match scan_media_root(&run.root, &root, run.device) {
            Ok(path) => pending.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => gaps.push(root),
        }
    }
    while let Some(dir) = pending.pop() {
        if Instant::now() >= run.deadline {
            gaps.push(dir);
            break;
        }
        if crate::preview::repository_ancestor(&run.root, &dir).is_some() {
            gaps.push(dir);
            continue;
        }
        let Ok(children) = sorted_children(&dir) else {
            gaps.push(dir);
            continue;
        };
        for path in children {
            if !run.paths.is_empty() && !run.paths.iter().any(|p| p.starts_with(&path)) {
                continue;
            }
            match fs::symlink_metadata(&path) {
                Ok(m) if m.dev() != run.device || m.is_symlink() => gaps.push(path),
                Ok(m) if m.is_dir() => pending.push(path),
                Ok(m)
                    if m.is_file()
                        && crate::scratch_sweep::disposable_output(
                            path.strip_prefix(&run.root).map_err(io::Error::other)?,
                        ) =>
                {
                    files.push(path)
                }
                Ok(_) => {}
                Err(_) => gaps.push(path),
            }
        }
    }
    files.sort();
    files.dedup();
    Ok((files, gaps))
}

fn candidates(run: &Run) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut found, mut gaps) = (Vec::new(), Vec::new());
    if run.system_tmp {
        for p in sorted_children(&run.root)? {
            if tmp_keep(&p, uid(run), run.device)? {
                found.push(p)
            }
        }
    } else {
        let home = std::env::var_os("HOME").unwrap_or_default();
        let containers = candidate_containers(Path::new(&home), &run.root)?;
        let media_roots = independent_media_roots(Path::new(&home), &run.root)?;
        let mut pending = vec![(run.root.clone(), 0u8)];
        while let Some((dir, depth)) = pending.pop() {
            let children = match sorted_children(&dir) {
                Err(e) if dir != run.root && e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) if dir != run.root && e.kind() == io::ErrorKind::PermissionDenied => {
                    let destination = if depth > 0 { &mut found } else { &mut gaps };
                    destination.push(dir);
                    continue;
                }
                result => result?,
            };
            if media_roots.iter().any(|media| media == &dir) {
                // File selection belongs to the exact-output path. Expiry may
                // never remove an independent media directory as one unit.
                continue;
            }
            for path in children {
                let name = path.file_name().unwrap_or_default();
                if name.as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                let Some(m) = existing(&path)? else { continue };
                let branch = path.parent() == Some(run.root.join("mirror-output").as_path());
                if m.is_dir() && dir == run.root && name == "runs" {
                    pending.push((path, 3));
                } else if m.is_dir()
                    && (depth > 1
                        || (depth == 0
                            && (containers.contains(&path)
                                || media_roots.contains(&path)
                                || branch)))
                {
                    pending.push((path, if branch { 0 } else { depth.saturating_sub(1) }));
                } else {
                    found.push(path)
                }
            }
        }
        trash_items(run, &mut found, &mut gaps);
        found.sort();
    }
    Ok((found, gaps))
}

fn valid_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn candidate_containers(home: &Path, root: &Path) -> io::Result<Vec<PathBuf>> {
    let config = crate::volume_config::configuration(home)?;
    let defaults = DEFAULT_CANDIDATE_CONTAINERS.iter();
    let mut containers: Vec<_> = defaults.map(|p| root.join(p)).collect();
    let Some(entries) = config.get("scratch_expired_candidate_containers") else {
        return Ok(containers);
    };
    let extra: Vec<PathBuf> = serde_json::from_value(entries.clone()).map_err(io::Error::other)?;
    for path in extra {
        if !valid_relative(&path) {
            return Err(io::Error::other("unsafe Scratch candidate container path"));
        }
        containers.push(root.join(path));
    }
    for parent in containers.iter().filter_map(|path| path.parent()) {
        if parent != root && !containers.iter().any(|path| path == parent) {
            return Err(io::Error::other(format!(
                "Scratch candidate container parent must be registered first: {}",
                parent.display()
            )));
        }
    }
    Ok(containers)
}

/// Configured loose media roots are scanned file by file; their directories
/// remain intact. Roots are Scratch-relative and may not name repository or
/// managed-run content.
pub(crate) fn independent_media_roots(home: &Path, root: &Path) -> io::Result<Vec<PathBuf>> {
    let config = crate::volume_config::configuration(home)?;
    let Some(entries) = config.get("scratch_independent_media_roots") else {
        return Ok(Vec::new());
    };
    let entries: Vec<PathBuf> =
        serde_json::from_value(entries.clone()).map_err(io::Error::other)?;
    let mut roots = Vec::with_capacity(entries.len());
    for rel in entries {
        if !valid_relative(&rel)
            || rel.components().next().is_some_and(|part| {
                part.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("runs")
            })
            || rel
                .components()
                .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
        {
            return Err(io::Error::other("unsafe independent media root"));
        }
        let path = root.join(rel);
        // Preserve the declared boundary even while the root is absent.
        // Validate components separately before scanning any files.
        roots.push(path);
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

pub(crate) fn scan_media_root(root: &Path, path: &Path, device: u64) -> io::Result<PathBuf> {
    let mut current = root.to_path_buf();
    for component in path
        .strip_prefix(root)
        .map_err(io::Error::other)?
        .components()
    {
        current.push(component);
        let meta = fs::symlink_metadata(&current)?;
        if !meta.is_dir() || meta.dev() != device {
            return Err(io::Error::other(
                "independent media root crosses a link or device",
            ));
        }
    }
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(root) || held_under(&canonical, &root.join("runs")) {
        return Err(io::Error::other("media root aliases a managed run"));
    }
    Ok(canonical)
}

fn intersects_independent_media(path: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| held_under(path, root) || held_under(root, path))
}

fn collision_base(name: &str) -> &str {
    name.trim_end_matches(|c: char| c.is_ascii_digit() || ". ()".contains(c))
}

fn mach_object(path: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    // 64-bit little-endian MH_OBJECT from Apple Silicon or Intel, with
    // a complete load-command table and a first LC_SEGMENT_64.
    let Ok(mut file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let mut header = [0u8; 40];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    let word = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
    word(0) == 0xfeedfacf
        && matches!(word(4), 0x01000007 | 0x0100000c)
        && word(12) == 1
        && word(16) > 0
        && word(16) <= word(20) / 8
        && word(32) == 0x19
        && word(36) >= 72
        && word(36) <= word(20)
        && file
            .metadata()
            .is_ok_and(|m| m.len() >= 32 + u64::from(word(20)))
}

fn protected_data(name: &str) -> bool {
    let base = collision_base(name).to_ascii_lowercase();
    base == "memory" || base.ends_with(".jsonl") || crate::session_prune::protected_data(&base)
}

// An origin is data, never a filesystem target. Ambiguous origins stay in Trash.
fn disposable_origin(run: &Run, parent: &Path, entry: &str, content: i64) -> Option<bool> {
    use crate::session_prune::STORES;
    let parts = STORES.iter().flat_map(|s| s.split('/'));
    let names = parts.chain(["log", "conversations"]);
    let sensitive = |s: &str| {
        let base = collision_base(s);
        protected_data(s) || names.clone().any(|n| n.eq_ignore_ascii_case(base))
    };
    if sensitive(entry) {
        return Some(false);
    }
    // Without a restore path, even plain text can be recent session data.
    let hours = crate::time_windows::SESSION_STORE_FLOOR_DAYS * 24;
    let old = content < nanos(crate::preview::current_cutoff(hours).ok()?, 0);
    if !parent.ends_with("files") {
        return Some(parent.ends_with("info") || old);
    }
    let info = parent.with_file_name("info");
    let path = info.join(format!("{entry}.trashinfo"));
    match crate::preview::check_path(&run.root, &path, run.device) {
        Some("missing") => return Some(old),
        None if fs::symlink_metadata(&path).ok()?.uid() == uid(run) => {}
        _ => return None,
    }
    let bytes = crate::job_receipt::read_bounded(&path, 65536).ok()?;
    let mut lines = std::str::from_utf8(&bytes).ok()?.lines();
    lines.next().filter(|s| *s == "[Trash Info]")?;
    let mut paths = lines.filter_map(|s| s.strip_prefix("Path="));
    let origin = paths.next()?;
    let valid =
        paths.next().is_none() && !origin.trim().is_empty() && !origin.contains(['%', '\0']);
    Some(valid && !origin.split('/').any(|s| s == ".." || sensitive(s)))
}

pub(crate) fn content_time(seen: &Observation) -> i64 {
    if seen.tally.files[0] > 0 {
        seen.tally.content
    } else {
        seen.newest.max(seen.newest_file)
    }
}

// None uses ordinary retention. A verified build's grace period also
// applies when its files already qualify for ordinary expiry.
fn completed_build_ready(
    run: &Run,
    original: &Path,
    actual: &Path,
    seen: &Observation,
) -> Option<bool> {
    let cutoff = run
        .build_cutoff
        .filter(|_| cfg!(any(target_os = "linux", target_os = "macos")))?;
    let rel = original.strip_prefix(run.root.join("runs")).ok()?;
    if !seen.complete
        || seen.protected_data
        || seen.handoff_only_artifact
        || !seen.repos.is_empty()
        || rel.components().count() != 3
    {
        return None;
    }
    let staged = (original != actual).then_some(actual);
    let bundle = scratch_lease::lookup_bundle_at(original, &run.root, staged).ok()?;
    let finish = bundle.finish.as_ref();
    // Jeffrey, 2026-12-30: automatic object release has a four-hour floor.
    // The separate exact-path operator override still requires a verified build.
    if seen.rust_object_collision && !run.release_build {
        let floor = run.observed_now.saturating_sub(
            i64::from(crate::time_windows::COMPLETED_BUILD_HOURS) * 3600 * 1_000_000_000,
        );
        if bundle.owner_process_state != OwnerProcessState::Exited
            || finish.is_none_or(|f| {
                f.outcome != scratch_lease::FinishOutcome::Completed
                    || f.finished_epoch_nanos > floor
            })
            || seen.build_content > floor
        {
            return None;
        }
    }
    let id = bundle.lease.bundle_id.to_ascii_lowercase();
    if !matches!(bundle.lease.kind, BundleKind::Build)
        || (run.release_build
            && (bundle.owner_process_state != OwnerProcessState::Exited
                || finish.is_none_or(|f| {
                    f.outcome != scratch_lease::FinishOutcome::Completed
                        && run.verified_backup.is_none()
                })))
        || (bundle.owner_process_state == OwnerProcessState::Live
            && finish.is_none_or(|f| f.outcome != scratch_lease::FinishOutcome::Completed))
        || id.contains("backup")
        || id.contains("archive")
    {
        return None;
    }
    // The transaction digest still catches changes during recovery. File birth
    // and parent metadata alone do not refresh idle build content.
    let age_time =
        if seen.tally.files[0] == 0 || bundle.owner_process_state == OwnerProcessState::Live {
            seen.build_content
        } else {
            content_time(seen)
        };
    if age_time > cutoff
        || (bundle.owner_process_state == OwnerProcessState::Live
            && finish.is_some_and(|f| f.finished_epoch_nanos > cutoff))
    {
        return Some(false);
    }
    match bundle.owner_process_state {
        #[cfg(target_os = "macos")]
        OwnerProcessState::Live if !run.release_build => {
            // A live writer group must keep its protection regardless of
            // whether the lease owner pid still matches: owner_clear only
            // inspects the owner pid, not child writers.
            if scratch_lease::recorded_writer_group_live(
                &bundle.lease.filepath,
                bundle.lease.owner.pid,
                bundle.lease.owner.pgid,
            ) || !scratch_lease::owner_identity_matches(&bundle.lease.owner)
            {
                None
            } else {
                Some(owner_clear(bundle.lease.owner.pid, actual, run.deadline))
            }
        }
        OwnerProcessState::Exited | OwnerProcessState::IdentityChanged => Some(true),
        _ => None,
    }
}

// AGENTS.md, recovery decisions (2026-12-30): verify evidence at every age.
// Verify the reviewed source before staging. Persist its pinned URI and digest
// before removal so an interrupted upload cannot count as a successful backup.
fn backup_media(run: &Run, path: &Path, meta: &fs::Metadata) -> io::Result<Option<String>> {
    if !run.outputs {
        return Ok(None);
    }
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?;
    let mut config = crate::volume_config::configuration(Path::new(&home))?;
    let policy: crate::run_handoff::PrivateMedia =
        serde_json::from_value(config["scratch_private_media_offload"].take())?;
    let rel = path.strip_prefix(&run.root).map_err(io::Error::other)?;
    let digest = policy
        .reviewed
        .get(rel)
        .ok_or_else(|| io::Error::other("no reviewed digest"))?;
    let object = policy.upload(
        &run.root,
        rel,
        Path::new("gcloud"),
        run.deadline,
        crate::scratch_file_transaction::FileIdentity::read(meta),
    )?;
    let state = run
        .holds
        .parent()
        .ok_or_else(|| io::Error::other("missing state"))?;
    crate::preview::write_checkpoint(
        &state.join(format!("media-{}-{}.json", meta.ino(), digest)),
        &json!({"path":rel,"sha256":digest,"object":object}),
    )?;
    Ok(Some(digest.clone()))
}

fn unit_protection(run: &Run, original: &Path) -> Option<&'static str> {
    let name = original.file_name()?.to_string_lossy();
    // The new browser profile is private even before its first database exists.
    if name.ends_with(".browser-profile") && original.starts_with(run.root.join("runs")) {
        return Some("browser-profile");
    }
    if protected_data(&name) || name.eq_ignore_ascii_case(".git") {
        return Some("protected-data");
    }
    crate::preview::repository_ancestor(&run.root, original.parent()?)
}

/// Recheck leases and Trash entry identity at discovery and after staging.
fn lease_of(run: &Run, original: &Path, actual: &Path, seen: &Observation) -> Option<&'static str> {
    if let Some(reason) = unit_protection(run, original) {
        return Some(reason);
    }
    if matches!(run.scheduled.get(original), Some(None)) {
        return Some("unverified-handoff");
    }
    let handoff = run.handoff_for(original);
    if seen.protected_data {
        return Some("protected-data");
    }
    if (seen.jsonl_data || seen.dot_git || seen.handoff_only_artifact) && handoff.is_none() {
        return Some("protected-data");
    }
    if !seen.repos.is_empty() && !handoff.is_some_and(|h| h.repos_approved(actual, &seen.repos)) {
        return Some("protected-repository");
    }
    if run.outputs {
        if let Err(reason) =
            crate::scratch_target::check_media(&run.root, original, actual, run.deadline)
        {
            return Some(reason);
        }
        if !run.clean {
            return Some("private-backup-required");
        }
        return None;
    }
    if original.starts_with(run.root.join("evidence")) && handoff.is_none() {
        return Some("private-backup-required");
    }
    if handoff.is_none()
        && original.starts_with(run.root.join("runs"))
        && scratch_lease::lookup_bundle_at(
            original,
            &run.root,
            (original != actual).then_some(actual),
        )
        .is_ok_and(|bundle| matches!(bundle.lease.kind, BundleKind::Evidence))
    {
        return Some("private-backup-required");
    }
    if seen.rust_object_collision
        && completed_build_ready(run, original, actual, seen) != Some(true)
    {
        return Some("protected-data");
    }
    if run.release_build && completed_build_ready(run, original, actual, seen) != Some(true) {
        return Some("not-completed-exited-build");
    }
    let rel = original.strip_prefix(&run.root).ok()?;
    if in_trash(run, original) {
        let parent = original.parent()?;
        let entry = original.file_name()?.to_str()?;
        let safe = disposable_origin(run, parent, entry, seen.tally.content);
        if safe != Some(true) {
            return Some("protected-data");
        }
        if !seen.trash_dirs.is_empty() {
            let moved = Some((&seen.trash_dirs, run.deadline));
            let leases = scratch_lease::lease_at(&run.root, actual, true, moved);
            if let Some(reason) = legacy_verdict(leases) {
                return Some(reason);
            }
        }
        let Ok(m) = fs::symlink_metadata(actual) else {
            return Some("deferred:incomplete");
        };
        let payload = !parent.ends_with("info") && (m.is_dir() || m.is_symlink());
        if crate::preview::check_path(&run.root, parent, run.device).is_some()
            || m.uid() != uid(run)
            || m.dev() != run.device
            || !(m.is_file() || payload)
            || (original == actual && nanos(m.ctime(), m.ctime_nsec()) > run.cutoff)
        {
            return Some("trash-changed");
        }
        if parent.ends_with("info") {
            let payload = parent.with_file_name("files").join(original.file_stem()?);
            // Another sweep can still restore a staged payload.
            let alone = || {
                let dir = run.root.join(STAGES);
                if_present(sorted_children(&dir)).is_ok_and(|entries| {
                    entries.iter().all(|p| {
                        p.extension().is_none_or(|e| e != "intent")
                            || p.file_stem() == actual.parent().and_then(Path::file_name)
                    })
                })
            };
            if original.extension().is_none_or(|e| e != "trashinfo")
                || !matches!(existing(&payload), Ok(None))
                || !alone()
            {
                return Some("trash-metadata");
            }
        }
    }
    let is_run =
        in_trash(run, original) || (rel.components().count() == 4 && rel.starts_with("runs"));
    let name = rel.to_str().unwrap_or_default();
    let is_tmp = run.system_tmp && !name.contains('/') && name.starts_with("diskm-temp-");
    let Ok(info) = fs::symlink_metadata(actual) else {
        return (is_run || is_tmp).then_some("deferred:lease-unavailable");
    };
    if handoff.is_some() {
        return None;
    }
    if let Some(ready) = completed_build_ready(run, original, actual, seen) {
        return (!ready).then_some("build-not-ready");
    }
    ((is_run && info.is_dir()) || (is_tmp && info.is_file()))
        .then(|| (run.hooks.lease)(&run.root, original, actual))
        .flatten()
}

// Jeffrey, Dec 30: from four through 48 hours require GCS or GitHub. Both boundaries are inclusive. Empty units carry no payload to back up.
// Media has its own verified upload transaction at every age.
fn needs_backup(run: &Run, path: &Path, seen: &Observation) -> bool {
    !run.outputs
        && seen.tally.files[0] > 0
        && run
            .backup_cutoff
            .is_some_and(|cut| content_time(seen) >= cut)
        && !run
            .handoff_for(path)
            .is_some_and(|h| h.covers_backup_window())
}

/// Why `path` cannot be removed whole: `(reason, own)` where `own` means the
/// path itself is an indivisible protected subtree, not just a descendant.
/// `full` adds the checks that matter only when removal is on the table.
fn protection(
    run: &Run,
    holds: &BTreeMap<PathBuf, String>,
    path: &Path,
    full: bool,
    seen: &Observation,
) -> Option<(String, bool)> {
    if run.handoff_for(path).is_some() {
        if run.blocked(path, path, holds) {
            return Some(("hold".into(), true));
        }
        return lease_of(run, path, path, seen).map(|r| (r.into(), true));
    }
    if holds
        .get(path)
        .is_some_and(|reason| reason.starts_with("diskm-run:"))
    {
        return Some(("managed-evidence".into(), true));
    }
    if holds.keys().any(|held| held_under(path, held)) {
        return Some(("pr-evidence".into(), true));
    }
    if full && holds.keys().any(|h| held_under(h, path)) {
        return Some(("pr-evidence".into(), false));
    }
    lease_of(run, path, path, seen).map(|r| (r.into(), true))
}

/// Judge one candidate whole: removed when stale, complete and free of
/// protected content; otherwise kept whole. Active workspaces are never
/// descended into.
fn judge(
    run: &Run,
    holds: &BTreeMap<PathBuf, String>,
    media_roots: &[PathBuf],
    plan: &mut Plan,
    path: PathBuf,
    obs: Observation,
) -> io::Result<()> {
    if !in_trash(run, &path) && existing(&path)?.is_none() {
        plan.kept.push((path, "deferred:vanished".into()));
        return Ok(());
    }
    if !run.outputs && intersects_independent_media(&path, media_roots) {
        plan.kept.push((path, "kept:independent-media-root".into()));
        return Ok(());
    }
    let build = completed_build_ready(run, &path, &path, &obs) == Some(true);
    let stale = obs.complete
        && obs.newest.max(obs.newest_file) < obs.start
        && (build || content_time(&obs) <= run.cutoff);
    let held = protection(run, holds, &path, stale, &obs);
    let reason = match held {
        _ if !obs.complete && in_trash(run, &path) => "deferred:incomplete".into(),
        Some((reason, _))
            if !stale
                && obs.complete
                && (run.outputs || path.starts_with(run.root.join("evidence")))
                && reason == "private-backup-required" =>
        {
            "kept:fresh".into()
        }
        Some((reason, true)) => format!("kept:protected-subtree:{reason}"),
        Some((reason, false)) => format!("kept:protected-descendant:{reason}"),
        None if !obs.complete => "deferred:incomplete".into(),
        None if !stale => "kept:fresh".into(),
        None if needs_backup(run, &path, &obs) => "kept:protected-subtree:backup-required".into(),
        None => match (!run.clean).then(|| probe_open(run, &[&path])) {
            Some(Ok(true)) => {
                #[cfg(target_os = "linux")]
                if let Ok(mut pids) = crate::scratch_file_transaction::open_pids_in_proc_until(
                    Path::new("/proc"),
                    &path,
                    Some(run.deadline),
                ) {
                    pids.sort_unstable();
                    pids.dedup();
                    plan.holder_pids.insert(path.clone(), pids);
                }
                "deferred:open-file".into()
            }
            Some(Err(error)) => format!("deferred:probe-error:{error}"),
            _ => {
                plan.metadata.insert(path.clone(), (obs.digest, build));
                plan.removals.push(path);
                return Ok(());
            }
        },
    };
    plan.kept.push((path, reason));
    Ok(())
}

// Local removals first. A stable sort preserves rotated order among handoffs.
fn order_removals(run: &Run, paths: &mut [PathBuf], bytes: &BTreeMap<PathBuf, u64>) {
    paths.sort_by_key(|p| std::cmp::Reverse((!run.scheduled.contains_key(p)).then(|| bytes[p])));
}

/// Judge every candidate under the Scratch root. Nothing is changed.
pub fn plan(run: &Run) -> io::Result<Plan> {
    let (mut found, incomplete_containers) =
        if run.handoff.as_ref().is_some_and(|h| {
            crate::owner_handoff::cache_parent(&h.run).as_deref() == Some(&run.root)
        }) {
            (run.paths.clone(), Vec::new())
        } else if run.outputs {
            media_files(run)?
        } else {
            candidates(run)?
        };
    let home = std::env::var_os("HOME").unwrap_or_default();
    let media_roots = if run.system_tmp {
        Vec::new()
    } else {
        independent_media_roots(Path::new(&home), &run.root)?
    };
    if !run.paths.is_empty() {
        if run.paths.iter().any(|path| {
            !found.contains(path)
                || (!run.system_tmp
                    && ((!run.outputs && !path.is_dir() && !in_trash(run, path))
                        || crate::preview::check_path(&run.root, path, run.device).is_some()))
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an exact expired Scratch candidate",
            ));
        }
        found.retain(|path| run.paths.contains(path));
    }
    if let Some(path) = &run.resume_hint {
        resume_order(&mut found, read_resume_hint(path).as_deref());
    }
    let mut plan = Plan::default();
    // Keep held units in the ordinary observation pass so reports retain their
    // measured byte counts. `judge` applies the hold after this single walk.
    let holds = read_hold_entries(&run.holds)?;
    let scheduled_full = run.resume_hint.is_some() && run.paths.is_empty();
    let (device, cutoff, before_observe) = (run.device, run.cutoff, run.hooks.before_observe);
    let now = Instant::now();
    let remaining = run.deadline.saturating_duration_since(now);
    let observe_deadline = if remaining > Duration::from_secs(10) {
        let evict_reserve = (remaining / 4).clamp(Duration::from_secs(5), Duration::from_secs(120));
        now + remaining.saturating_sub(evict_reserve)
    } else {
        run.deadline
    };
    // Scheduled sweeps are background work. Keep them to one worker, scan
    // unheld units first, and reserve the final bounded slice for held units
    // so one large hold cannot consume the whole scheduled pass.
    let held =
        |p: &Path| scheduled_full && run.handoff_for(p).is_none() && run.blocked(p, p, &holds);
    if scheduled_full {
        found.sort_by_cached_key(|p| held(p));
    }
    let reserve = if found.last().is_some_and(|p| held(p)) {
        (remaining / 4).min(Duration::from_secs(120))
    } else {
        Duration::ZERO
    };
    let items: Vec<_> = found
        .iter()
        .map(|p| {
            (
                p,
                trash_owner(run, p),
                if held(p) {
                    observe_deadline
                } else {
                    observe_deadline - reserve
                },
            )
        })
        .collect();
    let observed = crate::scan::parallel(
        &items,
        scheduled_full.then_some(1),
        |&(path, owner, deadline)| {
            if let Some(hook) = before_observe {
                hook(path);
            }
            inspect(path, device, deadline, cutoff, owner)
        },
    );
    let observe_timed_out = Instant::now() >= observe_deadline;
    let mut removal_bytes = BTreeMap::new();
    for path in incomplete_containers {
        plan.kept.push((path.clone(), "deferred:incomplete".into()));
        plan.units.push(json!({
            "path": path.to_string_lossy(),
            "disposition": "deferred:incomplete",
            "gaps": ["registered container could not be enumerated"]
        }));
    }
    let mut resume_candidate = None;
    let mut second = run.resume_hint.as_ref().and_then(|_| found.get(1).cloned());
    for (index, (path, seen)) in found.into_iter().zip(observed).enumerate() {
        let expired = Instant::now() >= run.deadline;
        if run.resume_hint.is_some()
            && resume_candidate.is_none()
            && (expired || seen.gaps.iter().any(|gap| gap.ends_with(": deadline")))
        {
            // A slow first tree should not monopolize every pass. Retry it after wrapping.
            resume_candidate = Some(if index == 0 {
                second.take().unwrap_or_else(|| path.clone())
            } else {
                path.clone()
            });
        }
        let gaps = &mut plan.unreadable_sources;
        gaps.extend(seen.gaps.iter().take(3.min(10 - gaps.len())).cloned());
        let (t, removals) = (&seen.tally, plan.removals.len());
        let bytes = t.bytes[0];
        let mut unit = json!({"path": path.to_string_lossy(), "newest_content_ns": t.content,
            "newest_metadata_ns": seen.newest.max(seen.newest_file), "files": t.files[0],
            "old_files": t.files[1], "bytes": bytes, "old_bytes": t.bytes[1],
            "gaps": seen.gaps.iter().take(3).collect::<Vec<_>>()});
        if expired {
            plan.kept.push((path, "deferred:incomplete".into()));
        } else {
            judge(run, &holds, &media_roots, &mut plan, path, seen)?;
        }
        let eligible = plan.removals.len() > removals;
        let why = if eligible {
            removal_bytes.insert(plan.removals[removals].clone(), bytes);
            "eligible"
        } else {
            plan.kept.last().unwrap().1.as_str()
        };
        unit["eligible_bytes"] = json!(if eligible { bytes } else { 0 });
        unit["unreadable_sources"] = Value::Null;
        unit["disposition"] = json!(why);
        plan.units.push(unit);
    }
    order_removals(run, &mut plan.removals, &removal_bytes);
    plan.timed_out = observe_timed_out || Instant::now() >= run.deadline;
    if let Some(hint_path) = &run.resume_hint {
        if let Err(error) = crate::preview::write_checkpoint(hint_path, &resume_candidate) {
            eprintln!("diskm: could not save scan position: {error}");
        }
    }
    Ok(plan)
}

const STAGES: &str = ".diskm-expired";

/// What a stage records so an interrupted run can be finished or undone.
#[derive(Serialize, Deserialize)]
pub struct Intent {
    pub state: String,
    pub original: PathBuf,
    pub device: u64,
    pub inode: u64,
    #[serde(default)]
    pub parent_identity: Option<(u64, u64)>,
    #[serde(default)]
    pub media: bool,
    #[serde(default)]
    pub backup_digest: Option<String>,
    #[serde(default)]
    pub build: bool,
    pub newest: i64,
    pub bytes: u64,
    pub row: String,
}

#[derive(Default)]
pub struct Report {
    pub removed: Vec<(PathBuf, u64)>,
    pub would_remove: Vec<PathBuf>,
    pub deferred: Vec<(PathBuf, String)>,
    pub kept: BTreeMap<String, usize>,
    pub interrupted: Vec<String>,
    pub timed_out: bool,
    pub units: Vec<Value>,
    pub unreadable_sources: Vec<String>,
    /// Linux only: exact held paths -> verified live holder PIDs (deferred:open-file).
    pub holder_pids: BTreeMap<PathBuf, Vec<u32>>,
}

const LIST_CAP: usize = 500;

impl Report {
    /// Printable report: capped lists for removed/would_remove/deferred, counts for kept.
    pub fn summary(&self) -> Value {
        let mut truncated = serde_json::Map::new();
        let mut cap = |n: &str, v: Vec<Value>| {
            if v.len() > LIST_CAP {
                truncated.insert(n.into(), json!(v.len() - LIST_CAP));
            }
            v.into_iter().take(LIST_CAP).collect::<Vec<_>>()
        };
        let t = |p: &Path| p.to_string_lossy().into_owned();
        let rem: Vec<_> = self.removed.iter().map(|(p, b)| json!([t(p), b])).collect();
        let wr: Vec<_> = self.would_remove.iter().map(|p| json!(t(p))).collect();
        let reasons = self.deferred.iter();
        let def = reasons.clone().map(|(p, w)| json!([t(p), w])).collect();
        let int: Vec<_> = self.interrupted.iter().map(|r| json!(r)).collect();
        // Count every observed unit once, including apply-time holds beyond LIST_CAP.
        let mut units = self.units.clone();
        let deferred: BTreeMap<_, _> = reasons.map(|(p, r)| (t(p), r)).collect();
        let mut blocked = BTreeMap::<String, u64>::new();
        for unit in &mut units {
            if let Some(reason) = deferred.get(unit["path"].as_str().unwrap_or_default()) {
                unit["disposition"] = json!(reason);
                unit["eligible_bytes"] = json!(0);
            }
            let reason = unit["disposition"].as_str().unwrap_or_default();
            if reason.starts_with("kept:") || reason.starts_with("deferred:") {
                *blocked.entry(reason.to_owned()).or_default() +=
                    unit["bytes"].as_u64().unwrap_or(0);
            }
        }
        let gib: BTreeMap<_, _> = blocked
            .iter()
            .map(|(k, &v)| (k, v as f64 / 1_073_741_824.0))
            .collect();
        let totals = crate::expired_report::totals(&units);
        json!({"removed": cap("removed", rem),
            "would_remove": cap("would_remove", wr),
            "deferred": cap("deferred", def), "interrupted": cap("interrupted", int),
            "units": cap("units", units), "kept": self.kept, "timed_out": self.timed_out,
            "blocked_bytes_by_reason": blocked, "blocked_gib_by_reason": gib,
            "holder_pids": self.holder_pids.iter().map(|(p, pids)| (t(p), json!(pids))).collect::<serde_json::Map<_, _>>(),
            "totals": totals, "truncated": truncated,
            "unreadable_sources": self.unreadable_sources})
    }

    /// The receipt is bounded, but pressure attribution needs every measured unit.
    pub fn into_summary_and_units(self) -> (Value, Vec<Value>) {
        (self.summary(), self.units)
    }

    pub fn complete(&self) -> bool {
        self.unreadable_sources.is_empty()
            && !self.timed_out
            && !self.kept.keys().any(|k| incomplete_reason(k))
            && !self
                .deferred
                .iter()
                .any(|(_, r)| incomplete_reason(r) || r.contains("lease-unavailable"))
    }
}

fn incomplete_reason(r: &str) -> bool {
    let a = ["incomplete", "probe-error:", "check-error:"];
    let b = ["restore-blocked", "repository-metadata"];
    r.contains("restore-parent-identity") || a.iter().chain(&b).any(|s| r.contains(s))
}

fn write_intent(path: &Path, intent: &Intent) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(intent).map_err(io::Error::other)?)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    fs::File::open(path.parent().unwrap_or(path))?.sync_all()
}

fn alive(pid: i32) -> bool {
    let e = || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    (unsafe { libc::kill(pid, 0) } == 0) || e()
}

fn allocated(path: &Path) -> u64 {
    let Ok(info) = fs::symlink_metadata(path) else {
        return 0;
    };
    let kids = info
        .is_dir()
        .then(|| sorted_children(path).unwrap_or_default());
    info.blocks() * 512 + kids.iter().flatten().map(|c| allocated(c)).sum::<u64>()
}

fn make_writable(path: &Path) -> io::Result<()> {
    if existing(path)?.is_some_and(|info| info.is_dir()) {
        if_present(fs::set_permissions(path, fs::Permissions::from_mode(0o700)))?;
        for child in if_present(sorted_children(path))? {
            make_writable(&child)?;
        }
    }
    Ok(())
}

type Verdict = Result<(), String>;

fn staged_ok(run: &Run, item: &Path, intent: &Intent) -> io::Result<Verdict> {
    let original = run.root.join(&intent.original);
    // Bind both probes and the last walk to the same lease and completion.
    // The final read is metadata only. Never launch a process after it.
    let read = || scratch_lease::bundle_data(&original, &run.root, Some(item)).ok();
    let receipt = intent.build.then(read);
    let seen = match staged_observation(run, item, &original, intent, None)? {
        Ok(seen) => seen,
        Err(reason) => return Ok(Err(reason)),
    };
    match probe_open(run, &[item, &original]) {
        Ok(false) => {}
        Ok(true) => return Ok(Err("open-file".into())),
        Err(error) => return Ok(Err(format!("probe-error:{error}"))),
    }
    // The open-file probe may take most of the run budget. Rewalk afterwards:
    // a file created and closed while lsof ran must not be judged from stale
    // pre-probe evidence.
    if intent.build && completed_build_ready(run, &original, item, &seen) != Some(true) {
        return Ok(Err("completed-lease-changed".into()));
    }
    if let Some((backup, digest)) = &run.verified_backup {
        if !intent.build
            || !crate::build_backup::verify(item, backup).is_ok_and(|got| got == *digest)
        {
            return Ok(Err("backup-changed".into()));
        }
    }
    let after = staged_observation(run, item, &original, intent, Some(seen.digest))?;
    if receipt.is_some_and(|old| old.is_none() || read() != old) {
        return Ok(Err("completed-lease-changed".into()));
    }
    Ok(after.map(|_| ()))
}

fn staged_observation(
    run: &Run,
    item: &Path,
    original: &Path,
    intent: &Intent,
    expected_digest: Option<u64>,
) -> io::Result<Result<Observation, String>> {
    let info = fs::symlink_metadata(item)?;
    if (intent.media || in_trash(run, original))
        && !restore_parent_matches(run, original, intent.parent_identity)
    {
        return Ok(Err("trash-parent".into()));
    }
    if (info.dev(), info.ino()) != (intent.device, intent.inode) {
        return Ok(Err("identity".into()));
    }
    // Recovery can run after an interrupted deletion was staged. Re-read the
    // configured boundaries here because the media root may have been
    // registered after the original plan was made.
    if !run.system_tmp && !intent.media {
        let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?;
        if intersects_independent_media(
            original,
            &independent_media_roots(Path::new(&home), &run.root)?,
        ) {
            return Ok(Err("independent-media-root".into()));
        }
    }
    let owner = trash_owner(run, original);
    let seen = inspect(item, run.device, run.deadline, run.cutoff, owner);
    if !seen.complete {
        let gap = seen.gaps.first().map_or("", String::as_str);
        return Ok(Err(format!("incomplete:{gap}")));
    }
    let staged = i64::from(intent.state == "staged"); // a staged file's ctime is its rename
    if expected_digest.is_some_and(|digest| digest != seen.digest) {
        return Ok(Err("changed-during-probe".into()));
    }
    if seen.newest_file.max(seen.newest * staged) > intent.newest {
        return Ok(Err("fresh-content".into()));
    }
    let holds = read_hold_entries(&run.holds)?;
    if run.blocked(original, item, &holds) {
        return Ok(Err("hold".into()));
    }
    if needs_backup(run, original, &seen) {
        return Ok(Err("backup-required".into()));
    }
    if intent.build {
        if let Some(reason) = unit_protection(run, original) {
            return Ok(Err(reason.into()));
        }
    } else if let Some(reason) = lease_of(run, original, item, &seen) {
        let short = reason.split_once(':').map_or(reason, |(_, s)| s);
        return Ok(Err(format!("lease-{short}")));
    }
    Ok(Ok(seen))
}

/// Metadata of `path`, or `None` only when it is truly absent.
fn existing(path: &Path) -> io::Result<Option<fs::Metadata>> {
    if_present(fs::symlink_metadata(path).map(Some))
}

fn if_present<T: Default>(result: io::Result<T>) -> io::Result<T> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        other => other,
    }
}

fn crashed(run: &Run, point: &str) -> io::Result<()> {
    (!(run.hooks.crash)(point))
        .then_some(())
        .ok_or_else(|| io::Error::other(format!("simulated crash at {point}")))
}

/// Delete the staged item, then make the receipt durable, then drop the
/// intent. Replaying skips a row already in the log.
fn finish(run: &Run, s: &Path, ip: &Path, i: &mut Intent, r: &mut Report) -> io::Result<()> {
    let item = s.join("item");
    if let Some(info) = existing(&item)? {
        let state = run
            .holds
            .parent()
            .ok_or_else(|| io::Error::other("hold state directory unavailable"))?;
        let original = run.root.join(&i.original);
        let handoff = run.handoff_for(&original);
        // Network verification must precede the final open/lease checks, outside the holds lock.
        if let Some(h) = handoff {
            if i.backup_digest.as_ref() != Some(&h.digest)
                || h.verify(&item, run.deadline, true).is_err()
                || staged_ok(run, &item, i)?.is_err()
            {
                return restore(run, s, ip, i, "handoff-changed", r);
            }
        }
        let hold_lock =
            crate::evidence_holds::UpdateLock::acquire_before(state, Some(run.deadline))?;
        let mut holds = read_hold_entries(&run.holds)?;
        let blocked = run.blocked(&original, &item, &holds);
        if handoff.is_some_and(|h| h.verify(&item, run.deadline, false).is_err()) {
            drop(hold_lock);
            return restore(run, s, ip, i, "handoff-changed", r);
        }
        if i.media {
            use sha2::{Digest, Sha256};
            let valid = restore_parent_matches(run, &original, i.parent_identity)
                && crate::scratch_target::check_media(&run.root, &original, &item, run.deadline)
                    .is_ok()
                && match &i.backup_digest {
                    Some(expected) => fs::read(&item)
                        .is_ok_and(|b| format!("{:x}", Sha256::digest(b)) == *expected),
                    None => false,
                }
                && fs::symlink_metadata(&item).is_ok_and(|m| {
                    (m.dev(), m.ino()) == (i.device, i.inode)
                        && nanos(m.ctime(), m.ctime_nsec()) <= i.newest
                        && mtime(&m) <= run.cutoff
                });
            if !valid {
                drop(hold_lock);
                return restore(run, s, ip, i, "media-changed", r);
            }
        }
        if blocked {
            drop(hold_lock);
            return restore(run, s, ip, i, "hold", r);
        }
        if i.state != "deleting" {
            i.bytes = allocated(&item);
            let timestamp = crate::job_receipt::timestamp(std::time::SystemTime::now())?;
            let path = run.root.join(&i.original).to_string_lossy().into_owned();
            let path = path
                .replace('\t', "\\t")
                .replace('\r', "\\r")
                .replace('\n', "\\n");
            let nonce = s.file_name().unwrap_or_default().to_string_lossy();
            let kb = i.bytes.div_ceil(1024);
            i.row = format!("{timestamp}\tdiskm-expired\tremove\t{kb}\t{path}\t{nonce}\n");
            i.state = "deleting".into();
            write_intent(ip, i)?;
        }
        let gone = if info.is_dir() {
            make_writable(&item).and_then(|()| fs::remove_dir_all(&item))
        } else {
            fs::remove_file(&item)
        };
        match gone {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && handoff.is_none() => {
                return restore(run, s, ip, i, "permission-denied", r);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
        if handoff.is_some() {
            holds.remove(&original);
            crate::evidence_holds::write_atomic(&run.holds, &holds)?;
        }
        drop(hold_lock);
    }
    crashed(run, "removed")?;
    crate::scratch_target::flush_audit(&mut Some((run.log.clone(), i.row.clone())), true)?;
    if let Err(e) = fs::remove_file(ip) {
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
    }
    let _ = fs::remove_dir(s);
    r.removed.push((run.root.join(&i.original), i.bytes));
    Ok(())
}

/// Put the staged item back; if its name is taken keep stage and intent.
fn restore(run: &Run, s: &Path, ip: &Path, i: &Intent, c: &str, r: &mut Report) -> io::Result<()> {
    let original = run.root.join(&i.original);
    if !restore_parent_matches(run, &original, i.parent_identity) {
        r.deferred
            .push((original, "deferred:restore-parent-identity".into()));
        return Ok(());
    }
    crashed(run, "restore")?;
    if i.state == "deleting" {
        // What a refused deletion already removed still needs its audit row.
        let lost = i.bytes.saturating_sub(allocated(&s.join("item")));
        let kb = lost.div_ceil(1024).to_string();
        let sized = |(n, f): (usize, &str)| if n == 3 { kb.clone() } else { f.into() };
        let row: Vec<_> = i.row.split('\t').enumerate().map(sized).collect();
        let mut audit = (lost > 0).then(|| (run.log.clone(), row.join("\t")));
        crate::scratch_target::flush_audit(&mut audit, true)?;
    }
    let verdict: String = if rename_noreplace(&s.join("item"), &original).is_ok() {
        fs::remove_file(ip)?;
        let _ = fs::remove_dir(s);
        format!("deferred:restored:{c}")
    } else {
        "deferred:restore-blocked".into()
    };
    r.deferred.push((original, verdict));
    Ok(())
}

/// A unit renamed into its stage, awaiting the staged-tree check.
struct Staged {
    stage: PathBuf,
    intent_path: PathBuf,
    intent: Intent,
}

fn stage_unit(
    run: &Run,
    meta: Option<&(u64, bool)>,
    path: &Path,
    report: &mut Report,
) -> io::Result<Option<Staged>> {
    let owner = trash_owner(run, path);
    let seen = inspect(path, run.device, run.deadline, run.cutoff, owner);
    let holds = read_hold_entries(&run.holds)?;
    let build = completed_build_ready(run, path, path, &seen) == Some(true);
    let stale = seen.complete && meta == Some(&(seen.digest, build));
    if needs_backup(run, path, &seen) {
        report
            .deferred
            .push((path.into(), "deferred:backup-required".into()));
        return Ok(None);
    }
    let prot = protection(run, &holds, path, true, &seen);
    let gone = || existing(path).map(|found| found.is_none());
    let vanished = || (path.into(), "deferred:vanished".into());
    if let Some(why) = match prot.as_ref().map(|(r, _)| r.as_str()) {
        _ if owner.is_some() && !seen.complete => Some("deferred:incomplete".into()),
        _ if (prot.is_some() || !seen.complete) && gone()? => Some("deferred:vanished".into()),
        Some(r) if incomplete_reason(r) || r.contains("lease-unavailable") => {
            Some(format!("deferred:{r}"))
        }
        _ if !seen.complete => Some("deferred:incomplete".into()),
        _ if prot.is_some() || !stale => Some("deferred:changed".into()),
        _ => match probe_open(run, &[path]) {
            Ok(true) => Some("deferred:open-file".into()),
            Err(e) => Some(format!("deferred:probe-error:{e}")),
            Ok(false) => None,
        },
    } {
        report.deferred.push((path.to_path_buf(), why));
        return Ok(None);
    }
    let Some(info) = existing(path)? else {
        report.deferred.push(vanished());
        return Ok(None);
    };
    // Run remote checks only for a selected, idle, unchanged unit. Doing them
    // during discovery can consume the whole sweep deadline before any removal.
    if let Some(Some(h)) = run.scheduled.get(path) {
        let prepared = if h.files.values().any(|e| e.recovery == "private") {
            crate::owner_handoff::archive_private(h, run.holds.parent().unwrap(), run.deadline)
                .map(|_| ())
        } else {
            h.verify(path, run.deadline, true)
        };
        if let Err(e) = prepared {
            report
                .deferred
                .push((path.into(), format!("deferred:handoff:{e}")));
            return Ok(None);
        }
    }
    let backup_digest = match backup_media(run, path, &info) {
        Ok(d) => d,
        Err(e) => {
            report
                .deferred
                .push((path.into(), format!("deferred:private-backup-required:{e}")));
            return Ok(None);
        }
    };
    let now = epoch_ns(SystemTime::now()).unwrap_or(0);
    let name = format!("{}-{now}", std::process::id());
    let dir = safe_stages(run, true)?.ok_or_else(|| io::Error::other("missing staging root"))?;
    let (stage, intent_path) = (dir.join(&name), dir.join(format!("{name}.intent")));
    let guarded = owner.is_some() || run.outputs;
    let identity = guarded.then(|| parent_identity(run, path)).flatten();
    if guarded && identity.is_none() {
        let why = "deferred:incomplete".into();
        report.deferred.push((path.into(), why));
        return Ok(None);
    }
    fs::create_dir(&stage)?;
    let original = path.strip_prefix(&run.root).map_err(io::Error::other)?;
    let mut intent = Intent {
        state: "staged".into(),
        original: original.into(),
        device: info.dev(),
        inode: info.ino(),
        parent_identity: identity,
        media: run.outputs,
        backup_digest: run
            .handoff_for(path)
            .map(|h| h.digest.clone())
            .or(backup_digest),
        build,
        newest: seen.newest,
        bytes: 0,
        row: String::new(),
    };
    let hold_state = run
        .holds
        .parent()
        .ok_or_else(|| io::Error::other("hold state directory unavailable"))?;
    let hold_lock =
        crate::evidence_holds::UpdateLock::acquire_before(hold_state, Some(run.deadline))?;
    let unheld = protection(run, &read_hold_entries(&run.holds)?, path, true, &seen).is_none();
    // Check for concurrent payload restores before publishing our own intent.
    write_intent(&intent_path, &intent)?;
    let item = stage.join("item");
    if info.is_dir() && in_trash(run, path) {
        crashed(run, "before-trash-rename")?;
    }
    let expected = if info.is_dir() {
        sig(path, &info)
    } else {
        seen.digest
    };
    let ok = unheld && fs::symlink_metadata(path).is_ok_and(|m| sig(path, &m) == expected);
    let moved = (ok && (!run.outputs || restore_parent_matches(run, path, identity)))
        .then(|| fs::rename(path, &item));
    drop(hold_lock);
    if let Err(error) = moved.unwrap_or(Err(io::ErrorKind::Other.into())) {
        let _ = fs::remove_file(&intent_path).and(fs::remove_dir(&stage));
        let vanished = error.kind() == io::ErrorKind::NotFound || gone().unwrap_or(false);
        let defer = !ok || vanished || error.kind() == io::ErrorKind::PermissionDenied;
        let reason = if vanished {
            "deferred:vanished"
        } else if !ok {
            "deferred:changed"
        } else {
            "deferred:permission-denied"
        };
        defer.then(|| report.deferred.push((path.into(), reason.into())));
        return if defer { Ok(None) } else { Err(error) };
    }
    if !info.is_dir() {
        let Some(m) = existing(&item)? else {
            let _ = fs::remove_file(&intent_path).and(fs::remove_dir(&stage));
            report.deferred.push(vanished());
            return Ok(None);
        }; // a file's rename reset its ctime: record it
        intent.newest = intent.newest.max(nanos(m.ctime(), m.ctime_nsec()));
        write_intent(&intent_path, &intent)?;
    }
    (run.hooks.after_stage)(path, &item);
    crashed(run, "staged")?;
    Ok(Some(Staged {
        stage,
        intent_path,
        intent,
    }))
}

fn safe_stages(run: &Run, create: bool) -> io::Result<Option<PathBuf>> {
    let s = run.system_tmp.then(|| format!("{STAGES}-{}", uid(run)));
    let dir = run.root.join(s.as_deref().unwrap_or(STAGES));
    if create {
        let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
    }
    let Some(m) = existing(&dir)? else {
        return Ok(None);
    };
    let bad = (run.system_tmp || run.root.ends_with(".cache"))
        && (m.uid() != uid(run) || m.mode() & 0o077 != 0);
    if m.file_type().is_symlink() || !m.is_dir() || m.dev() != run.device || bad {
        return Err(io::Error::other("unsafe staging root"));
    }
    Ok(Some(dir))
}

/// Recover stages of dead processes (dry run only lists them).
fn recover(
    run: &Run,
    report: &mut Report,
    exact: Option<&crate::owner_handoff::Handoff>,
) -> io::Result<()> {
    let Some(dir) = safe_stages(run, false)? else {
        return Ok(());
    };
    for intent_path in if_present(sorted_children(&dir))? {
        let f = intent_path.file_name().and_then(|n| n.to_str());
        let Some(name) = f.and_then(|n| n.strip_suffix(".intent")) else {
            continue;
        };
        let pid = name.split('-').next().and_then(|p| p.parse::<i32>().ok());
        if pid.is_none_or(alive) {
            continue;
        }
        if !run.clean && exact.is_none() {
            report.interrupted.push(name.to_owned());
            continue;
        }
        let stage = dir.join(name);
        let odd_stage = |m: fs::Metadata| m.file_type().is_symlink() || m.dev() != run.device;
        if fs::symlink_metadata(&stage).is_ok_and(odd_stage) {
            return Err(io::Error::other("unsafe stage"));
        }
        let item = stage.join("item");
        let Some(bytes) = if_present(fs::read(&intent_path).map(Some))? else {
            continue;
        };
        let mut intent: Intent = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if !valid_relative(&intent.original) {
            return Err(io::Error::other("unsafe original path"));
        }
        let present = existing(&item)?.is_some();
        let original = run.root.join(&intent.original);
        if let Some(h) = exact {
            if original != h.run || intent.backup_digest.as_ref() != Some(&h.digest) {
                continue;
            }
            report.interrupted.push(name.to_owned());
            if !run.clean {
                continue;
            }
            // Never resume a recursive deletion. Restore surviving bytes without
            // replacing a newer directory, or replay only the missing audit row.
            if let Some(m) = existing(&item)? {
                if (m.dev(), m.ino()) != (intent.device, intent.inode) || !m.is_dir() {
                    return Err(io::Error::other("staged cache identity changed"));
                }
                restore(
                    run,
                    &stage,
                    &intent_path,
                    &intent,
                    "interrupted-cache",
                    report,
                )?;
            } else {
                if intent.state == "deleting" {
                    crate::scratch_target::flush_audit(
                        &mut Some((run.log.clone(), intent.row)),
                        true,
                    )?;
                    // This is a historical ledger repair, not a new removal.
                }
                fs::remove_file(&intent_path)?;
                let _ = fs::remove_dir(&stage);
            }
            continue;
        }
        if !intent.media && intent.parent_identity.is_some() && !in_trash(run, &original) {
            return Err(io::Error::other("foreign Trash transaction"));
        }
        // An interrupted recursive removal may already have deleted children.
        // Keep the remaining payload and intent together for explicit recovery.
        if present && intent.state == "deleting" && !intent.media && intent.backup_digest.is_some()
        {
            report
                .deferred
                .push((original, "deferred:partial-handoff-recovery".into()));
            continue;
        }
        let cause = if present
            && intent.state == "deleting"
            && !intent.media
            && intent.backup_digest.is_none()
        {
            staged_ok(run, &item, &intent)?.err()
        } else {
            Some("interrupted-stage".into())
        };
        if intent.state == "deleting" && (!present || cause.is_none()) {
            (run.hooks.before_finish)(&original);
            finish(run, &stage, &intent_path, &mut intent, report)?;
        } else if present {
            let c = cause.unwrap_or_default();
            restore(run, &stage, &intent_path, &intent, &c, report)?;
        } else {
            if_present(fs::remove_file(&intent_path))?;
            let _ = fs::remove_dir(&stage);
        }
    }
    Ok(())
}

/// Recover interrupted stages, then apply `plan`.
pub fn apply(run: &Run, plan: &Plan) -> io::Result<Report> {
    let mut report = Report {
        timed_out: plan.timed_out,
        units: plan.units.clone(),
        unreadable_sources: plan.unreadable_sources.clone(),
        holder_pids: plan.holder_pids.clone(),
        ..Report::default()
    };
    for (path, reason) in &plan.kept {
        if !run.clean && reason.starts_with("deferred:") {
            report.deferred.push((path.clone(), reason.clone()));
        } else {
            *report.kept.entry(reason.clone()).or_default() += 1;
        }
    }
    if run.paths.is_empty() && !run.outputs {
        recover(run, &mut report, None)?;
    }
    if !run.clean {
        report.would_remove = plan.removals.clone();
        return Ok(report);
    }
    for path in &plan.removals {
        if Instant::now() >= run.deadline {
            if let Some(hint) = run
                .resume_hint
                .as_ref()
                .filter(|_| !plan.timed_out && run.scheduled.contains_key(path))
            {
                crate::preview::write_checkpoint(hint, &Some(path.clone()))?;
            }
            report.timed_out = true;
            break;
        }
        let meta = plan.metadata.get(path).copied();
        let mut u = match stage_unit(run, meta.as_ref(), path, &mut report) {
            Ok(Some(u)) => u,
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && in_trash(run, path) => {
                report
                    .deferred
                    .push((path.clone(), "deferred:incomplete".into()));
                continue;
            }
            Err(e) => return Err(e),
        };
        let (s, p, item) = (&u.stage, &u.intent_path, u.stage.join("item"));
        match staged_ok(run, &item, &u.intent).unwrap_or_else(|e| Err(format!("check-error:{e}"))) {
            Ok(_) if Instant::now() >= run.deadline => {
                report.timed_out = true;
                restore(run, s, p, &u.intent, "deadline", &mut report)?;
            }
            Ok(()) => {
                (run.hooks.before_finish)(path);
                finish(run, s, p, &mut u.intent, &mut report)?
            }
            Err(c) => restore(run, s, p, &u.intent, &c, &mut report)?,
        }
    }
    Ok(report)
}

pub fn sweep(run: &Run) -> io::Result<Report> {
    let mut report = apply(run, &plan(run)?)?;
    report.timed_out |= Instant::now() >= run.deadline;
    Ok(report)
}

/// `diskm scratch-sweep --expired`: sweep the registered Scratch root.
pub fn run(
    state: &Path,
    options: &crate::scratch_sweep::Options,
    root: &Path,
    device: u64,
    precondition: &mut Value,
) -> io::Result<(Value, bool, Vec<Value>)> {
    let deadline = Instant::now() + options.deadline;
    let (floor, backup) = crate::time_windows::cleanup_hours()?;
    let min_hours = options.min_hours.max(floor);
    *precondition = json!({"root":root,"min_hours":min_hours,"evidence_backup_hours":backup,"expired":!options.outputs,"outputs":options.outputs,"paths":options.paths});
    let release_build = options.build_hours == 0;
    let observed_now =
        epoch_ns(SystemTime::now()).ok_or_else(|| io::Error::other("invalid cleanup time"))?;
    if release_build {
        if options.paths.is_empty() || options.system_tmp {
            return Err(io::Error::other(
                "early build release needs exact Scratch paths",
            ));
        }
        precondition["operator_approval"] = json!("DELETION APPROVED");
    }
    let verified_backup = if let Some(backup) = &options.verified_backup {
        let [path] = options.paths.as_slice() else {
            return Err(io::Error::other("verified backup requires one build"));
        };
        if !release_build
            || !options.expired
            || options.outputs
            || crate::preview::check_path(root, path, device).is_some()
            || !path.starts_with(root.join("runs"))
            || path
                .strip_prefix(root)
                .is_ok_and(|rel| rel.components().count() != 4)
            || backup.starts_with(root)
            || backup.canonicalize()?.starts_with(root)
        {
            return Err(io::Error::other(
                "expected exact Scratch build and independent backup",
            ));
        }
        let bundle = scratch_lease::lookup_bundle_under_root(path, root)?;
        if bundle.lease.kind != BundleKind::Build
            || bundle.owner_process_state != OwnerProcessState::Exited
            || bundle.finish.is_none()
        {
            return Err(io::Error::other(
                "expected finished build with exited owner",
            ));
        }
        let digest = crate::build_backup::verify(path, backup)?;
        precondition["verified_backup"] =
            json!({"path":backup, "manifest_sha256":digest,"bundle_id":bundle.lease.bundle_id});
        Some((backup.clone(), digest))
    } else {
        None
    };
    let cutoff = observed_now.saturating_sub(i64::from(min_hours) * 3600 * 1_000_000_000);
    let mut run = Run {
        observed_now,
        backup_cutoff: (!release_build)
            .then(|| observed_now.saturating_sub(i64::from(backup) * 3600 * 1_000_000_000)),
        release_build,
        verified_backup,
        build_cutoff: if options.system_tmp {
            None
        } else if release_build {
            Some(observed_now)
        } else {
            Some(observed_now.saturating_sub(
                i64::from(options.build_hours.max(min_hours)) * 3600 * 1_000_000_000,
            ))
        },
        clean: options.clean,
        system_tmp: options.system_tmp,
        outputs: options.outputs,
        paths: options.paths.clone(),
        deadline,
        log: crate::scratch_target::deletion_log_path()?,
        holds: state.join("evidence-holds.json"),
        resume_hint: crate::scratch_sweep::scheduled_full(options)
            .then(|| state.join("scratch-resume.json")),
        ..Run::new(root, device, cutoff)
    };
    #[cfg(target_os = "macos")]
    if !run.system_tmp && std::env::var_os("DISKM_BACKGROUND").is_some() {
        let mount = root.to_owned();
        run.hooks.open = Box::new(move |paths, limit| {
            crate::scratch_file_transaction::open_on_mount(&mount, paths, limit)
        });
    }
    let mut interrupted = Report::default();
    if let Some(manifest) = &options.verified_handoff {
        if let [path] = run.paths.as_slice() {
            if crate::owner_handoff::cache_parent(path).as_deref() == Some(root) {
                let h = crate::owner_handoff::Handoff::load(manifest, path, root)?;
                recover(&run, &mut interrupted, Some(&h))?;
            }
        }
        if interrupted.interrupted.is_empty() {
            run.load_handoff(manifest)?;
        }
        if let Some(h) = &run.handoff {
            precondition["verified_handoff"] = json!({"run_key":h.run_key,"manifest_sha256":h.digest,"owner_clearance":h.owner_clearance,"manifest":manifest});
        }
    }
    let u = crate::scratch_target::measure_usage;
    let measure = || u(root, device);
    let before = options.clean.then(measure).transpose()?;
    let report = if !interrupted.interrupted.is_empty() {
        interrupted
    } else if options.verified_handoff.is_none() {
        run.scheduled_sweep()?
    } else {
        sweep(&run)?
    };
    let after = options.clean.then(measure).transpose()?;
    let delta = |(b, a)| i128::from(b) - i128::from(a);
    let freed = before.zip(after).map(delta);
    let ok = report.complete();
    let status = match (ok, report.timed_out) {
        (true, _) => "expired_sweep",
        (_, true) => "deadline",
        _ => "partial",
    };
    let (summary, units) = report.into_summary_and_units();
    let body = json!({"status": status, "clean": options.clean, "used_before_bytes": before,
        "used_after_bytes": after, "freed_bytes": freed, "report": summary});
    Ok((body, ok, units))
}

#[cfg(test)]
#[path = "../tests/unit/scratch_resume.rs"]
mod scratch_resume;
