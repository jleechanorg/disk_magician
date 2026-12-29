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
    owner: Option<u32>,
    trash_dirs: std::collections::HashSet<u64>,
    protected_data: bool,
    rust_object_collision: bool,
    pub newest: i64,
    pub newest_file: i64,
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
        if !found.protected_data {
            // A rustc codegen object can collide with a `.db` extension name.
            // Only explicit build release distinguishes verified Mach-O objects.
            let object = found.owner.is_none()
                && info.is_file()
                && !name.starts_with('.')
                && name.ends_with(".rcgu.o")
                && crate::session_prune::has_db_ext(&name.to_ascii_lowercase())
                && mach_object(&path);
            found.rust_object_collision |= object;
            let path = PathBuf::from(path.as_os_str().to_ascii_lowercase());
            let mut stores = crate::session_prune::STORES.iter();
            found.protected_data = (protected_data(name) && !object)
                || (found.owner.is_none() && name.eq_ignore_ascii_case(".git"))
                || stores.any(|s| path.ends_with(s))
                || path.ends_with(".codex/log")
                || path.ends_with(".gemini/antigravity-cli/conversations");
        }
        if let Some(uid) = found.owner {
            if uid != info.uid() {
                g.push(format!("{}: foreign owner", path.display()));
                continue;
            }
            if info.is_dir() {
                found.trash_dirs.insert(info.ino());
            }
        } else if name == ".git" {
            if info.is_dir() {
                found.repos.push(path);
            }
            continue;
        }
        let directory = info.is_dir() || info.is_symlink();
        bare[0] |= name.eq_ignore_ascii_case("HEAD") && !info.is_dir();
        bare[1] |= name.eq_ignore_ascii_case("objects") && directory;
        bare[2] |= name.eq_ignore_ascii_case("refs") && directory;
        let changed = mtime(&info).max(nanos(info.ctime(), info.ctime_nsec()));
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

fn git_cap(dir: &Path, args: &[&str], deadline: Instant) -> Option<(bool, String)> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return None;
    }
    let parent = dir.parent().unwrap_or(dir);
    let cwd = if dir.ends_with(".git") { parent } else { dir };
    let mut cmd = Command::new("git");
    cmd.arg("--no-replace-objects")
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .current_dir(cwd);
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

/// Push any unpushed commits inside `repos` before removing the staged unit.
/// Returns `false` if any repo with unpushed commits has no remote or fails to
/// push (or its commit state cannot be verified), blocking deletion.
fn require_archive_push(repos: &[PathBuf], original: &Path, deadline: Instant) -> bool {
    let leaf = original.file_name().unwrap_or_default();
    let name = leaf.to_str().unwrap_or("unit");
    let invalid = |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-');
    let clean = name.replace(invalid, "-").replace("..", "-");
    let clean = clean.trim_matches(['.', '-']);
    let unit = if clean.is_empty() { "unit" } else { clean };
    for dir in repos {
        let pending = ["rev-list", "--count", "HEAD", "--not", "--remotes"];
        match git_cap(dir, &pending, deadline) {
            Some((true, n)) if n == "0" => continue,
            Some((true, _)) => {}
            _ => match git_cap(dir, &["rev-list", "--all", "--count"], deadline) {
                Some((true, n)) if n == "0" => continue,
                _ => return false,
            },
        }
        let Some((true, remotes)) = git_cap(dir, &["remote"], deadline) else {
            return false;
        };
        let origin = remotes.lines().find(|r| *r == "origin");
        let Some(remote) = origin.or_else(|| remotes.lines().find(|r| !r.is_empty())) else {
            return false;
        };
        let mut pushed = match git_cap(dir, &["symbolic-ref", "--short", "HEAD"], deadline) {
            Some((true, b)) if !b.is_empty() && b != "main" && b != "master" => {
                let refspec = format!("HEAD:refs/heads/{b}");
                git_cap(dir, &["push", "--no-verify", remote, &refspec], deadline)
                    .is_some_and(|(ok, _)| ok)
            }
            _ => false,
        };
        if !pushed {
            pushed = match git_cap(dir, &["rev-parse", "--short", "HEAD"], deadline) {
                Some((true, sha)) if !sha.is_empty() => {
                    let refspec = format!("HEAD:refs/heads/diskm-archive/{unit}-{sha}");
                    git_cap(dir, &["push", "--no-verify", remote, &refspec], deadline)
                        .is_some_and(|(ok, _)| ok)
                }
                _ => false,
            };
        }
        if !pushed {
            return false;
        }
    }
    true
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
        Ok(f) => return lease_protects(&f.lease.kind, &f.owner_process_state),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Some("deferred:lease-unavailable"),
    }
    legacy_verdict(scratch_lease::legacy_lease(run, Some(actual), true))
}
fn legacy_verdict(result: io::Result<Option<LegacyLease>>) -> Option<&'static str> {
    match result {
        Ok(None | Some(LegacyLease::Build { owner_live: false })) => None,
        Ok(Some(_)) => Some("kept:live-or-unknown-owner"),
        Err(_) => Some("deferred:lease-unavailable"),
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
    pub offload: Box<dyn Fn(&Path, &str) -> io::Result<String>>,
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
            offload: Box::new(|p, u| {
                crate::run_handoff::offload_evidence_dir_with(p, u, Path::new("gcloud"))
            }),
        }
    }
}

pub struct Run {
    pub root: PathBuf,
    pub paths: Vec<PathBuf>,
    pub device: u64,
    /// Content newer than this (nanoseconds since the epoch) is fresh.
    pub cutoff: i64,
    pub build_cutoff: Option<i64>,
    pub release_build: bool,
    pub clean: bool,
    pub deadline: Instant,
    pub log: PathBuf,
    pub holds: PathBuf,
    pub hooks: Hooks,
    pub system_tmp: bool,
    pub owner_uid: Option<u32>,
    pub home_cache_candidates: Option<Vec<crate::home_godot_cache::Candidate>>,
}

impl Run {
    pub fn new(root: &Path, device: u64, cutoff: i64) -> Self {
        Self {
            // Use one spelling for probe byte prefixes and staged lease keys.
            root: root.components().collect(),
            paths: Vec::new(),
            device,
            cutoff,
            build_cutoff: None,
            release_build: false,
            clean: false,
            deadline: Instant::now() + crate::time_windows::EXPIRED_SWEEP_DEADLINE,
            log: PathBuf::new(),
            holds: PathBuf::new(),
            hooks: Hooks::default(),
            system_tmp: false,
            owner_uid: None,
            home_cache_candidates: None,
        }
    }

    fn validate_home(&self, original: &Path, observed: &Path) -> Result<(), &'static str> {
        if self.home_cache_candidates.is_none() {
            return Ok(());
        }
        let candidate = home_candidate(self, original).ok_or("kept:home-cache-parent-identity")?;
        use crate::home_godot_cache::validate;
        validate(candidate, &self.root, self.device, observed, self.deadline)
    }
}

fn home_restore_parent_matches(run: &Run, original: &Path, identity: Option<(u64, u64)>) -> bool {
    let trash = in_trash(run, original);
    if !trash && run.home_cache_candidates.is_none() {
        return true;
    }
    if !trash && crate::home_godot_cache::wyrm_root(original, &run.root).is_none() {
        return false;
    }
    match identity {
        Some(id) => parent_identity(run, original) == Some(id),
        None => home_candidate(run, original).is_some(),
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
    pub offload: BTreeMap<PathBuf, u64>,          // >12h auto-PR-held units -> expected digest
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

fn read_hold_entries(path: &Path) -> io::Result<BTreeMap<PathBuf, String>> {
    if existing(path)?.is_none() {
        return Ok(BTreeMap::new());
    }
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn offload_cutoff_ns(run: &Run) -> i64 {
    let floor = i64::from(crate::time_windows::CONTENT_FLOOR_HOURS) * 3600 * 1_000_000_000;
    run.cutoff.min(
        epoch_ns(SystemTime::now())
            .unwrap_or(0)
            .saturating_sub(floor),
    )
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
    !run.system_tmp && run.home_cache_candidates.is_none() && path.parent().is_some_and(matches)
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

fn candidates(run: &Run) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut found, mut gaps) = (Vec::new(), Vec::new());
    if let Some(entries) = &run.home_cache_candidates {
        let current = entries
            .iter()
            .filter(|c| crate::home_godot_cache::present(c, &run.root));
        found.extend(current.map(|c| c.path.clone()));
    } else if run.system_tmp {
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
    let mut header = [0; 16];
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && header[..4] == [0xcf, 0xfa, 0xed, 0xfe]
        && header[12..] == 1u32.to_le_bytes()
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

fn content_time(seen: &Observation) -> i64 {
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
        || (seen.rust_object_collision && !run.release_build)
        || !seen.repos.is_empty()
        || rel.components().count() != 3
    {
        return None;
    }
    let staged = (original != actual).then_some(actual);
    let bundle = scratch_lease::lookup_bundle_at(original, &run.root, staged).ok()?;
    let finish = bundle.finish.as_ref()?;
    let id = bundle.lease.bundle_id.to_ascii_lowercase();
    let abandoned_ok = finish.outcome == scratch_lease::FinishOutcome::Abandoned
        && !run.release_build
        && bundle.owner_process_state == OwnerProcessState::Exited;
    if !matches!(bundle.lease.kind, BundleKind::Build)
        || (finish.outcome != scratch_lease::FinishOutcome::Completed && !abandoned_ok)
        || id.contains("backup")
        || id.contains("archive")
    {
        return None;
    }
    // Child ctime catches restored mtimes. The staged root contributes
    // only its mtime because the cleaner itself changed its ctime.
    if finish.finished_epoch_nanos >= cutoff || seen.newest.max(seen.newest_file) >= cutoff {
        return Some(false);
    }
    match bundle.owner_process_state {
        #[cfg(target_os = "macos")]
        OwnerProcessState::Live if !run.release_build => {
            Some(owner_clear(bundle.lease.owner.pid, actual, run.deadline))
        }
        OwnerProcessState::Exited => Some(true),
        _ => None,
    }
}

fn default_evidence_backup_required(run: &Run, path: &Path, seen: &Observation) -> bool {
    let Ok(relative) = path.strip_prefix(&run.root) else {
        return false;
    };
    if !relative.starts_with("evidence") {
        return false;
    }
    let cutoff = epoch_ns(SystemTime::now())
        .unwrap_or(0)
        .saturating_sub(48 * 3600 * 1_000_000_000);
    content_time(seen) >= cutoff
}

/// Recheck leases and Trash entry identity at discovery and after staging.
fn lease_of(run: &Run, original: &Path, actual: &Path, seen: &Observation) -> Option<&'static str> {
    if default_evidence_backup_required(run, original, seen) {
        return Some("private-backup-required");
    }
    if original.starts_with(run.root.join("runs"))
        && scratch_lease::lookup_bundle_at(
            original,
            &run.root,
            (original != actual).then_some(actual),
        )
        .is_ok_and(|bundle| {
            matches!(bundle.lease.kind, BundleKind::Build)
                && completed_build_ready(run, original, actual, seen) != Some(true)
        })
    {
        return Some("build-not-ready");
    }
    if original.starts_with(run.root.join("runs"))
        && scratch_lease::lookup_bundle_at(
            original,
            &run.root,
            (original != actual).then_some(actual),
        )
        .is_ok_and(|bundle| matches!(bundle.lease.kind, BundleKind::Evidence))
    {
        let now = epoch_ns(SystemTime::now())
            .unwrap_or(0)
            .div_euclid(1_000_000_000);
        let age = now.saturating_sub(content_time(seen).div_euclid(1_000_000_000));
        if age <= 48 * 3600 {
            return Some("private-backup-required");
        }
    }
    if seen.rust_object_collision && !run.release_build {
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
        if seen.protected_data || safe != Some(true) {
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
            || (original == actual && nanos(m.ctime(), m.ctime_nsec()) >= run.cutoff)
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
    if let Some(ready) = completed_build_ready(run, original, actual, seen) {
        return (!ready).then_some("build-not-ready");
    }
    ((is_run && info.is_dir()) || (is_tmp && info.is_file()))
        .then(|| (run.hooks.lease)(&run.root, original, actual))
        .flatten()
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
    allow_auto_hold: bool,
) -> Option<(String, bool)> {
    if holds.keys().any(|held| held_under(path, held)) {
        return Some(("pr-evidence".into(), true));
    }
    let nested = full && holds.keys().any(|h| held_under(h, path));
    lease_of(run, path, path, seen)
        .map(|r| (r.into(), true))
        .or_else(|| nested.then(|| ("pr-evidence".into(), false)))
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
    if intersects_independent_media(&path, media_roots) {
        plan.kept.push((path, "kept:independent-media-root".into()));
        return Ok(());
    }
    let build = completed_build_ready(run, &path, &path, &obs) == Some(true);
    let stale = obs.complete
        && obs.newest.max(obs.newest_file) < obs.start
        && (build || content_time(&obs) < run.cutoff);
    let held = protection(run, holds, &path, stale, &obs, false);
    if stale && held.is_none() {
        if let Err(reason) = run.validate_home(&path, &path) {
            plan.kept.push((path, reason.into()));
            return Ok(());
        }
    }
    let reason = match held {
        _ if !obs.complete && in_trash(run, &path) => "deferred:incomplete".into(),
        Some((reason, true)) => format!("kept:protected-subtree:{reason}"),
        Some((reason, false)) => format!("kept:protected-descendant:{reason}"),
        None if !obs.complete => "deferred:incomplete".into(),
        None if !stale => "kept:fresh".into(),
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

/// Judge every candidate under the Scratch root. Nothing is changed.
pub fn plan(run: &Run) -> io::Result<Plan> {
    let (mut found, incomplete_containers) = candidates(run)?;
    let home = std::env::var_os("HOME").unwrap_or_default();
    let media_roots = if run.system_tmp || run.home_cache_candidates.is_some() {
        Vec::new()
    } else {
        independent_media_roots(Path::new(&home), &run.root)?
    };
    if !run.paths.is_empty() {
        if run.paths.iter().any(|path| {
            !found.contains(path)
                || (!run.system_tmp
                    && run.home_cache_candidates.is_none()
                    && ((!path.is_dir() && !in_trash(run, path))
                        || crate::preview::check_path(&run.root, path, run.device).is_some()))
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an exact expired Scratch candidate",
            ));
        }
        found.retain(|path| run.paths.contains(path));
    }
    let (device, cutoff, before_observe) = (run.device, run.cutoff, run.hooks.before_observe);
    let now = Instant::now();
    let remaining = run.deadline.saturating_duration_since(now);
    let observe_deadline = if remaining > Duration::from_secs(10) {
        let evict_reserve = (remaining / 4).clamp(Duration::from_secs(5), Duration::from_secs(120));
        now + remaining.saturating_sub(evict_reserve)
    } else {
        run.deadline
    };
    let items: Vec<_> = found.iter().map(|p| (p, trash_owner(run, p))).collect();
    let observed = crate::scan::parallel(&items, None, |&(path, owner)| {
        if let Some(hook) = before_observe {
            hook(path);
        }
        inspect(path, device, observe_deadline, cutoff, owner)
    });
    let observe_timed_out = Instant::now() >= observe_deadline;
    let holds = read_hold_entries(&run.holds)?;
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
        let gaps = &mut plan.unreadable_sources;
        gaps.extend(seen.gaps.iter().take(3.min(10 - gaps.len())).cloned());
        let (t, removals) = (&seen.tally, plan.removals.len());
        let bytes = t.bytes[0];
        let mut unit = json!({"path": path.to_string_lossy(), "newest_content_ns": t.content,
            "newest_metadata_ns": seen.newest.max(seen.newest_file), "files": t.files[0],
            "old_files": t.files[1], "bytes": bytes, "old_bytes": t.bytes[1],
            "gaps": seen.gaps.iter().take(3).collect::<Vec<_>>()});
        if Instant::now() >= run.deadline {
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
    plan.removals
        .sort_by(|a, b| removal_bytes[b].cmp(&removal_bytes[a]));
    plan.timed_out = observe_timed_out || Instant::now() >= run.deadline;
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
    pub build: bool,
    pub newest: i64,
    pub bytes: u64,
    pub row: String,
}

#[derive(Default)]
pub struct Report {
    pub removed: Vec<(PathBuf, u64)>,
    pub offloaded: Vec<(PathBuf, u64, String)>,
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
        self.summary_until(Instant::now() + crate::time_windows::RECORDER_PROBE_TIMEOUT)
    }

    fn summary_until(&self, _deadline: Instant) -> Value {
        let mut truncated = serde_json::Map::new();
        let mut cap = |n: &str, v: Vec<Value>| {
            if v.len() > LIST_CAP {
                truncated.insert(n.into(), json!(v.len() - LIST_CAP));
            }
            v.into_iter().take(LIST_CAP).collect::<Vec<_>>()
        };
        let t = |p: &Path| p.to_string_lossy().into_owned();
        let rem: Vec<_> = self.removed.iter().map(|(p, b)| json!([t(p), b])).collect();
        let off: Vec<_> = self
            .offloaded
            .iter()
            .map(|(p, b, u)| json!([t(p), b, u]))
            .collect();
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
        #[cfg(target_os = "linux")]
        let (recorders, probe) = crate::recorder::orphaned(&units, _deadline);
        #[cfg(not(target_os = "linux"))]
        let (recorders, probe) = (Vec::new(), "unsupported");
        json!({"removed": cap("removed", rem), "offloaded": cap("offloaded", off),
            "would_remove": cap("would_remove", wr),
            "deferred": cap("deferred", def), "interrupted": cap("interrupted", int),
            "units": cap("units", units), "kept": self.kept, "timed_out": self.timed_out,
            "blocked_bytes_by_reason": blocked, "blocked_gib_by_reason": gib,
            "recorder_probe":probe, "suspected_orphan_recorders": cap("suspected_orphan_recorders", recorders),
            "holder_pids": self.holder_pids.iter().map(|(p, pids)| (t(p), json!(pids))).collect::<serde_json::Map<_, _>>(),
            "totals": totals, "truncated": truncated,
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

type Verdict = Result<Vec<PathBuf>, String>;

fn staged_ok(
    run: &Run,
    item: &Path,
    intent: &Intent,
    allow_auto_hold: bool,
) -> io::Result<Verdict> {
    let original = run.root.join(&intent.original);
    // Bind both probes and the last walk to the same lease and completion.
    // The final read is metadata only. Never launch a process after it.
    let read = || scratch_lease::bundle_data(&original, &run.root, Some(item)).ok();
    let receipt = intent.build.then(read);
    let seen = match staged_observation(run, item, &original, intent, None, allow_auto_hold)? {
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
    if let Err(reason) = run.validate_home(&original, item) {
        let detail = reason.split_once(':').map_or(reason, |(_, s)| s);
        return Ok(Err(detail.into()));
    }
    if intent.build && completed_build_ready(run, &original, item, &seen) != Some(true) {
        return Ok(Err("completed-lease-changed".into()));
    }
    let after = staged_observation(
        run,
        item,
        &original,
        intent,
        Some(seen.digest),
        allow_auto_hold,
    )?;
    if receipt.is_some_and(|old| !matches!(old, Some((_, Some(_)))) || read() != old) {
        return Ok(Err("completed-lease-changed".into()));
    }
    Ok(after.map(|seen| seen.repos))
}

fn staged_observation(
    run: &Run,
    item: &Path,
    original: &Path,
    intent: &Intent,
    expected_digest: Option<u64>,
    allow_auto_hold: bool,
) -> io::Result<Result<Observation, String>> {
    let info = fs::symlink_metadata(item)?;
    if in_trash(run, original)
        && !home_restore_parent_matches(run, original, intent.parent_identity)
    {
        return Ok(Err("trash-parent".into()));
    }
    if (info.dev(), info.ino()) != (intent.device, intent.inode) {
        return Ok(Err("identity".into()));
    }
    // Recovery can run after an interrupted deletion was staged. Re-read the
    // configured boundaries here because the media root may have been
    // registered after the original plan was made.
    if !run.system_tmp && run.home_cache_candidates.is_none() {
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
    let touches = |h: &PathBuf| held_under(original, h) || held_under(h, original);
    if holds.iter().any(|(h, _)| touches(h)) {
        return Ok(Err("hold".into()));
    }
    if allow_auto_hold && content_time(&seen) >= offload_cutoff_ns(run) {
        return Ok(Err("fresh-content".into()));
    }
    if !intent.build {
        if let Some(reason) = lease_of(run, original, item, &seen) {
            let short = reason.split_once(':').map_or(reason, |(_, s)| s);
            return Ok(Err(format!("lease-{short}")));
        }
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
fn finish(
    run: &Run,
    s: &Path,
    ip: &Path,
    i: &mut Intent,
    gcs_uri: Option<&str>,
    r: &mut Report,
) -> io::Result<()> {
    let item = s.join("item");
    if let Some(info) = existing(&item)? {
        let state = run
            .holds
            .parent()
            .ok_or_else(|| io::Error::other("hold state directory unavailable"))?;
        let hold_lock =
            crate::evidence_holds::UpdateLock::acquire_before(state, Some(run.deadline))?;
        let holds = read_hold_entries(&run.holds)?;
        let original = run.root.join(&i.original);
        let blocked = holds
            .iter()
            .any(|(held, _)| (held_under(&original, held) || held_under(held, &original)));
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
            i.row = match gcs_uri {
                Some(uri) => {
                    let uri = uri.replace(['\t', '\r', '\n'], " ");
                    format!("{timestamp}\tdiskm-expired\tremove\t{kb}\t{path}\t{uri}\t{nonce}\n")
                }
                None => format!("{timestamp}\tdiskm-expired\tremove\t{kb}\t{path}\t{nonce}\n"),
            };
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
    parent_identity(run, original)?;
    run.home_cache_candidates
        .as_ref()?
        .iter()
        .find(|c| c.path == original)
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
    allow_auto_hold: bool,
    report: &mut Report,
) -> io::Result<Option<Staged>> {
    let owner = trash_owner(run, path);
    let seen = inspect(path, run.device, run.deadline, run.cutoff, owner);
    let holds = read_hold_entries(&run.holds)?;
    let build = completed_build_ready(run, path, path, &seen) == Some(true);
    let fresh_offload = allow_auto_hold && content_time(&seen) >= offload_cutoff_ns(run);
    let stale = seen.complete && meta == Some(&(seen.digest, build)) && !fresh_offload;
    let prot = protection(run, &holds, path, true, &seen, allow_auto_hold);
    let gone = || existing(path).map(|found| found.is_none());
    let vanished = || (path.into(), "deferred:vanished".into());
    if let Some(why) = match prot.as_ref().map(|(r, _)| r.as_str()) {
        _ if owner.is_some() && !seen.complete => Some("deferred:incomplete".into()),
        _ if (prot.is_some() || !seen.complete) && gone()? => Some("deferred:vanished".into()),
        Some(r) if incomplete_reason(r) => Some(format!("deferred:{r}")),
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
    if let Err(reason) = run.validate_home(path, path) {
        report.deferred.push((path.to_path_buf(), reason.into()));
        return Ok(None);
    }
    let Some(info) = existing(path)? else {
        report.deferred.push(vanished());
        return Ok(None);
    };
    let now = epoch_ns(SystemTime::now()).unwrap_or(0);
    let name = format!("{}-{now}", std::process::id());
    let dir = safe_stages(run, true)?.ok_or_else(|| io::Error::other("missing staging root"))?;
    let (stage, intent_path) = (dir.join(&name), dir.join(format!("{name}.intent")));
    let guarded = run.home_cache_candidates.is_some() || owner.is_some();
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
    let unheld = protection(
        run,
        &read_hold_entries(&run.holds)?,
        path,
        true,
        &seen,
        allow_auto_hold,
    )
    .is_none();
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
    let moved = ok.then(|| fs::rename(path, &item));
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
    let dir = run.root.join(if run.home_cache_candidates.is_some() {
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
    let bad = (run.system_tmp || run.home_cache_candidates.is_some())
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
    for intent_path in if_present(sorted_children(&dir))? {
        let f = intent_path.file_name().and_then(|n| n.to_str());
        let Some(name) = f.and_then(|n| n.strip_suffix(".intent")) else {
            continue;
        };
        let pid = name.split('-').next().and_then(|p| p.parse::<i32>().ok());
        if pid.is_none_or(alive) {
            continue;
        }
        if !run.clean {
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
        if run.home_cache_candidates.is_some() {
            if present && home_candidate(run, &original).is_none() {
                restore(run, &stage, &intent_path, &intent, "unenrolled", report)?;
                continue;
            }
        } else if intent.parent_identity.is_some() && !in_trash(run, &original) {
            return Err(io::Error::other("foreign Trash transaction"));
        }
        let cause = if present && intent.state == "deleting" {
            staged_ok(run, &item, &intent, false)?.err()
        } else {
            Some("interrupted-stage".into())
        };
        if intent.state == "deleting" && (!present || cause.is_none()) {
            (run.hooks.before_finish)(&original);
            finish(run, &stage, &intent_path, &mut intent, None, report)?;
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
        if run.clean && plan.offload.contains_key(path) {
            continue;
        }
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
    let queue = plan
        .removals
        .iter()
        .map(|p| (p, false))
        .chain(plan.offload.keys().map(|p| (p, true)));
    for (path, is_offload) in queue {
        let keep_pr = |r: &mut Report| {
            let why = "kept:protected-subtree:pr-evidence";
            *r.kept.entry(why.into()).or_default() += 1;
            let k = path.to_string_lossy();
            if let Some(u) = r.units.iter_mut().find(|u| u["path"] == k.as_ref()) {
                u["disposition"] = json!(why);
            }
        };
        if Instant::now() >= run.deadline {
            report.timed_out = true;
            if is_offload {
                keep_pr(&mut report);
                continue;
            } else {
                break;
            }
        }
        let meta = if is_offload {
            plan.offload.get(path).map(|&d| (d, false))
        } else {
            plan.metadata.get(path).copied()
        };
        let mut u = match stage_unit(run, meta.as_ref(), path, is_offload, &mut report) {
            Ok(Some(u)) => u,
            Ok(None) => continue,
            Err(e)
                if !is_offload
                    && e.kind() == io::ErrorKind::PermissionDenied
                    && in_trash(run, path) =>
            {
                report
                    .deferred
                    .push((path.clone(), "deferred:incomplete".into()));
                continue;
            }
            Err(e) => return Err(e),
        };
        let (s, p, item) = (&u.stage, &u.intent_path, u.stage.join("item"));
        match staged_ok(run, &item, &u.intent, is_offload)
            .unwrap_or_else(|e| Err(format!("check-error:{e}")))
        {
            Ok(_) if Instant::now() >= run.deadline => {
                report.timed_out = true;
                restore(run, s, p, &u.intent, "deadline", &mut report)?;
            }
            Ok(repos)
                if run.home_cache_candidates.is_none()
                    && !in_trash(run, path)
                    && !require_archive_push(&repos, &u.intent.original, run.deadline) =>
            {
                restore(run, s, p, &u.intent, "push-failed", &mut report)?;
            }
            Ok(_) if is_offload => match (run.hooks.offload)(
                &item,
                path.file_name().and_then(|n| n.to_str()).unwrap_or("unit"),
            ) {
                Ok(uri) => {
                    (run.hooks.before_finish)(path);
                    finish(run, s, p, &mut u.intent, Some(&uri), &mut report)?;
                    report
                        .offloaded
                        .push((path.clone(), u.intent.bytes, uri.clone()));
                    let k = path.to_string_lossy();
                    if let Some(unit) = report.units.iter_mut().find(|u| u["path"] == k.as_ref()) {
                        (unit["disposition"], unit["gcs_uri"], unit["eligible_bytes"]) =
                            (json!("offloaded"), json!(uri), json!(u.intent.bytes));
                    }
                }
                Err(_) if rename_noreplace(&item, path).is_ok() => {
                    fs::remove_file(p)?;
                    let _ = fs::remove_dir(s);
                    keep_pr(&mut report);
                }
                Err(_) => report
                    .deferred
                    .push((path.clone(), "deferred:restore-blocked".into())),
            },
            Ok(_) => {
                (run.hooks.before_finish)(path);
                finish(run, s, p, &mut u.intent, None, &mut report)?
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
) -> io::Result<(Value, bool)> {
    let deadline = Instant::now() + options.deadline;
    *precondition =
        json!({"root":root,"min_hours":options.min_hours,"expired":true,"paths":options.paths});
    let release_build = options.build_hours == 0;
    if release_build {
        if options.paths.is_empty() || options.system_tmp || options.home_godot_cache {
            return Err(io::Error::other(
                "early build release needs exact Scratch paths",
            ));
        }
        precondition["operator_approval"] = json!("DELETION APPROVED");
    }
    let cutoff = crate::preview::current_cutoff(options.min_hours)? * 1_000_000_000;
    let run = Run {
        release_build,
        build_cutoff: if options.system_tmp || options.home_godot_cache {
            None
        } else {
            Some(crate::preview::current_cutoff(options.build_hours)? * 1_000_000_000)
        },
        clean: options.clean,
        system_tmp: options.system_tmp,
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
        if options.home_godot_cache {
            crate::status::read_capacity(root).map(|c| c.used_bytes)
        } else {
            u(root, device)
        }
    };
    let before = options.clean.then(measure).transpose()?;
    let report = sweep(&run)?;
    let after = options.clean.then(measure).transpose()?;
    let delta = |(b, a)| i128::from(b) - i128::from(a);
    let freed = before.zip(after).map(delta);
    let ok = report.complete();
    let status = match (ok, report.timed_out) {
        (true, _) => "expired_sweep",
        (_, true) => "deadline",
        _ => "partial",
    };
    let body = json!({"status": status, "clean": options.clean, "used_before_bytes": before,
        "used_after_bytes": after, "freed_bytes": freed, "report": report.summary_until(deadline)});
    Ok((body, ok))
}
