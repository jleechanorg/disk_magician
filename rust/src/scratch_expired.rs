//! Hourly removal of Scratch folders whose newest content is past the floor.

use crate::scan::{created_epoch_nanos as born, time_epoch_nanos as epoch_ns};
use crate::scratch_file_transaction::rename_noreplace;
pub use crate::scratch_file_transaction::{
    open_paths, open_paths_any, open_paths_any_with, open_paths_any_with_timeout,
    open_pids_in_proc, run_capture,
};
use crate::scratch_lease::{self, BundleKind, LegacyLease, OwnerProcessState};
use crate::time_windows::GIT_REMOTE_PROBE_TIMEOUT;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::hash::{BuildHasher, BuildHasherDefault as Hashes, DefaultHasher};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use std::{collections::BTreeMap, fs, process::Command};

/// What one complete walk of a unit saw.
#[derive(Default)]
pub struct Observation {
    pub newest: i64,
    pub newest_file: i64,
    pub start: i64,  // wall clock when the walk began
    pub digest: u64, // every entry's path, inode, times and size; any change differs
    pub tally: crate::expired_report::Tally,
    pub complete: bool,
    pub gaps: Vec<String>,
    pub repos: Vec<PathBuf>,
    pub protected: bool,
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
    observe_mode(unit, device, deadline, cutoff, false)
}

fn observe_mode(
    unit: &Path,
    device: u64,
    deadline: Instant,
    cutoff: i64,
    home_clean: bool,
) -> Observation {
    let mut found = Observation {
        complete: true,
        start: epoch_ns(SystemTime::now()).unwrap_or(i64::MAX),
        ..Observation::default()
    };
    found.tally.cutoff = cutoff;
    if unit.to_str().is_none() {
        found
            .gaps
            .push(format!("{}: non-UTF-8 name", unit.display()));
    }
    match fs::symlink_metadata(unit) {
        Ok(info) => {
            (found.newest, found.digest) = (mtime(&info), sig(unit, &info));
            if info.is_dir() {
                walk(unit, device, deadline, &mut found, home_clean);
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

fn walk(dir: &Path, device: u64, deadline: Instant, found: &mut Observation, home_clean: bool) {
    if Instant::now() >= deadline {
        found.gaps.push(format!("{}: deadline", dir.display()));
        return;
    }
    let Ok(entries) = fs::read_dir(dir).inspect_err(|e| {
        if home_clean || !expected_denial(dir, e) {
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
        if home_clean
            && (info.uid() != unsafe { libc::geteuid() }
                || !(info.is_file() || info.is_dir())
                || (info.is_dir() && name.starts_with('.'))
                || protected_home_name(name))
        {
            found.protected = true;
        }
        match name {
            ".git" => {
                if info.is_dir() {
                    found.repos.push(path);
                }
                continue;
            }
            "HEAD" if !info.is_dir() => bare[0] = true,
            "objects" if info.is_dir() || info.is_symlink() => bare[1] = true,
            "refs" if info.is_dir() || info.is_symlink() => bare[2] = true,
            _ => {}
        }
        let changed = mtime(&info).max(nanos(info.ctime(), info.ctime_nsec()));
        found.newest = found.newest.max(changed);
        found.digest = found.digest.wrapping_add(sig(&path, &info));
        if info.is_dir() {
            found.newest_file = found.newest_file.max(born(&info).unwrap_or(0));
            walk(&path, device, deadline, found, home_clean);
        } else {
            found.newest_file = found.newest_file.max(changed);
            found.tally.add(&info);
        }
    }
    if bare == [true; 3] {
        found.repos.push(dir.to_path_buf());
    }
}

fn protected_home_name(name: &str) -> bool {
    matches!(name, ".git" | "MEMORY.md" | "memory")
        || name.starts_with(".env")
        || name.contains(".db")
        || name.contains(".sqlite")
}

fn git_cap(dir: &Path, args: &[&str], deadline: Instant) -> Option<(bool, String)> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.arg("--no-replace-objects")
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .current_dir(repo_root(dir));
    let (status, stdout, _) = run_capture(
        cmd.env("GIT_TERMINAL_PROMPT", "0"),
        None,
        GIT_REMOTE_PROBE_TIMEOUT.min(rem),
    )
    .ok()?;
    Some((
        status.success(),
        String::from_utf8_lossy(&stdout).trim().to_owned(),
    ))
}

/// Best-effort push of any unpushed commits inside `repos` before removing the
/// staged unit. Never aborts deletion on failure or missing/offline remotes.
fn best_effort_push(repos: &[PathBuf], original: &Path, deadline: Instant) {
    let raw = original
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unit");
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let clean = clean.replace("..", "-");
    let clean = clean.trim_matches(['.', '-']);
    let unit = if clean.is_empty() { "unit" } else { clean };
    for dir in repos {
        let Some((true, count)) = git_cap(
            dir,
            &["rev-list", "--count", "HEAD", "--not", "--remotes"],
            deadline,
        ) else {
            continue;
        };
        if count == "0" {
            continue;
        }
        let Some((true, remotes)) = git_cap(dir, &["remote"], deadline) else {
            continue;
        };
        let Some(remote) = remotes
            .lines()
            .find(|r| *r == "origin")
            .or_else(|| remotes.lines().find(|r| !r.is_empty()))
        else {
            continue;
        };
        let pushed = match git_cap(dir, &["symbolic-ref", "--short", "HEAD"], deadline) {
            Some((true, b)) if !b.is_empty() && b != "main" && b != "master" => {
                let refspec = format!("HEAD:refs/heads/{b}");
                git_cap(dir, &["push", "--no-verify", remote, &refspec], deadline)
                    .is_some_and(|(ok, _)| ok)
            }
            _ => false,
        };
        if !pushed {
            if let Some((true, sha)) = git_cap(dir, &["rev-parse", "--short", "HEAD"], deadline) {
                if !sha.is_empty() {
                    let refspec = format!("HEAD:refs/heads/diskm-archive/{unit}-{sha}");
                    let _ = git_cap(dir, &["push", "--no-verify", remote, &refspec], deadline);
                }
            }
        }
    }
}

/// A run is protected when its recorded owner may still be running,
/// whatever kind or completion state it records.
pub fn lease_protects(_kind: &BundleKind, owner: &OwnerProcessState) -> Option<&'static str> {
    match owner {
        OwnerProcessState::Live | OwnerProcessState::Unavailable => {
            Some("kept:live-or-unknown-owner")
        }
        _ => None,
    }
}

/// The lease verdict for the run recorded at `run` whose directory is now at
/// `actual` (the same path unless it is staged).
fn run_lease(root: &Path, run: &Path, actual: &Path) -> Option<&'static str> {
    match scratch_lease::lookup_bundle_at(run, root, (run != actual).then_some(actual)) {
        Ok(found) => lease_protects(&found.lease.kind, &found.owner_process_state),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match scratch_lease::legacy_lease(run, (run != actual).then_some(actual), true) {
                Ok(None | Some(LegacyLease::Build { owner_live: false })) => None,
                Ok(Some(_)) => Some("kept:live-or-unknown-owner"),
                Err(_) => Some("deferred:lease-unavailable"),
            }
        }
        Err(_) => Some("deferred:lease-unavailable"),
    }
}

/// Injection points for tests (lease, open, after_stage, crash, before_observe).
#[allow(clippy::type_complexity)]
pub struct Hooks {
    pub lease: Box<dyn Fn(&Path, &Path, &Path) -> Option<&'static str>>,
    pub open: Box<dyn Fn(&[&Path], Duration) -> io::Result<bool>>,
    pub after_stage: Box<dyn Fn(&Path, &Path)>,
    pub crash: Box<dyn Fn(&str) -> bool>,
    pub before_observe: Option<fn(&Path)>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            lease: Box::new(run_lease),
            open: Box::new(crate::scratch_file_transaction::open_paths_any_with_timeout),
            after_stage: Box::new(|_, _| {}),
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
    pub clean: bool,
    pub deadline: Instant,
    pub log: PathBuf,
    pub holds: PathBuf,
    pub hooks: Hooks,
    pub system_tmp: bool,
    pub owner_uid: Option<u32>,
    pub home_cache_candidates: Option<Vec<crate::home_godot_cache::Candidate>>,
    pub home_clean: bool,
}

impl Run {
    pub fn new(root: &Path, device: u64, cutoff: i64) -> Self {
        Self {
            root: root.to_path_buf(),
            paths: Vec::new(),
            device,
            cutoff,
            clean: false,
            deadline: Instant::now() + crate::time_windows::EXPIRED_SWEEP_DEADLINE,
            log: PathBuf::new(),
            holds: PathBuf::new(),
            hooks: Hooks::default(),
            system_tmp: false,
            owner_uid: None,
            home_cache_candidates: None,
            home_clean: false,
        }
    }

    fn validate_home(&self, original: &Path, observed: &Path) -> Result<(), &'static str> {
        if self.home_clean {
            let reason = "kept:home-target-identity";
            validate_explicit_home_target(&self.root, self.device, original).map_err(|_| reason)?;
            let m = fs::symlink_metadata(observed).map_err(|_| reason)?;
            return (m.dev() == self.device && m.uid() == uid(self) && m.is_dir())
                .then_some(())
                .ok_or(reason);
        }
        if self.home_cache_candidates.is_none() {
            return Ok(());
        }
        let candidate = home_candidate(self, original).ok_or("kept:home-cache-parent-identity")?;
        crate::home_godot_cache::validate(
            candidate,
            &self.root,
            self.device,
            observed,
            self.deadline,
        )
    }
}

// Authority: operator request for explicit scratch-paper cleanup and AGENTS.md:55-63.
pub(crate) fn validate_explicit_home_target(
    home: &Path,
    device: u64,
    target: &Path,
) -> io::Result<()> {
    let invalid = || io::Error::other("invalid home-clean target");
    let owner = unsafe { libc::geteuid() };
    if home.parent().is_none()
        || !home.is_absolute()
        || home == target
        || fs::canonicalize(home)? != home
        || fs::metadata(home)?.uid() != owner
    {
        return Err(invalid());
    }
    let mut ancestor = home.to_path_buf();
    let relative = target.strip_prefix(home).map_err(|_| invalid())?;
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(invalid());
        };
        let name = part.to_str().ok_or_else(invalid)?;
        if name.chars().any(char::is_control)
            || name.starts_with('.')
            || protected_home_name(name)
            || existing(&ancestor.join(".git"))?.is_some()
            || ["HEAD", "objects", "refs"]
                .iter()
                .all(|n| ancestor.join(n).exists())
        {
            return Err(invalid());
        }
        ancestor.push(part);
        let Some(m) = existing(&ancestor)? else {
            if ancestor == target {
                break;
            }
            return Err(invalid());
        };
        if !m.is_dir() || m.dev() != device || m.uid() != owner {
            return Err(invalid());
        }
    }
    Ok(())
}

fn home_restore_parent_matches(run: &Run, original: &Path, identity: Option<(u64, u64)>) -> bool {
    if !run.home_clean && run.home_cache_candidates.is_none() {
        return true;
    }
    if run.home_clean && validate_explicit_home_target(&run.root, run.device, original).is_err() {
        return false;
    }
    if !run.home_clean && crate::home_godot_cache::wyrm_root(original, &run.root).is_none() {
        return false;
    }
    let Some(parent) = original.parent() else {
        return false;
    };
    let Some(meta) = fs::symlink_metadata(parent).ok() else {
        return false;
    };
    let current = (meta.dev(), meta.ino());
    meta.is_dir()
        && !meta.file_type().is_symlink()
        && meta.uid() == uid(run)
        && meta.dev() == run.device
        && fs::canonicalize(parent).ok().as_deref() == Some(parent)
        && identity.map_or_else(
            || home_candidate(run, original).is_some(),
            |id| id == current,
        )
}

fn probe_open(run: &Run, paths: &[&Path]) -> io::Result<bool> {
    let remaining = run.deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "sweep deadline"));
    }
    (run.hooks.open)(
        paths,
        crate::time_windows::OPEN_FILE_PROBE_TIMEOUT.min(remaining),
    )
}

#[derive(Default)]
pub struct Plan {
    pub removals: Vec<PathBuf>,
    pub metadata: BTreeMap<PathBuf, u64>, // digest as planned; any later change defers
    pub kept: Vec<(PathBuf, String)>,
    pub timed_out: bool,
    pub units: Vec<Value>,
    pub unreadable_sources: Vec<String>,
}

fn read_holds(path: &Path) -> io::Result<Vec<PathBuf>> {
    if existing(path)?.is_none() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(path)?;
    let m: BTreeMap<PathBuf, String> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    Ok(m.into_keys().collect())
}

fn sorted_children(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut c = Vec::new();
    for entry in fs::read_dir(dir)? {
        match entry {
            Ok(entry) => c.push(entry.path()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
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

/// Candidates under the Scratch root: hidden entries, stages of this job, and
/// unreadable macOS APFS volume metadata directories at the root are skipped.
/// `runs/<date>/<repo>/<run>` descends to run level. Registered containers
/// descend to their configured child candidates.
fn candidates(run: &Run) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    if run.home_clean {
        return Ok((run.paths.clone(), Vec::new()));
    }
    if let Some(entries) = &run.home_cache_candidates {
        return Ok((
            entries
                .iter()
                .filter(|c| crate::home_godot_cache::present(c, &run.root))
                .map(|c| c.path.clone())
                .collect(),
            Vec::new(),
        ));
    }
    let mut acc = Vec::new();
    let mut incomplete_containers = Vec::new();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let containers = if run.system_tmp {
        Vec::new()
    } else {
        candidate_containers(&home, &run.root)?
    };
    for path in sorted_children(&run.root)? {
        let name = path.file_name().unwrap_or_default();
        if run.system_tmp {
            if tmp_keep(&path, uid(run), run.device)? {
                acc.push(path);
            }
            continue;
        }
        if name == STAGES
            || name.as_encoded_bytes().starts_with(b".")
            || crate::scan::is_unreadable_macos_volume_metadata(&path, name)
        {
            continue;
        }
        let Some(meta) = existing(&path)? else {
            continue;
        };
        if name == "runs" && meta.is_dir() {
            descend_runs(&path, 3, &mut acc)?;
        } else if meta.is_dir() && containers.contains(&path) {
            descend_registered(&path, &containers, &mut acc, &mut incomplete_containers)?;
        } else {
            acc.push(path);
        }
    }
    Ok((acc, incomplete_containers))
}

fn candidate_containers(home: &Path, root: &Path) -> io::Result<Vec<PathBuf>> {
    let config = crate::volume_config::configuration(home)?;
    let mut containers: Vec<PathBuf> = DEFAULT_CANDIDATE_CONTAINERS
        .iter()
        .map(|path| root.join(path))
        .collect();
    let Some(entries_value) = config.get("scratch_expired_candidate_containers") else {
        return Ok(containers);
    };
    let entries = entries_value
        .as_array()
        .ok_or_else(|| io::Error::other("scratch_expired_candidate_containers must be an array"))?;
    for entry in entries {
        let path = entry.as_str().ok_or_else(|| {
            io::Error::other("Scratch candidate container entries must be non-empty paths")
        })?;
        let relative = Path::new(path);
        if path.is_empty()
            || relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(io::Error::other("unsafe Scratch candidate container path"));
        }
        containers.push(root.join(relative));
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

/// Descend registered containers without adding them as candidates. Nested
/// registered containers start their own depth, such as evidence/worldai2d.
fn descend_registered(
    dir: &Path,
    containers: &[PathBuf],
    acc: &mut Vec<PathBuf>,
    incomplete: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let children = match sorted_children(dir) {
        Ok(children) => children,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            incomplete.push(dir.to_path_buf());
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    for path in children {
        if path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."))
        {
            continue;
        }
        let Some(meta) = existing(&path)? else {
            continue;
        };
        if meta.is_dir() && containers.contains(&path) {
            descend_registered(&path, containers, acc, incomplete)?;
        } else {
            acc.push(path);
        }
    }
    Ok(())
}

fn descend_runs(dir: &Path, remaining: u32, acc: &mut Vec<PathBuf>) -> io::Result<()> {
    let children = match sorted_children(dir) {
        Ok(children) => children,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            acc.push(dir.to_path_buf());
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    for path in children {
        if path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
        {
            continue;
        }
        let Some(metadata) = existing(&path)? else {
            continue;
        };
        if remaining > 1 && metadata.is_dir() {
            descend_runs(&path, remaining - 1, acc)?;
        } else {
            acc.push(path);
        }
    }
    Ok(())
}

fn repo_root(git_dir: &Path) -> &Path {
    match git_dir.file_name() {
        Some(name) if name == ".git" => git_dir.parent().unwrap_or(git_dir),
        _ => git_dir,
    }
}

/// The lease verdict for a run directory (`runs/<date>/<repo>/<run>`) recorded
/// at `original` and currently at `actual`; other paths have no lease.
fn lease_of(run: &Run, original: &Path, actual: &Path) -> Option<&'static str> {
    if run.home_clean {
        return match scratch_lease::overlaps_managed_path(original) {
            Ok(true) => Some("managed-lease"),
            Err(_) => Some("deferred:lease-unavailable"),
            Ok(false) => None,
        };
    }
    let rel = original.strip_prefix(&run.root).ok()?;
    let is_run = rel.components().count() == 4 && rel.starts_with("runs");
    let is_tmp = run.system_tmp
        && rel
            .to_str()
            .is_some_and(|n| !n.contains('/') && n.starts_with("diskm-temp-"));
    let Ok(info) = fs::symlink_metadata(actual) else {
        return (is_run || is_tmp).then_some("deferred:lease-unavailable");
    };
    ((is_run && info.is_dir()) || (is_tmp && info.is_file()))
        .then(|| (run.hooks.lease)(&run.root, original, actual))
        .flatten()
}

/// Why `path` cannot be removed whole: `(reason, own)` where `own` means the
/// path itself is an indivisible protected subtree, not just a descendant.
/// `full` adds the checks that matter only when removal is on the table.
fn protection(
    run: &Run,
    holds: &[PathBuf],
    path: &Path,
    full: bool,
) -> io::Result<Option<(String, bool)>> {
    let mut below = None;
    for held in holds {
        if path.starts_with(held) {
            return Ok(Some(("pr-evidence".into(), true)));
        }
        if full && held.starts_with(path) {
            below = Some(("pr-evidence".to_owned(), false));
        }
    }
    if let Some(reason) = lease_of(run, path, path) {
        return Ok(Some((reason.into(), true)));
    }

    Ok(below)
}

/// Judge one candidate whole: removed when stale, complete and free of
/// protected content; otherwise kept whole. Active workspaces are never
/// descended into.
fn judge(
    run: &Run,
    holds: &[PathBuf],
    plan: &mut Plan,
    path: PathBuf,
    obs: Observation,
) -> io::Result<()> {
    if existing(&path)?.is_none() {
        plan.kept.push((path, "deferred:vanished".into()));
        return Ok(());
    }
    let (t, m) = (&obs.tally, obs.newest.max(obs.newest_file)); // age: file mtime
    let stale =
        obs.complete && m < obs.start && [m, t.content][usize::from(t.files[0] > 0)] < run.cutoff;
    let held = protection(run, holds, &path, stale)?.or_else(|| {
        (run.home_clean && (obs.protected || !obs.repos.is_empty()))
            .then(|| ("home-protected-content".into(), true))
    });
    if stale && held.is_none() {
        if let Err(reason) = run.validate_home(&path, &path) {
            plan.kept.push((path, reason.into()));
            return Ok(());
        }
    }
    let reason = match held {
        Some((reason, true)) => format!("kept:protected-subtree:{reason}"),
        Some((reason, false)) => format!("kept:protected-descendant:{reason}"),
        None if !obs.complete => "deferred:incomplete".into(),
        None if !stale => "kept:fresh".into(),
        None => match (!run.clean).then(|| probe_open(run, &[&path])) {
            Some(Ok(true)) => "deferred:open-file".into(),
            Some(Err(error)) => format!("deferred:probe-error:{error}"),
            _ => {
                plan.metadata.insert(path.clone(), obs.digest);
                plan.removals.push(path);
                return Ok(());
            }
        },
    };
    plan.kept.push((path, reason));
    Ok(())
}

/// Judge every candidate under the Scratch root. Nothing is changed.
pub fn plan(run: &Run) -> io::Result<Plan> {
    let (mut found, incomplete_containers) = candidates(run)?;
    if !run.paths.is_empty() {
        if run.paths.iter().any(|path| {
            !found.contains(path)
                || (!run.system_tmp
                    && !run.home_clean
                    && run.home_cache_candidates.is_none()
                    && (!path.is_dir()
                        || crate::preview::check_path(&run.root, path, run.device).is_some()))
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an exact expired Scratch candidate",
            ));
        }
        found.retain(|path| run.paths.contains(path));
    }
    let (device, cutoff, before_observe, home_clean) = (
        run.device,
        run.cutoff,
        run.hooks.before_observe,
        run.home_clean,
    );
    let now = Instant::now();
    let remaining = run.deadline.saturating_duration_since(now);
    let observe_deadline = if remaining > Duration::from_secs(10) {
        let evict_reserve = (remaining / 4).clamp(Duration::from_secs(5), Duration::from_secs(120));
        now + remaining.saturating_sub(evict_reserve)
    } else {
        run.deadline
    };
    let observed = crate::scan::parallel(&found, None, |path| {
        if let Some(hook) = before_observe {
            hook(path);
        }
        observe_mode(path, device, observe_deadline, cutoff, home_clean)
    });
    let observe_timed_out = Instant::now() >= observe_deadline;
    let holds = read_holds(&run.holds)?;
    let mut unreadable_sources = Vec::new();
    let mut plan = Plan::default();
    let mut removal_bytes = BTreeMap::new();
    for path in incomplete_containers {
        plan.kept.push((path.clone(), "deferred:incomplete".into()));
        plan.units.push(json!({
            "path": path.to_string_lossy(),
            "disposition": "deferred:incomplete",
            "gaps": ["registered container could not be enumerated"]
        }));
    }
    for (path, seen) in found.into_iter().zip(observed) {
        unreadable_sources.extend(
            seen.gaps
                .iter()
                .take(3.min(10 - unreadable_sources.len()))
                .cloned(),
        );
        let (t, removals) = (&seen.tally, plan.removals.len());
        let bytes = t.bytes[0];
        let mut unit = json!({"path": path.to_string_lossy(), "newest_content_ns": t.content,
            "newest_metadata_ns": seen.newest.max(seen.newest_file), "files": t.files[0],
            "old_files": t.files[1], "bytes": bytes, "old_bytes": t.bytes[1],
            "gaps": seen.gaps.iter().take(3).collect::<Vec<_>>()});
        if Instant::now() >= run.deadline {
            plan.kept.push((path, "deferred:incomplete".into()));
        } else {
            judge(run, &holds, &mut plan, path, seen)?;
        }
        let eligible = plan.removals.len() > removals;
        if eligible {
            if let Some(removed_path) = plan.removals.last() {
                removal_bytes.insert(removed_path.clone(), bytes);
            }
        }
        unit["eligible_bytes"] = json!(unit["bytes"].as_u64().filter(|_| eligible).unwrap_or(0));
        let why = match plan.kept.last() {
            Some((_, why)) if !eligible => why.as_str(),
            _ => "eligible",
        };
        unit["unreadable_sources"] = json!(Option::<&Vec<String>>::None);
        unit["disposition"] = json!(why);
        plan.units.push(unit);
    }
    plan.removals
        .sort_by(|a, b| removal_bytes[b].cmp(&removal_bytes[a]));
    (plan.timed_out, plan.unreadable_sources) = (
        observe_timed_out || Instant::now() >= run.deadline,
        unreadable_sources,
    );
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
        let def: Vec<_> = self
            .deferred
            .iter()
            .map(|(p, w)| json!([t(p), w]))
            .collect();
        let int: Vec<_> = self.interrupted.iter().map(|r| json!(r)).collect();
        json!({"removed": cap("removed", rem), "would_remove": cap("would_remove", wr),
            "deferred": cap("deferred", def), "interrupted": cap("interrupted", int),
            "units": cap("units", self.units.clone()), "kept": self.kept, "timed_out": self.timed_out,
            "totals": crate::expired_report::totals(&self.units), "truncated": truncated,
            "unreadable_sources": self.unreadable_sources})
    }

    pub fn complete(&self) -> bool {
        !self.timed_out
            && !self.kept.keys().any(|k| incomplete_reason(k))
            && !self.deferred.iter().any(|(_, r)| incomplete_reason(r))
    }
}

fn incomplete_reason(r: &str) -> bool {
    let a = ["incomplete", "probe-error:", "check-error:"];
    let b = ["lease-unavailable", "restore-blocked"];
    a.iter().chain(&b).any(|s| r.contains(s))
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
    let kids = if info.is_dir() {
        sorted_children(path).unwrap_or_default()
    } else {
        Vec::new()
    };
    info.blocks() * 512 + kids.iter().map(|c| allocated(c)).sum::<u64>()
}

fn make_writable(path: &Path) -> io::Result<()> {
    let Some(info) = existing(path)? else {
        return Ok(());
    };
    if info.is_dir() {
        match fs::set_permissions(path, fs::Permissions::from_mode(0o700)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        }
        let children = match sorted_children(path) {
            Ok(children) => children,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for child in children {
            make_writable(&child)?;
        }
    }
    Ok(())
}

/// The staged-tree verdict.
enum Verdict {
    Pass(Vec<PathBuf>),
    Fail(String),
}

fn staged_ok(run: &Run, item: &Path, intent: &Intent) -> io::Result<Verdict> {
    use Verdict::Fail;
    let original = run.root.join(&intent.original);
    let seen = match staged_observation(run, item, &original, intent, None)? {
        Ok(seen) => seen,
        Err(reason) => return Ok(Fail(reason)),
    };
    match probe_open(run, &[item, &original]) {
        Ok(false) => {}
        Ok(true) => return Ok(Fail("open-file".into())),
        Err(error) => return Ok(Fail(format!("probe-error:{error}"))),
    }
    // The open-file probe may take most of the run budget. Rewalk afterwards:
    // a file created and closed while lsof ran must not be judged from stale
    // pre-probe evidence.
    if let Err(reason) = run.validate_home(&original, item) {
        let detail = reason.split_once(':').map_or(reason, |(_, s)| s);
        return Ok(Fail(detail.into()));
    }
    let after = match staged_observation(run, item, &original, intent, Some(seen.digest))? {
        Ok(seen) => seen,
        Err(reason) => return Ok(Fail(reason)),
    };
    Ok(Verdict::Pass(after.repos))
}

fn staged_observation(
    run: &Run,
    item: &Path,
    original: &Path,
    intent: &Intent,
    expected_digest: Option<u64>,
) -> io::Result<Result<Observation, String>> {
    let info = fs::symlink_metadata(item)?;
    if (info.dev(), info.ino()) != (intent.device, intent.inode) {
        return Ok(Err("identity".into()));
    }
    let seen = observe_mode(item, run.device, run.deadline, run.cutoff, run.home_clean);
    if !seen.complete {
        return Ok(Err(format!(
            "incomplete:{}",
            seen.gaps.first().map_or("", String::as_str)
        )));
    }
    if run.home_clean && (seen.protected || !seen.repos.is_empty()) {
        return Ok(Err("protected-home-content".into()));
    }
    let staged = i64::from(intent.state == "staged"); // a staged file's ctime is its rename
    if expected_digest.is_some_and(|digest| digest != seen.digest) {
        return Ok(Err("changed-during-probe".into()));
    }
    if seen.newest_file.max(seen.newest * staged) > intent.newest {
        return Ok(Err("fresh-content".into()));
    }
    let holds = read_holds(&run.holds)?;
    if holds
        .iter()
        .any(|h| original.starts_with(h) || h.starts_with(original))
    {
        return Ok(Err("hold".into()));
    }
    if let Some(reason) = lease_of(run, original, item) {
        let short = reason.split_once(':').map_or(reason, |(_, s)| s);
        return Ok(Err(format!("lease-{short}")));
    }

    Ok(Ok(seen))
}

/// Metadata of `path`, or `None` only when it is truly absent.
fn existing(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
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
        if i.state != "deleting" {
            i.bytes = allocated(&item);
            let timestamp = crate::job_receipt::timestamp(std::time::SystemTime::now())?;
            let path = run.root.join(&i.original).to_string_lossy().into_owned();
            let path = path
                .replace('\t', "\\t")
                .replace('\r', "\\r")
                .replace('\n', "\\n");
            let nonce = s.file_name().unwrap_or_default().to_string_lossy();
            i.row = format!(
                "{timestamp}\tdiskm-expired\tremove\t{}\t{path}\t{nonce}\n",
                i.bytes.div_ceil(1024)
            );
            i.state = "deleting".into();
            write_intent(ip, i)?;
        }
        let gone = if info.is_dir() {
            make_writable(&item).and_then(|()| fs::remove_dir_all(&item))
        } else {
            fs::remove_file(&item)
        };
        match gone {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return restore(run, s, ip, i, "permission-denied", r);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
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
    if !home_restore_parent_matches(run, &original, i.parent_identity) {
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

fn home_candidate<'a>(
    run: &'a Run,
    original: &Path,
) -> Option<&'a crate::home_godot_cache::Candidate> {
    let candidate = run
        .home_cache_candidates
        .as_ref()?
        .iter()
        .find(|c| c.path == original)?;
    let parent = original.parent()?;
    let meta = fs::symlink_metadata(parent).ok()?;
    (meta.is_dir()
        && meta.uid() == uid(run)
        && meta.dev() == run.device
        && fs::canonicalize(parent).ok().as_deref() == Some(parent))
    .then_some(candidate)
}

/// A unit renamed into its stage, awaiting the staged-tree check.
struct Staged {
    stage: PathBuf,
    intent_path: PathBuf,
    intent: Intent,
}

fn stage_unit(
    run: &Run,
    plan: &Plan,
    path: &Path,
    report: &mut Report,
) -> io::Result<Option<Staged>> {
    let seen = observe_mode(path, run.device, run.deadline, run.cutoff, run.home_clean);
    let holds = read_holds(&run.holds)?;
    let stale = seen.complete && plan.metadata.get(path) == Some(&seen.digest);
    let prot = protection(run, &holds, path, true)?;
    let gone = || existing(path).map(|found| found.is_none());
    if let Some(why) = match prot.as_ref().map(|(r, _)| r.as_str()) {
        Some(_) if gone()? => Some("deferred:vanished".into()),
        Some(r) if incomplete_reason(r) => Some(format!("deferred:{r}")),
        Some(_) => Some("deferred:changed".into()),
        None if !seen.complete && gone()? => Some("deferred:vanished".into()),
        None if !seen.complete => Some("deferred:incomplete".into()),
        None if !stale => Some("deferred:changed".into()),
        None => match probe_open(run, &[path]) {
            Ok(true) => Some("deferred:open-file".into()),
            Err(e) => Some(format!("deferred:probe-error:{e}")),
            Ok(false) => None,
        },
    } {
        report.deferred.push((path.to_path_buf(), why));
        return Ok(None);
    }
    if let Err(reason) = run.validate_home(path, path) {
        report.deferred.push((path.to_path_buf(), reason.into()));
        return Ok(None);
    }
    let Some(info) = existing(path)? else {
        report
            .deferred
            .push((path.to_path_buf(), "deferred:vanished".into()));
        return Ok(None);
    };
    let (pid, now) = (std::process::id(), epoch_ns(SystemTime::now()).unwrap_or(0));
    let name = format!("{pid}-{now}");
    let dir = safe_stages(run, true)?.ok_or_else(|| io::Error::other("missing staging root"))?;
    let (stage, intent_path) = (dir.join(&name), dir.join(format!("{name}.intent")));
    fs::create_dir(&stage)?;
    let original = path
        .strip_prefix(&run.root)
        .map_err(io::Error::other)?
        .to_path_buf();
    let mut intent = Intent {
        state: "staged".into(),
        original,
        device: info.dev(),
        inode: info.ino(),
        parent_identity: if run.home_clean || run.home_cache_candidates.is_some() {
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::other("missing cache parent"))?;
            let meta = fs::symlink_metadata(parent)?;
            Some((meta.dev(), meta.ino()))
        } else {
            None
        },
        newest: seen.newest,
        bytes: 0,
        row: String::new(),
    };
    write_intent(&intent_path, &intent)?;
    let item = stage.join("item");
    let unheld = (run.home_cache_candidates.is_none() && !run.home_clean)
        || protection(run, &read_holds(&run.holds)?, path, true)?.is_none();
    let ok = unheld
        && (info.is_dir()
            || fs::symlink_metadata(path).is_ok_and(|m| sig(path, &m) == seen.digest));
    let moved = ok.then(|| fs::rename(path, &item));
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
            report
                .deferred
                .push((path.to_path_buf(), "deferred:vanished".into()));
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
    let dir = run.root.join(if run.home_clean {
        ".diskm-home-clean-expired"
    } else if run.home_cache_candidates.is_some() {
        ".diskm-home-godot-expired"
    } else {
        s.as_deref().unwrap_or(STAGES)
    });
    if create {
        let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
    }
    let Some(m) = existing(&dir)? else {
        return Ok(None);
    };
    let bad = (run.home_clean || run.system_tmp || run.home_cache_candidates.is_some())
        && (m.uid() != uid(run) || m.mode() & 0o077 != 0);
    if m.file_type().is_symlink() || !m.is_dir() || m.dev() != run.device || bad {
        return Err(io::Error::other("unsafe staging root"));
    }
    Ok(Some(dir))
}

/// Recover stages of dead processes (dry run only lists them).
fn recover(run: &Run, report: &mut Report) -> io::Result<()> {
    let Some(dir) = safe_stages(run, false)? else {
        return Ok(());
    };
    let intents = match sorted_children(&dir) {
        Ok(children) => children,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for intent_path in intents {
        let f = intent_path.file_name().and_then(|n| n.to_str());
        let Some(name) = f.and_then(|n| n.strip_suffix(".intent")) else {
            continue;
        };
        let pid = name.split('-').next().and_then(|p| p.parse::<i32>().ok());
        if pid.is_none_or(alive) {
            continue;
        }
        if !run.clean && !run.home_clean {
            report.interrupted.push(name.to_owned());
            continue;
        }
        let stage = dir.join(name);
        let odd_stage = |m: fs::Metadata| m.file_type().is_symlink() || m.dev() != run.device;
        if fs::symlink_metadata(&stage).is_ok_and(odd_stage) {
            return Err(io::Error::other("unsafe stage"));
        }
        let item = stage.join("item");
        let bytes = match fs::read(&intent_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut intent: Intent = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let odd = |c: Component| !matches!(c, Component::Normal(_));
        if intent.original.as_os_str().is_empty() || intent.original.components().any(odd) {
            return Err(io::Error::other("unsafe original path"));
        }
        if run.home_clean {
            let original = run.root.join(&intent.original);
            if !run.paths.contains(&original) {
                continue;
            }
            report.interrupted.push(name.to_owned());
            if !run.clean {
                continue;
            }
            if !home_restore_parent_matches(run, &original, intent.parent_identity)
                || existing(&item)?.is_some_and(|m| {
                    !m.is_dir() || (m.dev(), m.ino()) != (intent.device, intent.inode)
                })
            {
                return Err(io::Error::other("home stage identity changed"));
            }
        }
        let present = existing(&item)?.is_some();
        if run.home_cache_candidates.is_some() {
            let original = run.root.join(&intent.original);
            if present && home_candidate(run, &original).is_none() {
                restore(run, &stage, &intent_path, &intent, "unenrolled", report)?;
                continue;
            }
        }
        let cause = if present && intent.state == "deleting" {
            match staged_ok(run, &item, &intent)? {
                Verdict::Pass(_) => None,
                Verdict::Fail(c) => Some(c),
            }
        } else {
            Some("interrupted-stage".into())
        };
        if intent.state == "deleting" && (!present || cause.is_none()) {
            finish(run, &stage, &intent_path, &mut intent, report)?;
        } else if present {
            let c = cause.unwrap_or_default();
            restore(run, &stage, &intent_path, &intent, &c, report)?;
        } else {
            if let Err(error) = fs::remove_file(&intent_path) {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
            }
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
        ..Report::default()
    };
    for (path, reason) in &plan.kept {
        if !run.clean && reason.starts_with("deferred:") {
            report.deferred.push((path.clone(), reason.clone()));
        } else {
            *report.kept.entry(reason.clone()).or_default() += 1;
        }
    }
    if run.paths.is_empty() || run.home_cache_candidates.is_some() {
        recover(run, &mut report)?;
    }
    if !run.clean {
        report.would_remove = plan.removals.clone();
        return Ok(report);
    }
    for path in &plan.removals {
        if Instant::now() >= run.deadline {
            report.timed_out = true;
            break;
        }
        let Some(mut u) = stage_unit(run, plan, path, &mut report)? else {
            continue;
        };
        let (s, p, item) = (&u.stage, &u.intent_path, u.stage.join("item"));
        match staged_ok(run, &item, &u.intent)
            .unwrap_or_else(|e| Verdict::Fail(format!("check-error:{e}")))
        {
            Verdict::Pass(_) if Instant::now() >= run.deadline => {
                report.timed_out = true;
                restore(run, s, p, &u.intent, "deadline", &mut report)?;
            }
            Verdict::Pass(repos) => {
                if run.home_cache_candidates.is_none() && !run.home_clean {
                    best_effort_push(&repos, &u.intent.original, run.deadline);
                }
                finish(run, s, p, &mut u.intent, &mut report)?;
            }
            Verdict::Fail(c) => restore(run, s, p, &u.intent, &c, &mut report)?,
        }
    }
    Ok(report)
}

pub fn sweep(run: &Run) -> io::Result<Report> {
    if run.home_clean {
        let mut recovery = Report::default();
        recover(run, &mut recovery)?;
        if !recovery.interrupted.is_empty() {
            return Ok(recovery);
        }
        if !run.paths.first().is_some_and(|p| p.is_dir()) {
            return Err(io::Error::other("missing home target"));
        }
    }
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
) -> io::Result<(Value, bool)> {
    let deadline = Instant::now() + options.deadline;
    *precondition =
        json!({"root":root,"min_hours":options.min_hours,"expired":true,"paths":options.paths});
    let cutoff = crate::preview::current_cutoff(options.min_hours)? * 1_000_000_000;
    let run = Run {
        clean: options.clean,
        system_tmp: options.system_tmp,
        home_clean: options.home_clean,
        home_cache_candidates: options
            .home_godot_cache
            .then(|| crate::home_godot_cache::candidates(root))
            .transpose()?,
        paths: options.paths.clone(),
        deadline,
        log: crate::scratch_target::deletion_log_path()?,
        holds: state.join("evidence-holds.json"),
        ..Run::new(root, device, cutoff)
    };
    let u = crate::scratch_target::measure_usage;
    let measure = || {
        if options.home_clean || options.home_godot_cache {
            crate::status::read_capacity(root).map(|c| c.used_bytes)
        } else {
            u(root, device)
        }
    };
    let before = options.clean.then(measure).transpose()?;
    let report = sweep(&run)?;
    let after = options.clean.then(measure).transpose()?;
    let freed = before
        .zip(after)
        .map(|(b, a)| i128::from(b) - i128::from(a));
    let ok = report.complete();
    let status = if ok {
        "expired_sweep"
    } else if report.timed_out {
        "deadline"
    } else {
        "partial"
    };
    let body = json!({"status": status, "clean": options.clean, "used_before_bytes": before,
        "used_after_bytes": after, "freed_bytes": freed, "report": report.summary()});
    Ok((body, ok))
}
