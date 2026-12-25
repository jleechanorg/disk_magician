//! Identity-bound transaction for removing one selected Scratch file.
//! The caller persists the unique stage name in its intent before invoking us.

use serde::Serialize;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[cfg(test)]
#[path = "../tests/unit/pressure_permission.rs"]
mod pressure_permission;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanoseconds: i64,
    pub changed_seconds: i64,
    pub changed_nanoseconds: i64,
    pub link_count: u64,
}

impl FileIdentity {
    pub(crate) fn read(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.size(),
            modified_seconds: meta.mtime(),
            modified_nanoseconds: meta.mtime_nsec(),
            changed_seconds: meta.ctime(),
            changed_nanoseconds: meta.ctime_nsec(),
            link_count: meta.nlink(),
        }
    }

    fn matches(self, current: Self) -> bool {
        self.device == current.device
            && self.inode == current.inode
            && self.size == current.size
            && self.modified_seconds == current.modified_seconds
            && self.modified_nanoseconds == current.modified_nanoseconds
            && self.changed_seconds == current.changed_seconds
            && self.changed_nanoseconds == current.changed_nanoseconds
            && self.link_count == current.link_count
    }

    pub(crate) fn matches_after_rename(self, current: Self) -> bool {
        self.device == current.device
            && self.inode == current.inode
            && self.size == current.size
            && self.modified_seconds == current.modified_seconds
            && self.modified_nanoseconds == current.modified_nanoseconds
            && self.link_count == current.link_count
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Outcome {
    Removed {
        allocated_bytes: u64,
        parent_synced: bool,
    },
    AlreadyAbsent,
    PermissionDenied,
    Changed,
    RestoredMismatch,
    DeferredOpen {
        open_pids: Vec<u32>,
    },
    DeferredCheck {
        reason: String,
    },
    RecoveryRequired {
        stage_created: bool,
        reason: String,
    },
    Unsupported {
        reason: String,
    },
}

/// Remove one nominated single-link regular file within the remaining sweep
/// budget. This helper neither qualifies age nor establishes lease or evidence policy.
pub(crate) fn remove_exact(
    root: &Path,
    root_identity: (u64, u64),
    relative: &Path,
    expected: FileIdentity,
    stage_name: &OsStr,
    operation_deadline: Option<Instant>,
    bind_stage: impl FnOnce((u64, u64)) -> io::Result<()>,
) -> io::Result<Outcome> {
    validate_basename(stage_name)?;
    if expected.device != root_identity.0 || expected.link_count != 1 {
        return Ok(Outcome::Unsupported {
            reason: "only nominated single-link files on the Scratch device are supported".into(),
        });
    }
    let (anchor, parent, source) =
        match open_parent(root, root_identity.0, root_identity.1, relative) {
            Ok(result) => result,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Outcome::AlreadyAbsent);
            }
            Err(error) => return Err(error),
        };
    if !protected_anchor(&anchor)? {
        return Ok(Outcome::Unsupported {
            reason: "unsafe-staging-root".into(),
        });
    }
    remove_from_parent(
        (&anchor, &parent),
        &source,
        (root, relative),
        expected,
        stage_name,
        operation_deadline,
        bind_stage,
    )
}

pub(crate) struct BatchItem<'a> {
    pub(crate) relative: &'a Path,
    pub(crate) expected: FileIdentity,
    pub(crate) stage_name: &'a OsStr,
}

struct StagedBatchEntry {
    index: usize,
    original: CString,
    stage: CString,
    parent_identity: (u64, u64),
    stage_identity: (u64, u64),
    captured: bool,
}

/// Remove a batch of nominated single-link regular files using one open-file
/// scan across all staged entries in the batch.
pub(crate) fn remove_batch(
    root: &Path,
    root_identity: (u64, u64),
    items: &[BatchItem<'_>],
    operation_deadline: Option<Instant>,
    bind_batch: impl FnOnce(&[(usize, (u64, u64))]) -> io::Result<()>,
) -> io::Result<Vec<Outcome>> {
    remove_batch_with_probe(
        root,
        root_identity,
        items,
        operation_deadline,
        bind_batch,
        open_file_processes_batch_until,
    )
}

pub(crate) fn remove_batch_with_probe(
    root: &Path,
    root_identity: (u64, u64),
    items: &[BatchItem<'_>],
    operation_deadline: Option<Instant>,
    bind_batch: impl FnOnce(&[(usize, (u64, u64))]) -> io::Result<()>,
    probe: impl FnOnce(&[&Path], Instant) -> io::Result<Vec<Vec<u32>>>,
) -> io::Result<Vec<Outcome>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let anchor = match open_directory(root) {
        Ok(dir) => dir,
        Err(error) => {
            return Err(io::Error::other(format!(
                "registered Scratch root unavailable: {error}"
            )));
        }
    };
    let anchor_meta = anchor.metadata()?;
    if !anchor_meta.is_dir()
        || anchor_meta.dev() != root_identity.0
        || anchor_meta.ino() != root_identity.1
    {
        return Err(io::Error::other("registered Scratch root identity changed"));
    }
    if !protected_anchor(&anchor)? {
        return Ok(vec![
            Outcome::Unsupported {
                reason: "unsafe-staging-root".into(),
            };
            items.len()
        ]);
    }
    let mut outcomes: Vec<Option<Outcome>> = vec![None; items.len()];
    let mut staged: Vec<StagedBatchEntry> = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if operation_deadline.is_some_and(|limit| Instant::now() >= limit) {
            outcomes[index] = Some(Outcome::DeferredCheck {
                reason: "deadline".into(),
            });
            continue;
        }
        validate_basename(item.stage_name)?;
        if item.expected.device != root_identity.0 || item.expected.link_count != 1 {
            outcomes[index] = Some(Outcome::Unsupported {
                reason: "only nominated single-link files on the Scratch device are supported"
                    .into(),
            });
            continue;
        }
        let (parent, original) = match open_parent_from(&anchor, item.relative) {
            Ok(result) => result,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                outcomes[index] = Some(Outcome::AlreadyAbsent);
                continue;
            }
            Err(error) => return Err(error),
        };
        let parent_meta = parent.metadata()?;
        let parent_identity = (parent_meta.dev(), parent_meta.ino());
        let source = match open_regular(parent.as_raw_fd(), &original) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                outcomes[index] = Some(Outcome::AlreadyAbsent);
                continue;
            }
            Err(error) => return Err(error),
        };
        if !item
            .expected
            .matches(FileIdentity::read(&source.metadata()?))
        {
            outcomes[index] = Some(Outcome::Changed);
            continue;
        }
        drop(source);
        match verify_parent(root, item.relative, &parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                outcomes[index] = Some(Outcome::AlreadyAbsent);
                continue;
            }
            Err(error) => return Err(error),
        }
        let stage = CString::new(item.stage_name.as_bytes())?;
        if unsafe { libc::mkdirat(anchor.as_raw_fd(), stage.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let private = match open_private(anchor.as_raw_fd(), item.stage_name) {
            Ok(dir) => dir,
            Err(error) => {
                let _ = remove_stage_dir(&anchor, &stage);
                return Err(error);
            }
        };
        let pmeta = private.metadata()?;
        staged.push(StagedBatchEntry {
            index,
            original,
            stage,
            parent_identity,
            stage_identity: (pmeta.dev(), pmeta.ino()),
            captured: false,
        });
    }
    if staged.is_empty() {
        return Ok(outcomes
            .into_iter()
            .map(|o| o.unwrap_or(Outcome::AlreadyAbsent))
            .collect());
    }
    anchor.sync_all()?;
    let bindings: Vec<(usize, (u64, u64))> =
        staged.iter().map(|e| (e.index, e.stage_identity)).collect();
    if let Err(error) = bind_batch(&bindings) {
        for entry in &staged {
            let _ = unsafe {
                libc::unlinkat(anchor.as_raw_fd(), entry.stage.as_ptr(), libc::AT_REMOVEDIR)
            };
        }
        let _ = anchor.sync_all();
        return Err(error);
    }
    let reopen_pair =
        |entry: &StagedBatchEntry, item: &BatchItem<'_>| -> io::Result<(File, File)> {
            let (parent, _) = open_parent_from(&anchor, item.relative)?;
            let pm = parent.metadata()?;
            if (pm.dev(), pm.ino()) != entry.parent_identity {
                return Err(io::Error::other("source parent identity changed"));
            }
            let private = open_private(anchor.as_raw_fd(), item.stage_name)?;
            let sm = private.metadata()?;
            if (sm.dev(), sm.ino()) != entry.stage_identity {
                return Err(io::Error::other(
                    "staging directory identity differs from intent",
                ));
            }
            Ok((parent, private))
        };
    let remove_empty_stage = |stage: &CString| {
        let _ = unsafe { libc::unlinkat(anchor.as_raw_fd(), stage.as_ptr(), libc::AT_REMOVEDIR) };
    };
    let mut dirty_parents: Vec<(u64, u64, std::path::PathBuf)> = Vec::new();
    let mut seen_parents = std::collections::HashSet::new();
    for entry in &mut staged {
        let item = &items[entry.index];
        let (parent, private) = match reopen_pair(entry, item) {
            Ok(pair) => pair,
            Err(error) => {
                remove_empty_stage(&entry.stage);
                outcomes[entry.index] = Some(recovery(&format!(
                    "cannot reopen staged parent/dir: {error}"
                )));
                continue;
            }
        };
        if let Err(error) = rename_exclusive(
            parent.as_raw_fd(),
            &entry.original,
            private.as_raw_fd(),
            c"item",
        ) {
            remove_empty_stage(&entry.stage);
            outcomes[entry.index] = Some(match error.kind() {
                io::ErrorKind::NotFound => Outcome::AlreadyAbsent,
                io::ErrorKind::PermissionDenied => Outcome::PermissionDenied,
                _ => recovery(&format!("cannot stage entry: {error}")),
            });
            continue;
        }
        if seen_parents.insert(entry.parent_identity) {
            let rel_parent = item.relative.parent().unwrap_or_else(|| Path::new(""));
            dirty_parents.push((
                entry.parent_identity.0,
                entry.parent_identity.1,
                rel_parent.to_path_buf(),
            ));
        }
        let _ = private.sync_all();
        let captured = match open_regular(private.as_raw_fd(), c"item") {
            Ok(file) => file,
            Err(_) => {
                outcomes[entry.index] = Some(
                    match restore_private(&anchor, &parent, &private, &entry.stage, &entry.original)
                    {
                        Ok(()) => Outcome::RestoredMismatch,
                        Err(error) => recovery(&format!("cannot restore captured entry: {error}")),
                    },
                );
                continue;
            }
        };
        if !item
            .expected
            .matches_after_rename(FileIdentity::read(&captured.metadata()?))
        {
            outcomes[entry.index] = Some(
                match restore_private(&anchor, &parent, &private, &entry.stage, &entry.original) {
                    Ok(()) => Outcome::RestoredMismatch,
                    Err(error) => recovery(&format!("cannot restore captured entry: {error}")),
                },
            );
            continue;
        }
        entry.captured = true;
    }
    for (dev, ino, rel_parent) in dirty_parents {
        let opened = (|| -> io::Result<File> {
            let mut cur = anchor.try_clone()?;
            for comp in rel_parent.components() {
                if let Component::Normal(name) = comp {
                    cur = open_child(cur.as_raw_fd(), name)?;
                }
            }
            Ok(cur)
        })();
        if let Ok(dir) = opened {
            if dir
                .metadata()
                .is_ok_and(|m| (m.dev(), m.ino()) == (dev, ino))
            {
                let _ = dir.sync_all();
            }
        }
    }
    let captured_indices: Vec<usize> = staged
        .iter()
        .enumerate()
        .filter(|(_, e)| e.captured)
        .map(|(pos, _)| pos)
        .collect();
    if !captured_indices.is_empty() {
        let stage_paths: Vec<std::path::PathBuf> = captured_indices
            .iter()
            .map(|&pos| root.join(items[staged[pos].index].stage_name).join("item"))
            .collect();
        let stage_refs: Vec<&Path> = stage_paths
            .iter()
            .map(std::path::PathBuf::as_path)
            .collect();
        let probe_deadline = bounded_probe_deadline(operation_deadline);
        let probe_result = probe(&stage_refs, probe_deadline);
        let self_pid = std::process::id();
        let mut removed_positions = Vec::new();
        for (probe_idx, &pos) in captured_indices.iter().enumerate() {
            let entry = &staged[pos];
            let item = &items[entry.index];
            let (parent, private) = match reopen_pair(entry, item) {
                Ok(pair) => pair,
                Err(error) => {
                    outcomes[entry.index] = Some(recovery(&format!(
                        "cannot reopen staged entry after probe: {error}"
                    )));
                    continue;
                }
            };
            let restore = |outcome| match restore_private(
                &anchor,
                &parent,
                &private,
                &entry.stage,
                &entry.original,
            ) {
                Ok(()) => outcome,
                Err(error) => recovery(&format!("cannot restore captured entry: {error}")),
            };
            match &probe_result {
                Err(error) => {
                    outcomes[entry.index] = Some(restore(Outcome::DeferredCheck {
                        reason: error.to_string(),
                    }));
                    continue;
                }
                Ok(pid_lists) => {
                    let pids: Vec<u32> = pid_lists
                        .get(probe_idx)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|pid| *pid != self_pid)
                        .collect();
                    if !pids.is_empty() {
                        outcomes[entry.index] =
                            Some(restore(Outcome::DeferredOpen { open_pids: pids }));
                        continue;
                    }
                }
            }
            if verify_parent(root, item.relative, &parent).is_err()
                || verify_parent(root, &Path::new(item.stage_name).join("item"), &private).is_err()
            {
                outcomes[entry.index] = Some(restore(Outcome::RestoredMismatch));
                continue;
            }
            let staged_file = match open_regular(private.as_raw_fd(), c"item") {
                Ok(file) => file,
                Err(_) => {
                    outcomes[entry.index] = Some(restore(Outcome::RestoredMismatch));
                    continue;
                }
            };
            if !item
                .expected
                .matches_after_rename(FileIdentity::read(&staged_file.metadata()?))
            {
                outcomes[entry.index] = Some(restore(Outcome::RestoredMismatch));
                continue;
            }
            let allocated_bytes = staged_file.metadata()?.blocks().saturating_mul(512);
            if unsafe { libc::unlinkat(private.as_raw_fd(), c"item".as_ptr(), 0) } != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::NotFound {
                    remove_empty_stage(&entry.stage);
                    outcomes[entry.index] = Some(Outcome::AlreadyAbsent);
                    continue;
                }
                outcomes[entry.index] = Some(recovery(&format!("unlink failed: {error}")));
                continue;
            }
            let dir_ok = private.sync_all().is_ok()
                && (unsafe {
                    libc::unlinkat(anchor.as_raw_fd(), entry.stage.as_ptr(), libc::AT_REMOVEDIR)
                } == 0
                    || io::Error::last_os_error().kind() == io::ErrorKind::NotFound);
            removed_positions.push((entry.index, allocated_bytes, dir_ok));
        }
        let anchor_synced = anchor.sync_all().is_ok();
        for (index, allocated_bytes, dir_ok) in removed_positions {
            outcomes[index] = Some(Outcome::Removed {
                allocated_bytes,
                parent_synced: dir_ok && anchor_synced,
            });
        }
    } else {
        let _ = anchor.sync_all();
    }
    Ok(outcomes
        .into_iter()
        .map(|o| o.unwrap_or_else(|| recovery("missing batch outcome")))
        .collect())
}

fn remove_from_parent(
    directories: (&File, &File),
    original: &CString,
    root_and_relative: (&Path, &Path),
    expected: FileIdentity,
    stage_name: &OsStr,
    operation_deadline: Option<Instant>,
    bind_stage: impl FnOnce((u64, u64)) -> io::Result<()>,
) -> io::Result<Outcome> {
    let (root, relative) = root_and_relative;
    let (anchor, parent) = directories;
    let parent_fd = parent.as_raw_fd();
    let source = match open_regular(parent_fd, original) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::AlreadyAbsent),
        Err(error) => return Err(error),
    };
    if !expected.matches(FileIdentity::read(&source.metadata()?)) {
        return Ok(Outcome::Changed);
    }
    let stage = CString::new(stage_name.as_bytes())?;
    match verify_parent(root, relative, parent) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::AlreadyAbsent),
        Err(error) => return Err(error),
    }
    if unsafe { libc::mkdirat(anchor.as_raw_fd(), stage.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let private = open_private(anchor.as_raw_fd(), stage_name)?;
    let private_fd = private.as_raw_fd();
    anchor.sync_all()?;
    let metadata = private.metadata()?;
    bind_stage((metadata.dev(), metadata.ino()))?;
    if let Err(error) = rename_exclusive(parent_fd, original, private_fd, c"item") {
        remove_stage_dir(anchor, &stage)?;
        return match error.kind() {
            io::ErrorKind::NotFound => Ok(Outcome::AlreadyAbsent),
            io::ErrorKind::PermissionDenied => Ok(Outcome::PermissionDenied),
            _ => Err(error),
        };
    }
    parent.sync_all()?;
    private.sync_all()?;
    let restore = |outcome| match restore_private(anchor, parent, &private, &stage, original) {
        Ok(()) => Ok(outcome),
        Err(error) => Ok(recovery(&format!("cannot restore captured entry: {error}"))),
    };
    let captured = match open_regular(private_fd, c"item") {
        Ok(file) => file,
        Err(_) => return restore(Outcome::RestoredMismatch),
    };
    if !expected.matches_after_rename(FileIdentity::read(&captured.metadata()?)) {
        return restore(Outcome::RestoredMismatch);
    }
    let stage_path = root.join(stage_name);
    verify_parent(root, relative, parent)?;
    verify_parent(root, &Path::new(stage_name).join("item"), &private)?;
    let probe_deadline = bounded_probe_deadline(operation_deadline);
    let pids = match open_file_processes_until(&stage_path.join("item"), probe_deadline) {
        Ok(pids) => pids
            .into_iter()
            .filter(|pid| *pid != std::process::id())
            .collect::<Vec<_>>(),
        Err(error) => {
            return restore(Outcome::DeferredCheck {
                reason: error.to_string(),
            });
        }
    };
    if !pids.is_empty() {
        return restore(Outcome::DeferredOpen { open_pids: pids });
    }
    verify_parent(root, relative, parent)?;
    verify_parent(root, &Path::new(stage_name).join("item"), &private)?;
    let staged = open_regular(private_fd, c"item")?;
    if !expected.matches_after_rename(FileIdentity::read(&staged.metadata()?)) {
        return restore(Outcome::RestoredMismatch);
    }
    let allocated_bytes = staged.metadata()?.blocks().saturating_mul(512);
    if unsafe { libc::unlinkat(private_fd, c"item".as_ptr(), 0) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            let _ = remove_stage_dir(anchor, &stage);
            return Ok(Outcome::AlreadyAbsent);
        }
        return Err(error);
    }
    Ok(Outcome::Removed {
        allocated_bytes,
        parent_synced: private
            .sync_all()
            .and_then(|()| remove_stage_dir(anchor, &stage))
            .is_ok(),
    })
}

fn remove_stage_dir(parent: &File, stage: &CString) -> io::Result<()> {
    if unsafe { libc::unlinkat(parent.as_raw_fd(), stage.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    parent.sync_all()
}

fn restore_private(
    anchor: &File,
    parent: &File,
    private: &File,
    stage: &CString,
    original: &CString,
) -> io::Result<()> {
    rename_exclusive(private.as_raw_fd(), c"item", parent.as_raw_fd(), original)?;
    private.sync_all()?;
    parent.sync_all()?;
    remove_stage_dir(anchor, stage)
}

fn open_private(parent: libc::c_int, name: &OsStr) -> io::Result<File> {
    let directory = open_child(parent, name)?;
    let metadata = directory.metadata()?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "staging directory ownership or mode changed",
        ));
    }
    Ok(directory)
}

/// Restore a captured stage entry to its original basename without replacement.
pub fn restore_exact(
    root: &Path,
    root_device: u64,
    root_inode: u64,
    relative: &Path,
    expected: FileIdentity,
    stage_name: &OsStr,
    stage_identity: Option<(u64, u64)>,
) -> io::Result<Option<FileIdentity>> {
    validate_basename(stage_name)?;
    let (root_fd, parent, original) = match open_parent(root, root_device, root_inode, relative) {
        Ok(result) => result,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let stage = CString::new(stage_name.as_bytes())?;
    verify_parent(root, relative, &parent)?;
    let anchored = root_stage(stage_name);
    let anchor = if anchored { &root_fd } else { &parent };
    if anchored && !protected_anchor(anchor)? {
        return Err(io::Error::other("staging root is no longer protected"));
    }
    if let Ok(private) = open_private(anchor.as_raw_fd(), stage_name) {
        let metadata = private.metadata()?;
        if stage_identity != Some((metadata.dev(), metadata.ino())) {
            return Err(io::Error::other(
                "staging directory identity differs from intent",
            ));
        }
        let staged = match open_regular(private.as_raw_fd(), c"item") {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                remove_stage_dir(anchor, &stage)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let captured = FileIdentity::read(&staged.metadata()?);
        restore_private(anchor, &parent, &private, &stage, &original)?;
        return Ok(Some(captured));
    }
    if anchored || stage_identity.is_some() {
        return Ok(None);
    }
    let staged = match open_regular(parent.as_raw_fd(), &stage) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !expected.matches_after_rename(FileIdentity::read(&staged.metadata()?)) {
        return Err(io::Error::other(
            "staged file identity differs from the durable transaction",
        ));
    }
    drop(staged);
    rename_exclusive(parent.as_raw_fd(), &stage, parent.as_raw_fd(), &original)?;
    parent.sync_all()?;
    Ok(Some(expected))
}

fn open_parent_from(anchor: &File, relative: &Path) -> io::Result<(File, CString)> {
    let mut parent = anchor.try_clone()?;
    let mut components = relative.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        if components.peek().is_none() {
            return Ok((parent, CString::new(name.as_bytes())?));
        }
        parent = open_child(parent.as_raw_fd(), name)?;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "selected path has no filename",
    ))
}

fn open_parent(
    root: &Path,
    root_device: u64,
    root_inode: u64,
    relative: &Path,
) -> io::Result<(File, File, CString)> {
    let root_fd = open_directory(root).map_err(|error| {
        io::Error::other(format!("registered Scratch root unavailable: {error}"))
    })?;
    let metadata = root_fd.metadata()?;
    if !metadata.is_dir() || metadata.dev() != root_device || metadata.ino() != root_inode {
        return Err(io::Error::other("registered Scratch root identity changed"));
    }
    let (parent, name) = open_parent_from(&root_fd, relative)?;
    Ok((root_fd, parent, name))
}

pub(crate) fn root_stage(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(".diskm-remove-"))
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(_, rest)| rest.starts_with("root-"))
}

fn protected_anchor(root: &File) -> io::Result<bool> {
    let metadata = root.metadata()?;
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_free(value: *mut libc::c_void) -> libc::c_int;
        }
        // The SDK defines ACL_TYPE_EXTENDED as 0x100. APFS reports ENOENT for no ACL.
        let acl = unsafe { acl_get_fd_np(root.as_raw_fd(), 0x100) };
        if !acl.is_null() {
            unsafe { acl_free(acl) };
            return Ok(false);
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT) {
            return Ok(false);
        }
    }
    Ok(
        (metadata.uid() == 0 || metadata.uid() == unsafe { libc::geteuid() })
            && (metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0),
    )
}

pub(crate) fn staging_root_protected(root: &Path) -> io::Result<bool> {
    protected_anchor(&open_directory(root)?)
}

fn verify_parent(root: &Path, relative: &Path, descriptor: &File) -> io::Result<()> {
    let parent = root.join(relative.parent().unwrap_or_else(|| Path::new("")));
    let path_metadata = fs::symlink_metadata(parent)?;
    let descriptor_metadata = descriptor.metadata()?;
    if !path_metadata.is_dir()
        || path_metadata.file_type().is_symlink()
        || (path_metadata.dev(), path_metadata.ino())
            != (descriptor_metadata.dev(), descriptor_metadata.ino())
    {
        return Err(io::Error::other("source parent identity changed"));
    }
    Ok(())
}

fn recovery(reason: &str) -> Outcome {
    Outcome::RecoveryRequired {
        stage_created: true,
        reason: reason.to_owned(),
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn open_child(parent_fd: libc::c_int, name: &OsStr) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_regular(parent_fd: libc::c_int, name: &std::ffi::CStr) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "selected path is not a regular file",
        ));
    }
    Ok(file)
}

fn validate_basename(value: &OsStr) -> io::Result<()> {
    let mut parts = Path::new(value).components();
    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "transaction stage must be a basename",
        ));
    }
    Ok(())
}

pub(crate) fn rename_exclusive(
    from: libc::c_int,
    old: &std::ffi::CStr,
    to: libc::c_int,
    new: &std::ffi::CStr,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from,
            old.as_ptr(),
            to,
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result =
        unsafe { libc::renameatx_np(from, old.as_ptr(), to, new.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn open_file_processes_until(path: &Path, deadline: Instant) -> io::Result<Vec<u32>> {
    #[cfg(target_os = "linux")]
    {
        open_pids_in_proc_until(Path::new("/proc"), path, Some(deadline))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "probe timeout"));
        }
        let Some(stdout) = run_lsof(
            default_lsof(),
            &["-nP", "-t", "--"],
            &[path],
            true,
            remaining,
        )?
        else {
            return Ok(Vec::new());
        };
        let pids: Vec<u32> = stdout
            .lines()
            .map(|l| l.parse::<u32>().map_err(io::Error::other))
            .collect::<io::Result<_>>()?;
        (!pids.is_empty())
            .then_some(pids)
            .ok_or_else(|| io::Error::other("lsof exited successfully without a process list"))
    }
}

pub(crate) fn open_file_processes_batch_until(
    paths: &[&Path],
    deadline: Instant,
) -> io::Result<Vec<Vec<u32>>> {
    #[cfg(target_os = "linux")]
    {
        open_pids_in_proc_batch_until(Path::new("/proc"), paths, Some(deadline))
    }
    #[cfg(not(target_os = "linux"))]
    {
        paths
            .iter()
            .map(|path| open_file_processes_until(path, deadline))
            .collect()
    }
}

pub(crate) fn bounded_probe_deadline(operation_deadline: Option<Instant>) -> Instant {
    let probe_deadline = Instant::now() + crate::time_windows::OPEN_FILE_PROBE_TIMEOUT;
    operation_deadline.map_or(probe_deadline, |deadline| deadline.min(probe_deadline))
}

/// Whether any process has a file or working directory at or under `path`.
/// A failed or timed-out probe is an error.
pub fn open_paths(path: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    return open_paths_any_with_timeout(&[path], crate::time_windows::OPEN_FILE_PROBE_TIMEOUT);
    #[cfg(not(target_os = "linux"))]
    open_paths_any_with(&[path], default_lsof())
}

fn proc_opt<T>(res: io::Result<T>) -> io::Result<Option<T>> {
    let ignore = [libc::ENOENT, libc::EACCES, libc::EPERM, libc::ESRCH];
    match res {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.raw_os_error().is_some_and(|c| ignore.contains(&c)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn check_proc_deadline(deadline: Option<Instant>) -> io::Result<()> {
    if deadline.is_some_and(|limit| Instant::now() >= limit) {
        Err(io::Error::new(io::ErrorKind::TimedOut, "probe timeout"))
    } else {
        Ok(())
    }
}

fn proc_match(entry: &[u8], prefix: &[u8]) -> bool {
    (prefix == b"/" && entry.starts_with(b"/"))
        || entry
            .strip_prefix(prefix)
            .is_some_and(|r| r.is_empty() || r.starts_with(b"/") || r == b" (deleted)")
}

fn common_prefix<'a>(slices: &[&'a [u8]]) -> &'a [u8] {
    let Some(&first) = slices.first() else {
        return b"";
    };
    let mut len = first.len();
    for s in &slices[1..] {
        len = len.min(s.len());
        let mut i = 0;
        while i < len && first[i] == s[i] {
            i += 1;
        }
        len = i;
    }
    &first[..len]
}

fn inspect_proc_pid_batch(
    dir: &Path,
    targets: &[(&[u8], Option<&[u8]>)],
    lcp: &[u8],
    hits: &mut [bool],
    deadline: Option<Instant>,
) -> io::Result<bool> {
    check_proc_deadline(deadline)?;
    let mut seen = false;
    let mut hit_count = 0usize;
    let mut check_entry = |entry: &[u8]| -> bool {
        if !lcp.is_empty() && !entry.starts_with(lcp) {
            return false;
        }
        for (idx, (raw, canon)) in targets.iter().enumerate() {
            if !hits[idx] && (proc_match(entry, raw) || canon.is_some_and(|c| proc_match(entry, c)))
            {
                hits[idx] = true;
                hit_count += 1;
            }
        }
        hit_count == targets.len()
    };
    for link in ["cwd", "root", "exe"] {
        check_proc_deadline(deadline)?;
        if let Some(target) = proc_opt(fs::read_link(dir.join(link)))? {
            seen = true;
            if check_entry(target.as_os_str().as_bytes()) {
                return Ok(true);
            }
        }
    }
    check_proc_deadline(deadline)?;
    if let Some(fds) = proc_opt(fs::read_dir(dir.join("fd")))? {
        seen = true;
        for entry in fds {
            check_proc_deadline(deadline)?;
            let Some(e) = proc_opt(entry)? else { continue };
            if let Some(target) = proc_opt(fs::read_link(e.path()))? {
                if check_entry(target.as_os_str().as_bytes()) {
                    return Ok(true);
                }
            }
        }
    }
    check_proc_deadline(deadline)?;
    if let Some(bytes) = proc_opt(fs::read(dir.join("maps")))? {
        seen = true;
        for line in bytes.split(|&b| b == b'\n') {
            check_proc_deadline(deadline)?;
            if let Some(p) = line
                .splitn(6, |&b| b == b' ')
                .nth(5)
                .map(<[u8]>::trim_ascii_start)
                .filter(|p| p.starts_with(b"/"))
            {
                if check_entry(p) {
                    return Ok(true);
                }
            }
        }
    }
    check_proc_deadline(deadline)?;
    Ok(seen)
}

/// Scan a Linux `/proc`-shaped tree for processes referencing `path` via
/// `cwd`, `root`, `exe`, `fd/*`, or `maps`. Fails closed on read/empty errors.
pub fn open_pids_in_proc(proc_root: &Path, path: &Path) -> io::Result<Vec<u32>> {
    open_pids_in_proc_until(proc_root, path, None)
}

/// Scan a Linux `/proc`-shaped tree once for all `paths`, returning matching PIDs per target.
pub fn open_pids_in_proc_batch(proc_root: &Path, paths: &[&Path]) -> io::Result<Vec<Vec<u32>>> {
    open_pids_in_proc_batch_until(proc_root, paths, None)
}

pub(crate) fn open_pids_in_proc_until(
    proc_root: &Path,
    path: &Path,
    deadline: Option<std::time::Instant>,
) -> io::Result<Vec<u32>> {
    let mut results = open_pids_in_proc_batch_until(proc_root, &[path], deadline)?;
    Ok(results.pop().unwrap_or_default())
}

pub(crate) fn open_pids_in_proc_batch_until(
    proc_root: &Path,
    paths: &[&Path],
    deadline: Option<std::time::Instant>,
) -> io::Result<Vec<Vec<u32>>> {
    check_proc_deadline(deadline)?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    fn trim(b: &[u8]) -> &[u8] {
        b.strip_suffix(b"/")
            .filter(|s| !s.is_empty())
            .map_or(b, trim)
    }
    let mut raw_slices: Vec<&[u8]> = Vec::with_capacity(paths.len());
    let mut canon_bufs: Vec<Option<std::path::PathBuf>> = Vec::with_capacity(paths.len());
    for path in paths {
        let raw = trim(path.as_os_str().as_bytes());
        if raw.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"));
        }
        raw_slices.push(raw);
        let canon = fs::canonicalize(path).ok();
        check_proc_deadline(deadline)?;
        canon_bufs.push(canon);
    }
    let targets: Vec<(&[u8], Option<&[u8]>)> = raw_slices
        .iter()
        .zip(canon_bufs.iter())
        .map(|(&raw, canon)| {
            let c = canon
                .as_deref()
                .map(|p| trim(p.as_os_str().as_bytes()))
                .filter(|b| *b != raw);
            (raw, c)
        })
        .collect();
    let mut all_prefixes: Vec<&[u8]> = Vec::with_capacity(targets.len() * 2);
    for (raw, canon) in &targets {
        all_prefixes.push(raw);
        if let Some(c) = canon {
            all_prefixes.push(c);
        }
    }
    let lcp = common_prefix(&all_prefixes);
    let (require_self, self_pid) = (proc_root == Path::new("/proc"), std::process::id());
    let mut pid_lists: Vec<Vec<u32>> = vec![Vec::new(); targets.len()];
    let mut hits = vec![false; targets.len()];
    let (mut readable, mut saw_self) = (0usize, false);
    for entry in fs::read_dir(proc_root)? {
        check_proc_deadline(deadline)?;
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        hits.fill(false);
        let seen = inspect_proc_pid_batch(&entry.path(), &targets, lcp, &mut hits, deadline)?;
        for (idx, hit) in hits.iter().enumerate() {
            if *hit {
                pid_lists[idx].push(pid);
            }
        }
        readable += usize::from(seen);
        saw_self |= seen && pid == self_pid;
    }
    check_proc_deadline(deadline)?;
    if readable == 0 || (require_self && !saw_self) {
        return Err(io::Error::other("proc scan read no process"));
    }
    Ok(pid_lists)
}

#[cfg(target_os = "macos")]
/// Unlike a global scan, an identified live owner must be fully observable.
pub fn owner_clear(pid: u32, path: &Path, deadline: Instant) -> bool {
    let limit = deadline.saturating_duration_since(Instant::now());
    let args = ["-nP", "-p", &pid.to_string(), "-Ffn"];
    run_lsof(default_lsof(), &args, &[path], false, limit).is_ok_and(|listing| {
        listing.is_some_and(|text| {
            text.starts_with(&format!("p{pid}\nfcwd\nn/"))
                && matches!(listing_busy(&text, &[path]), Ok(false))
        })
    })
}

#[cfg(not(target_os = "linux"))]
fn default_lsof() -> &'static Path {
    Path::new("/usr/sbin/lsof")
}

fn unescape_lsof(s: &[u8]) -> Vec<u8> {
    let (mut out, mut i) = (Vec::with_capacity(s.len()), 0);
    while i < s.len() {
        let b = if s[i] == b'\\' && i + 1 < s.len() {
            i += 2;
            match s[i - 1] {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'x' if i + 2 <= s.len() => {
                    let hex = std::str::from_utf8(&s[i..i + 2]).unwrap_or("");
                    u8::from_str_radix(hex, 16)
                        .inspect(|_| i += 2)
                        .unwrap_or(b'x')
                }
                c => c,
            }
        } else {
            i += 1;
            s[i - 1]
        };
        out.push(b);
    }
    out
}

pub fn open_paths_any(paths: &[&Path]) -> io::Result<bool> {
    open_paths_any_with_timeout(paths, crate::time_windows::OPEN_FILE_PROBE_TIMEOUT)
}

/// Probe all paths against one absolute end time.
pub fn open_paths_any_with_timeout(paths: &[&Path], timeout: Duration) -> io::Result<bool> {
    open_paths_any_until(paths, Instant::now() + timeout)
}

pub(crate) fn open_paths_any_until(paths: &[&Path], deadline: Instant) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let lists = open_pids_in_proc_batch_until(Path::new("/proc"), paths, Some(deadline))?;
        Ok(lists.iter().any(|pids| !pids.is_empty()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "probe timeout"));
        }
        open_paths_any_with_limit(paths, default_lsof(), remaining)
    }
}

/// As `open_paths_any`, with the `lsof` executable named. The listing must parse.
pub fn open_paths_any_with(paths: &[&Path], lsof: &Path) -> io::Result<bool> {
    open_paths_any_with_limit(paths, lsof, crate::time_windows::OPEN_FILE_PROBE_TIMEOUT)
}

pub fn open_paths_any_with_limit(
    paths: &[&Path],
    lsof: &Path,
    timeout: Duration,
) -> io::Result<bool> {
    let Some(listing) = run_lsof(lsof, &["-nP", "-F", "n"], paths, false, timeout)? else {
        return Err(io::Error::other("lsof listed nothing"));
    };
    listing_busy(&listing, paths)
}

fn listing_busy(listing: &str, paths: &[&Path]) -> io::Result<bool> {
    let (mut found, mut processes) = (false, false);
    for line in listing.lines() {
        let ([field, name @ ..], true) = (
            line.as_bytes(),
            line.as_bytes().first().is_some_and(u8::is_ascii_alphabetic),
        ) else {
            return Err(io::Error::other("unparsable lsof listing"));
        };
        processes |= *field == b'p';
        let dec = (*field == b'n' && name.contains(&b'\\')).then(|| unescape_lsof(name));
        let name = dec.as_deref().unwrap_or(name);
        // lsof prints /var/... for /private/var/... (the per-user temp dir).
        found |= *field == b'n'
            && paths.iter().any(|path| {
                let full = path.as_os_str().as_encoded_bytes();
                let short = full.strip_prefix(b"/private").unwrap_or(full);
                [full, short].iter().any(|prefix| {
                    name.get(..prefix.len())
                        .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
                        && matches!(name.get(prefix.len()), None | Some(b'/' | b' '))
                })
            });
    }
    processes
        .then_some(found)
        .ok_or_else(|| io::Error::other("lsof listing has no process"))
}

/// Run a command to completion within `limit`, draining stdout and stderr
/// concurrently so a large listing cannot fill a pipe and stall the child.
/// The whole collection is bounded by `limit`: a descendant that keeps a pipe
/// open after the command exits is killed with its process group, never waited
/// on.
pub fn run_capture(
    command: &mut Command,
    input: Option<String>,
    limit: Duration,
) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn()?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || stdin.write_all(text.as_bytes()));
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let drain = |stream: Option<Box<dyn Read + Send>>, is_stdout: bool| {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = match stream {
                Some(mut stream) => stream.read_to_end(&mut bytes).map(|_| bytes),
                None => Ok(bytes),
            };
            let _ = sender.send((is_stdout, read));
        });
    };
    drain(child.stdout.take().map(|s| Box::new(s) as _), true);
    drain(child.stderr.take().map(|s| Box::new(s) as _), false);
    drop(sender);
    let group = child.id() as libc::pid_t;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > limit {
            unsafe { libc::killpg(group, libc::SIGKILL) };
            child.wait()?;
            return Err(io::Error::new(io::ErrorKind::TimedOut, "probe timeout"));
        }
        std::thread::sleep(crate::time_windows::PROBE_POLL);
    };
    let (mut out, mut err) = (None, None);
    while out.is_none() || err.is_none() {
        match receiver.recv_timeout(limit.saturating_sub(started.elapsed())) {
            Ok((true, bytes)) => out = Some(bytes?),
            Ok((false, bytes)) => err = Some(bytes?),
            Err(_) => {
                unsafe { libc::killpg(group, libc::SIGKILL) };
                return Err(io::Error::new(io::ErrorKind::TimedOut, "probe timeout"));
            }
        }
    }
    Ok((status, out.unwrap_or_default(), err.unwrap_or_default()))
}

/// Standard output of a complete `lsof` run (exit status 0; warnings on
/// stderr alone are fine). Exit status 1 with nothing at all on either stream
/// means it found nothing. Any other outcome, including a listing beside a
/// failing status, is an error: a partial listing proves nothing about a path
/// it omits.
fn lsof_stderr_ok(stderr: &[u8], targets: &[&Path]) -> bool {
    let mut ok_warn = false;
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .all(|l| {
            if l.is_empty() || (ok_warn && l == "Output information may be incomplete.") {
                return true;
            }
            let overlap = l.rsplit_once("file system ").is_some_and(|(_, m)| {
                use crate::scratch_expired::held_under;
                let m = Path::new(m);
                targets.iter().any(|t| held_under(t, m) || held_under(m, t))
            });
            ok_warn = l.contains("stat()") && l.contains("file system") && !overlap;
            ok_warn
        })
}

fn run_lsof(
    lsof: &Path,
    args: &[&str],
    targets: &[&Path],
    scoped: bool,
    timeout: Duration,
) -> io::Result<Option<String>> {
    let mut cmd = Command::new(lsof);
    cmd.args(args)
        .args(targets.iter().take(usize::from(scoped)));
    let (status, stdout, stderr) = run_capture(&mut cmd, None, timeout)?;
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    if status.success() && !stdout.is_empty() && lsof_stderr_ok(&stderr, targets) {
        return Ok(Some(stdout));
    }
    if status.code() == Some(1) && stdout.is_empty() && stderr.is_empty() {
        return Ok(None);
    }
    Err(io::Error::other(format!(
        "lsof failed: {}",
        String::from_utf8_lossy(&stderr).trim()
    )))
}

/// Rename without replacing anything at `to`; fails if `to` exists.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let (old, new) = (
        CString::new(from.as_os_str().as_bytes()).map_err(io::Error::other)?,
        CString::new(to.as_os_str().as_bytes()).map_err(io::Error::other)?,
    );
    rename_exclusive(libc::AT_FDCWD, &old, libc::AT_FDCWD, &new)
}
