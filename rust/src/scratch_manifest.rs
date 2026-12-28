use crate::preview::{possible_dated_run, registered_scratch};
use crate::scan::{self, ScanOptions};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

const NANOS_PER_SECOND: i64 = 1_000_000_000;

#[derive(Serialize)]
pub struct Manifest {
    version: u8,
    root: RootIdentity,
    before_epoch_seconds: i64,
    entries: Vec<Entry>,
}

impl Manifest {
    pub(crate) fn single_file_identity(
        &self,
        path: &Path,
    ) -> io::Result<crate::scratch_file_transaction::FileIdentity> {
        let [e] = self.entries.as_slice() else {
            return Err(io::Error::other("expected one reviewed file"));
        };
        if e.kind != "regular_file" || e.path != path {
            return Err(io::Error::other("media path mismatch"));
        }
        Ok(crate::scratch_file_transaction::FileIdentity {
            device: e.dev,
            inode: e.ino,
            size: e.size,
            link_count: 1,
            modified_seconds: e.mtime_ns.div_euclid(NANOS_PER_SECOND),
            modified_nanoseconds: e.mtime_ns.rem_euclid(NANOS_PER_SECOND),
            changed_seconds: e.ctime_ns.div_euclid(NANOS_PER_SECOND),
            changed_nanoseconds: e.ctime_ns.rem_euclid(NANOS_PER_SECOND),
        })
    }
}

#[derive(Serialize)]
struct RootIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[derive(Serialize)]
struct Entry {
    path: PathBuf,
    kind: String,
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct QualificationReport {
    pub root: Option<PathBuf>,
    pub roots: Vec<PathBuf>,
    pub cutoff_epoch_seconds: i64,
    pub cutoff_source: &'static str,
    pub complete: bool,
    pub entries: Vec<Qualification>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Qualification {
    pub path: PathBuf,
    pub kind: String,
    pub created_epoch_nanos: Option<i64>,
    pub modified_epoch_nanos: Option<i64>,
    pub changed_epoch_nanos: Option<i64>,
    pub effective_modified_epoch_nanos: Option<i64>,
    pub cutoff_epoch_seconds: i64,
    pub allocated_bytes: Option<u64>,
    pub apparent_bytes: Option<u64>,
    pub device: Option<u64>,
    pub inode: Option<u64>,
    pub coverage_complete: bool,
    pub verdict: String,
    pub deletion_authority: &'static str,
}

fn epoch_nanos(seconds: i64, nanoseconds: i64) -> Option<i64> {
    seconds
        .checked_mul(NANOS_PER_SECOND)?
        .checked_add(nanoseconds)
}

fn timestamp_ns(seconds: i64, nanos: i64) -> io::Result<i64> {
    epoch_nanos(seconds, nanos)
        .ok_or_else(|| io::Error::other("filesystem timestamp is out of range"))
}

pub(crate) fn age_measurement(
    root: &Path,
    path: &Path,
    device: u64,
    cutoff_epoch_seconds: i64,
    scan_options: ScanOptions,
) -> Qualification {
    let mut result = Qualification {
        path: path.to_path_buf(),
        kind: "unknown".into(),
        created_epoch_nanos: None,
        modified_epoch_nanos: None,
        changed_epoch_nanos: None,
        effective_modified_epoch_nanos: None,
        cutoff_epoch_seconds,
        allocated_bytes: None,
        apparent_bytes: None,
        device: None,
        inode: None,
        coverage_complete: false,
        verdict: "deferred:unmeasured".into(),
        deletion_authority: "none",
    };
    let scope = if path == root {
        Some("kept:invalid-path")
    } else {
        crate::preview::check_path(root, path, device)
    };
    if let Some(reason) = scope {
        result.verdict = match reason {
            "kept:outside-scratch" => "kept:outside-registered-scratch",
            "kept:invalid-path" => "kept:invalid-scope",
            "missing" => "kept:missing",
            reason => reason,
        }
        .into();
        return result;
    }
    if crate::preview::protected_scope(root, path) {
        result.verdict = "kept:protected-scratch-scope".into();
        return result;
    }
    let Ok(before) = fs::symlink_metadata(path) else {
        result.verdict = "deferred:metadata".into();
        return result;
    };
    let cutoff_ns = match epoch_nanos(cutoff_epoch_seconds, 0) {
        Some(cutoff) => cutoff,
        None => {
            result.verdict = "deferred:cutoff-out-of-range".into();
            return result;
        }
    };
    let measurement = if before.is_dir() {
        let (report, inventory) = match scan::scan_with_age_inventory(path, scan_options) {
            Ok(result) => result,
            Err(_) => {
                result.verdict = "deferred:tree-scan".into();
                return result;
            }
        };
        let path_bytes = path.as_os_str().as_encoded_bytes();
        inventory
            .entries
            .into_iter()
            .find(|entry| entry.path_bytes == path_bytes)
            .filter(|entry| report.complete && inventory.complete && entry.complete)
    } else {
        let modified = epoch_nanos(before.mtime(), before.mtime_nsec());
        let mut file = scan::age_measurement(
            path,
            &before,
            scan::AgeKind::File,
            before.blocks().saturating_mul(512),
            before.len(),
            modified,
            true,
        );
        file.modified_epoch_nanos = modified;
        Some(file)
    };
    let Some(measurement) = measurement else {
        result.verdict = "deferred:coverage-incomplete".into();
        return result;
    };
    let stable = fs::symlink_metadata(path)
        .is_ok_and(|after| scan::same_directory_observation(&before, &after));
    if before.is_dir() && !stable {
        result.verdict = "deferred:identity".into();
        return result;
    }
    result.kind = if before.is_dir() {
        "directory"
    } else {
        "regular_file"
    }
    .into();
    result.created_epoch_nanos = measurement.created_epoch_nanos;
    result.modified_epoch_nanos = measurement.modified_epoch_nanos;
    result.changed_epoch_nanos = measurement.changed_epoch_nanos;
    result.effective_modified_epoch_nanos = measurement.effective_modified_epoch_nanos;
    result.allocated_bytes = Some(measurement.allocated_bytes);
    result.apparent_bytes = Some(measurement.apparent_bytes);
    result.device = Some(measurement.device);
    result.inode = Some(measurement.inode);
    result.coverage_complete = stable && measurement.complete;
    result.verdict = if !stable {
        "deferred:identity".into()
    } else if measurement
        .effective_modified_epoch_nanos
        .is_some_and(|modified| modified < cutoff_ns)
    {
        "age_qualified_policy_pending".into()
    } else {
        "kept:recent-activity".into()
    };
    result
}

/// Inspect each exact Scratch path in parallel. Results preserve input order.
/// Eligibility is advisory. Apply independently rechecks policy and identity.
pub fn qualify_exact(
    paths: &[PathBuf],
    cutoff_epoch_seconds: i64,
    scan_options: ScanOptions,
    jobs: usize,
) -> io::Result<QualificationReport> {
    let (root, _) = registered_scratch()?;
    qualify_under_roots(
        paths,
        cutoff_epoch_seconds,
        scan_options,
        jobs,
        vec![root.clone()],
        Some(root),
    )
}

pub fn qualify_host_temp(
    paths: &[PathBuf],
    cutoff_epoch_seconds: i64,
    scan_options: ScanOptions,
    jobs: usize,
) -> io::Result<QualificationReport> {
    let scopes = crate::preview_scopes::resolve_host_temp_scopes()?;
    let roots = scopes.roots.into_iter().map(|scope| scope.path).collect();
    qualify_under_roots(
        paths,
        cutoff_epoch_seconds,
        scan_options,
        jobs,
        roots,
        Some(crate::scratch_lease::temp_path()?),
    )
}

pub(crate) fn qualify_under_roots(
    paths: &[PathBuf],
    cutoff_epoch_seconds: i64,
    scan_options: ScanOptions,
    jobs: usize,
    roots: Vec<PathBuf>,
    policy_root: Option<PathBuf>,
) -> io::Result<QualificationReport> {
    qualify_under_roots_with_backup_candidate(
        paths,
        cutoff_epoch_seconds,
        scan_options,
        jobs,
        roots,
        policy_root,
        false,
    )
}

pub(crate) fn qualify_under_roots_with_backup_candidate(
    paths: &[PathBuf],
    cutoff_epoch_seconds: i64,
    scan_options: ScanOptions,
    jobs: usize,
    roots: Vec<PathBuf>,
    policy_root: Option<PathBuf>,
    backup_candidate: bool,
) -> io::Result<QualificationReport> {
    if paths.is_empty() || jobs == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "qualification needs paths and a positive worker count",
        ));
    }
    if roots.is_empty() {
        return Err(io::Error::other("no verified qualification roots"));
    }
    let identities = roots
        .iter()
        .map(|root| {
            let metadata = fs::symlink_metadata(root)?;
            if !metadata.is_dir() {
                return Err(io::Error::other("qualification root changed"));
            }
            Ok((root, metadata.dev(), metadata.ino()))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let probe_deadline = Instant::now() + scan_options.deadline;
    #[cfg(target_os = "macos")]
    let path_alias = identities
        .iter()
        .any(|(path, _, _)| path.as_path() == Path::new("/private/tmp"))
        && fs::canonicalize("/tmp").is_ok_and(|path| path == Path::new("/private/tmp"));
    #[cfg(not(target_os = "macos"))]
    let batch_clear = BTreeMap::<&Path, crate::scratch_file_transaction::FileIdentity>::new();
    #[cfg(target_os = "macos")]
    let mut batch_clear = BTreeMap::new();
    #[cfg(target_os = "macos")]
    if let Some(root) = &policy_root {
        use crate::scratch_file_transaction::{scoped_lsof, FileIdentity};
        let device = fs::symlink_metadata(root)?.dev();
        // Leave half of ARG_MAX for environment and argument overhead even for PATH_MAX names.
        let arg_max = unsafe { libc::sysconf(libc::_SC_ARG_MAX) }.max(0) as usize;
        for chunk in paths.chunks((arg_max / (2 * libc::PATH_MAX as usize)).max(1)) {
            if Instant::now() >= probe_deadline {
                break;
            }
            let candidates: Vec<_> = chunk
                .iter()
                .filter_map(|p| {
                    crate::preview::check_path(root, p, device)
                        .is_none()
                        .then_some(())?;
                    let m = fs::symlink_metadata(p).ok()?;
                    (m.is_file() && m.mtime() < cutoff_epoch_seconds && m.nlink() == 1)
                        .then(|| (p.as_path(), FileIdentity::read(&m)))
                })
                .collect();
            let names: Vec<_> = candidates.iter().map(|(p, _)| *p).collect();
            // Mixed results (including exit 1 with PIDs) and errors need exact probes.
            if names.len() > 1 && matches!(scoped_lsof(&names, probe_deadline), Ok(None)) {
                batch_clear.extend(candidates);
            }
        }
    }
    let entries = scan::parallel(paths, Some(jobs), |path| {
        #[cfg(target_os = "macos")]
        let aliased = path_alias
            .then(|| path.strip_prefix("/tmp").ok())
            .flatten()
            .map(|relative| Path::new("/private/tmp").join(relative));
        #[cfg(target_os = "macos")]
        let path = aliased.as_ref().unwrap_or(path);
        let (root, device, _) = identities
            .iter()
            .filter(|(root, _, _)| path.starts_with(root))
            .max_by_key(|(root, _, _)| root.components().count())
            .unwrap_or(&identities[0]);
        let mut qualification =
            age_measurement(root, path, *device, cutoff_epoch_seconds, scan_options);
        if policy_root.as_ref() == Some(*root)
            && qualification.verdict == "age_qualified_policy_pending"
        {
            qualification.verdict = if qualification.kind == "regular_file" {
                crate::preview::managed_file_verdict_until(
                    root,
                    path,
                    *device,
                    cutoff_epoch_seconds,
                    probe_deadline,
                    batch_clear.get(path.as_path()).copied(),
                    backup_candidate,
                )
            } else {
                "kept:native-file-only"
            }
            .into();
        }
        qualification
    });
    for (root, device, inode) in identities {
        let after = fs::symlink_metadata(root)?;
        if !after.is_dir() || (device, inode) != (after.dev(), after.ino()) {
            return Err(io::Error::other("qualification root identity changed"));
        }
    }
    let complete = entries
        .iter()
        .all(|entry| entry.coverage_complete && !entry.verdict.starts_with("deferred:"));
    Ok(QualificationReport {
        root: (roots.len() == 1).then(|| roots[0].clone()),
        roots,
        cutoff_epoch_seconds,
        cutoff_source: "explicit",
        complete,
        entries,
    })
}

// An exact path list is a nomination, never a cleanup verdict. The apply side
// independently checks this identity, the exclusive cutoff, and all C14 holds.
pub fn create_in(
    paths: &[PathBuf],
    before_epoch_seconds: i64,
    system_tmp: bool,
) -> io::Result<Manifest> {
    build_manifest_in(paths, before_epoch_seconds, system_tmp, true, false)?
        .ok_or_else(|| io::Error::other("scratch-manifest produced no entries"))
}

pub fn create_available_in(
    paths: &[PathBuf],
    before_epoch_seconds: i64,
    system_tmp: bool,
) -> io::Result<Option<Manifest>> {
    create_sweep_manifest(paths, before_epoch_seconds, system_tmp, false)
}

pub(crate) fn create_sweep_manifest(
    paths: &[PathBuf],
    cutoff: i64,
    system_tmp: bool,
    large_files: bool,
) -> io::Result<Option<Manifest>> {
    build_manifest_in(paths, cutoff, system_tmp, false, large_files)
}

fn build_manifest_in(
    paths: &[PathBuf],
    before_epoch_seconds: i64,
    system_tmp: bool,
    strict: bool,
    large_files: bool,
) -> io::Result<Option<Manifest>> {
    if paths.is_empty() {
        return if strict {
            Err(io::Error::other("scratch-manifest needs at least one path"))
        } else {
            Ok(None)
        };
    }
    let cutoff_ns = timestamp_ns(before_epoch_seconds, 0)?;
    let root = if system_tmp {
        let roots = crate::scratch_lease::temp_roots()?;
        let first = roots.iter().find(|root| paths[0].starts_with(root));
        first.unwrap_or(&roots[0]).clone()
    } else {
        registered_scratch()?.0
    };
    let root_meta = fs::symlink_metadata(&root)?;
    let dev = root_meta.dev();
    if !root_meta.is_dir() {
        return Err(io::Error::other("Scratch root changed during resolution"));
    }
    let mut seen = BTreeSet::new();
    let mut entries = Vec::with_capacity(paths.len());
    let qualification = qualify_under_roots(
        paths,
        before_epoch_seconds,
        ScanOptions {
            deadline: crate::time_windows::SCAN_DEADLINE,
            max_entries: 1_000_000,
        },
        1,
        vec![root.clone()],
        None,
    )?;
    for verdict in &qualification.entries {
        let path = &verdict.path;
        if large_files
            && !crate::scratch_sweep::large_output(path, verdict.allocated_bytes.unwrap_or(0))
        {
            continue;
        }
        let relative = path
            .strip_prefix(&root)
            .map_err(|_| io::Error::other(format!("outside manifest root: {}", path.display())))?;
        if verdict.verdict != "age_qualified_policy_pending" || !verdict.coverage_complete {
            if !strict {
                continue;
            }
            return Err(io::Error::other(format!(
                "exact path is not an old, completely observed candidate: {} ({})",
                path.display(),
                verdict.verdict
            )));
        }
        let metadata = match entry_metadata(&root, relative, dev) {
            Ok(metadata) => metadata,
            Err(error) if !strict && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mtime_ns = timestamp_ns(metadata.mtime(), metadata.mtime_nsec())?;
        let ctime_ns = timestamp_ns(metadata.ctime(), metadata.ctime_nsec())?;
        if verdict.device != Some(metadata.dev())
            || verdict.inode != Some(metadata.ino())
            || verdict.modified_epoch_nanos != Some(mtime_ns)
            || verdict.changed_epoch_nanos != Some(ctime_ns)
        {
            if !strict {
                continue;
            }
            return Err(io::Error::other(format!(
                "exact path identity changed after qualification: {}",
                path.display()
            )));
        }
        let kind = if metadata.is_file() {
            if mtime_ns >= cutoff_ns {
                if !strict {
                    continue;
                }
                return Err(io::Error::other(format!(
                    "file is at or after the cutoff: {}",
                    path.display()
                )));
            }
            "regular_file"
        } else if metadata.is_dir() {
            if possible_dated_run(&root.join("runs"), path).is_some() {
                "managed_run"
            } else {
                "directory"
            }
        } else {
            if !strict {
                continue;
            }
            return Err(io::Error::other(format!(
                "manifest requires a regular file or exact managed run: {}",
                path.display()
            )));
        };
        if !seen.insert(relative) {
            return Err(io::Error::other(format!(
                "duplicate file path: {}",
                path.display()
            )));
        }
        entries.push(Entry {
            path: relative.into(),
            kind: kind.to_owned(),
            dev,
            ino: metadata.ino(),
            size: metadata.len(),
            mtime_ns,
            ctime_ns,
        });
    }
    let current = fs::symlink_metadata(&root)?;
    if !current.is_dir() || current.dev() != dev || current.ino() != root_meta.ino() {
        return Err(io::Error::other(
            "Scratch root changed while building manifest",
        ));
    }
    if !strict && entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(Manifest {
        version: 1,
        root: RootIdentity {
            path: root,
            dev,
            ino: root_meta.ino(),
        },
        before_epoch_seconds,
        entries,
    }))
}

pub(crate) fn entry_metadata(root: &Path, relative: &Path, device: u64) -> io::Result<Metadata> {
    let mut current = root.to_path_buf();
    let mut parts = relative.components().peekable();
    if parts.peek().is_none() || relative.to_str().is_none() {
        return Err(io::Error::other(
            "manifest requires a descendant UTF-8 path",
        ));
    }
    while let Some(Component::Normal(name)) = parts.next() {
        current.push(name);
        let metadata = fs::symlink_metadata(&current)?;
        if metadata.dev() != device {
            return Err(io::Error::other(
                "manifest path crosses a filesystem boundary",
            ));
        }
        if parts.peek().is_none() && (metadata.is_file() || metadata.is_dir()) {
            return Ok(metadata);
        }
        if !metadata.is_dir() {
            break;
        }
    }
    Err(io::Error::other(format!(
        "manifest requires a regular file or managed run through real directories: {}",
        relative.display()
    )))
}
