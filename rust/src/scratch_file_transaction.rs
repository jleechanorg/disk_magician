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
    let item = BatchItem {
        relative,
        expected,
        stage_name,
        media: false,
        reviewed_sha256: None,
    };
    let mut outcomes = remove_batch(root, root_identity, &[item], operation_deadline, |b| {
        if let Some(&(_, id)) = b.first() {
            bind_stage(id)?;
        }
        Ok(())
    })?;
    Ok(outcomes
        .pop()
        .unwrap_or_else(|| recovery("missing transaction outcome")))
}

pub(crate) struct BatchItem<'a> {
    pub(crate) relative: &'a Path,
    pub(crate) expected: FileIdentity,
    pub(crate) stage_name: &'a OsStr,
    pub(crate) media: bool,
    pub(crate) reviewed_sha256: Option<&'a str>,
}

struct Staged<'a> {
    index: usize,
    item: &'a BatchItem<'a>,
    parent: File,
    private: File,
    original: CString,
    stage: CString,
    parent_id: (u64, u64),
    stage_id: (u64, u64),
    captured: Option<FileIdentity>,
}

/// Remove nominated single-link regular files using one open-file scan per batch.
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

fn stage_one<'a>(
    anchor: &File,
    root: &Path,
    root_dev: u64,
    index: usize,
    item: &'a BatchItem<'a>,
    deadline: Option<Instant>,
) -> io::Result<Result<Staged<'a>, Outcome>> {
    if deadline.is_some_and(|limit| Instant::now() >= limit) {
        return Ok(Err(Outcome::DeferredCheck {
            reason: "deadline".into(),
        }));
    }
    validate_basename(item.stage_name)?;
    if item.expected.device != root_dev || item.expected.link_count != 1 {
        let reason = "only nominated single-link files on the Scratch device are supported".into();
        return Ok(Err(Outcome::Unsupported { reason }));
    }
    let nf = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    let (parent, original) = match open_parent_from(anchor, item.relative) {
        Ok(res) => res,
        Err(e) if nf(&e) => return Ok(Err(Outcome::AlreadyAbsent)),
        Err(e) => return Err(e),
    };
    let source = match open_regular(parent.as_raw_fd(), &original) {
        Ok(f) => f,
        Err(e) if nf(&e) => return Ok(Err(Outcome::AlreadyAbsent)),
        Err(e) => return Err(e),
    };
    let source_id = FileIdentity::read(&source.metadata()?);
    drop(source);
    if !item.expected.matches(source_id) {
        return Ok(Err(Outcome::Changed));
    }
    if let Err(e) = verify_parent(root, item.relative, &parent) {
        return if nf(&e) {
            Ok(Err(Outcome::AlreadyAbsent))
        } else {
            Err(e)
        };
    }
    let stage = CString::new(item.stage_name.as_bytes())?;
    if unsafe { libc::mkdirat(anchor.as_raw_fd(), stage.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let private = open_private(anchor.as_raw_fd(), item.stage_name).inspect_err(|_| {
        unsafe { libc::unlinkat(anchor.as_raw_fd(), stage.as_ptr(), libc::AT_REMOVEDIR) };
    })?;
    let (pm, sm) = (parent.metadata()?, private.metadata()?);
    Ok(Ok(Staged {
        index,
        item,
        parent,
        private,
        original,
        stage,
        parent_id: (pm.dev(), pm.ino()),
        stage_id: (sm.dev(), sm.ino()),
        captured: None,
    }))
}

fn restore_or_recover(anchor: &File, e: &Staged<'_>, out: Outcome) -> Outcome {
    restore_private(anchor, &e.parent, &e.private, &e.stage, &e.original).map_or_else(
        |err| recovery(&format!("cannot restore captured entry: {err}")),
        |()| out,
    )
}

fn staged_meta_matches(private: &File, expected: FileIdentity) -> Option<fs::Metadata> {
    open_regular(private.as_raw_fd(), c"item")
        .and_then(|f| f.metadata())
        .ok()
        .filter(|m| expected.matches_after_rename(FileIdentity::read(m)))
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
    let anchor = open_directory(root)
        .map_err(|e| io::Error::other(format!("registered Scratch root unavailable: {e}")))?;
    let am = anchor.metadata()?;
    if !am.is_dir() || (am.dev(), am.ino()) != root_identity {
        return Err(io::Error::other("registered Scratch root identity changed"));
    }
    if !protected_anchor(&anchor)? {
        return Ok(vec![
            Outcome::Unsupported {
                reason: "unsafe-staging-root".into()
            };
            items.len()
        ]);
    }
    let unlink_stage =
        |s: &CString| unsafe { libc::unlinkat(anchor.as_raw_fd(), s.as_ptr(), libc::AT_REMOVEDIR) };
    let cleanup = |entries: &[Staged<'_>]| {
        for e in entries {
            unlink_stage(&e.stage);
        }
        let _ = anchor.sync_all();
    };
    let mut outcomes: Vec<Option<Outcome>> = vec![None; items.len()];
    let mut staged: Vec<Staged<'_>> = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match stage_one(
            &anchor,
            root,
            root_identity.0,
            index,
            item,
            operation_deadline,
        ) {
            Ok(Ok(s)) => staged.push(s),
            Ok(Err(o)) => outcomes[index] = Some(o),
            Err(e) => {
                cleanup(&staged);
                return Err(e);
            }
        }
    }
    if staged.is_empty() {
        return Ok(outcomes
            .into_iter()
            .map(|o| o.unwrap_or(Outcome::AlreadyAbsent))
            .collect());
    }
    anchor.sync_all()?;
    let bindings: Vec<_> = staged.iter().map(|e| (e.index, e.stage_id)).collect();
    if let Err(err) = bind_batch(&bindings) {
        cleanup(&staged);
        return Err(err);
    }
    let mut renamed = Vec::with_capacity(staged.len());
    for (pos, e) in staged.iter_mut().enumerate() {
        if let Err(err) = rename_exclusive(
            e.parent.as_raw_fd(),
            &e.original,
            e.private.as_raw_fd(),
            c"item",
        ) {
            unlink_stage(&e.stage);
            outcomes[e.index] = Some(match err.kind() {
                io::ErrorKind::NotFound => Outcome::AlreadyAbsent,
                io::ErrorKind::PermissionDenied => Outcome::PermissionDenied,
                _ => recovery(&format!("cannot stage entry: {err}")),
            });
            continue;
        }
        renamed.push(pos);
    }
    let mut parent_sync: std::collections::HashMap<(u64, u64), Option<String>> =
        std::collections::HashMap::new();
    for pos in renamed {
        let e = &mut staged[pos];
        let parent_err = parent_sync
            .entry(e.parent_id)
            .or_insert_with(|| e.parent.sync_all().err().map(|err| err.to_string()));
        if let Some(err) = parent_err.clone() {
            outcomes[e.index] = Some(restore_or_recover(
                &anchor,
                e,
                Outcome::DeferredCheck {
                    reason: format!("cannot sync parent directory: {err}"),
                },
            ));
            continue;
        }
        if let Err(err) = e.private.sync_all() {
            outcomes[e.index] = Some(restore_or_recover(
                &anchor,
                e,
                Outcome::DeferredCheck {
                    reason: format!("cannot sync staging directory: {err}"),
                },
            ));
            continue;
        }
        // Finish the expensive read before the final producer and opener
        // checks. Carry the post-rename identity, including ctime, to commit.
        let Some(meta) = staged_meta_matches(&e.private, e.item.expected) else {
            outcomes[e.index] = Some(restore_or_recover(&anchor, e, Outcome::RestoredMismatch));
            continue;
        };
        if let Some(digest) = e.item.reviewed_sha256 {
            let verified = (|| -> io::Result<bool> {
                use sha2::{Digest, Sha256};
                let mut file = open_regular(e.private.as_raw_fd(), c"item")?;
                let before = FileIdentity::read(&meta);
                let mut hash = Sha256::new();
                io::copy(&mut file, &mut hash)?;
                Ok(format!("{:x}", hash.finalize()) == digest
                    && FileIdentity::read(&file.metadata()?) == before
                    && staged_meta_matches(&e.private, e.item.expected)
                        .is_some_and(|m| FileIdentity::read(&m) == before))
            })();
            if !matches!(verified, Ok(true)) {
                outcomes[e.index] = Some(restore_or_recover(&anchor, e, Outcome::RestoredMismatch));
                continue;
            }
        }
        e.captured = Some(FileIdentity::read(&meta));
    }
    let captured: Vec<_> = staged.iter().filter(|e| e.captured.is_some()).collect();
    if captured.is_empty() {
        let _ = anchor.sync_all();
        return Ok(outcomes
            .into_iter()
            .map(|o| o.unwrap_or_else(|| recovery("missing batch outcome")))
            .collect());
    }
    let paths: Vec<_> = captured
        .iter()
        .map(|e| root.join(e.item.stage_name).join("item"))
        .collect();
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let probe_res = probe(&refs, bounded_probe_deadline(operation_deadline)).and_then(|lists| {
        if lists.len() != captured.len() {
            return Err(io::Error::other(format!(
                "open-file probe returned {} entries for {} paths",
                lists.len(),
                captured.len()
            )));
        }
        Ok(lists)
    });
    let (self_pid, mut removed) = (std::process::id(), Vec::new());
    for (i, e) in captured.into_iter().enumerate() {
        let defer = match &probe_res {
            Err(err) => Some(Outcome::DeferredCheck {
                reason: err.to_string(),
            }),
            Ok(lists) => {
                let pids: Vec<u32> = lists
                    .get(i)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&p| p != self_pid)
                    .collect();
                (!pids.is_empty()).then_some(Outcome::DeferredOpen { open_pids: pids })
            }
        };
        if let Some(out) = defer {
            outcomes[e.index] = Some(restore_or_recover(&anchor, e, out));
            continue;
        }
        let stage_item = Path::new(e.item.stage_name).join("item");
        // The source name is detached. Keep the hold lock through commit
        // and reject any change since hashing, including same-size rewrites.
        let _guard = if e.item.media {
            match crate::scratch_target::staged_media_guard(
                root,
                e.item.relative,
                &root.join(&stage_item),
                operation_deadline,
            ) {
                Ok(lock) => Some(lock),
                Err(reason) => {
                    outcomes[e.index] = Some(restore_or_recover(
                        &anchor,
                        e,
                        Outcome::DeferredCheck {
                            reason: reason.into(),
                        },
                    ));
                    continue;
                }
            }
        } else {
            None
        };
        let meta = (verify_parent(root, e.item.relative, &e.parent).is_ok()
            && verify_parent(root, &stage_item, &e.private).is_ok())
        .then(|| staged_meta_matches(&e.private, e.item.expected))
        .flatten()
        .filter(|m| Some(FileIdentity::read(m)) == e.captured);
        let Some(meta) = meta else {
            outcomes[e.index] = Some(restore_or_recover(&anchor, e, Outcome::RestoredMismatch));
            continue;
        };
        let allocated_bytes = meta.blocks().saturating_mul(512);
        if unsafe { libc::unlinkat(e.private.as_raw_fd(), c"item".as_ptr(), 0) } != 0 {
            let err = io::Error::last_os_error();
            outcomes[e.index] = Some(if err.kind() == io::ErrorKind::NotFound {
                unlink_stage(&e.stage);
                Outcome::AlreadyAbsent
            } else {
                recovery(&format!("unlink failed: {err}"))
            });
            continue;
        }
        let dir_ok = e.private.sync_all().is_ok()
            && (unlink_stage(&e.stage) == 0
                || io::Error::last_os_error().kind() == io::ErrorKind::NotFound);
        removed.push((e.index, allocated_bytes, dir_ok));
    }
    let anchor_synced = anchor.sync_all().is_ok();
    for (index, allocated_bytes, dir_ok) in removed {
        outcomes[index] = Some(Outcome::Removed {
            allocated_bytes,
            parent_synced: dir_ok && anchor_synced,
        });
    }
    Ok(outcomes
        .into_iter()
        .map(|o| o.unwrap_or_else(|| recovery("missing batch outcome")))
        .collect())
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

pub(crate) struct PinnedOrphan(File, File, CString);

impl PinnedOrphan {
    pub(crate) fn remove(self) -> io::Result<()> {
        if unsafe { libc::unlinkat(self.1.as_raw_fd(), c"item".as_ptr(), 0) } != 0
            && io::Error::last_os_error().kind() != io::ErrorKind::NotFound
        {
            return Err(io::Error::last_os_error());
        }
        remove_stage_dir(&self.0, &self.2)
    }
}

pub(crate) fn pin_orphaned_root_stage(
    root_path: &Path,
    id: (u64, u64),
    rel: &Path,
    stage_name: &OsStr,
    stage_ino: u64,
) -> io::Result<Option<PinnedOrphan>> {
    validate_basename(stage_name)?;
    if !root_stage(stage_name)
        || rel.as_os_str().is_empty()
        || !rel.components().all(|c| matches!(c, Component::Normal(_)))
        || rel.parent().is_none_or(|p| p.as_os_str().is_empty())
    {
        return Ok(None);
    }
    let root = open_directory(root_path)?;
    let rm = root.metadata()?;
    if !rm.is_dir() || (rm.dev(), rm.ino()) != id || !protected_anchor(&root)? {
        return Ok(None);
    }
    if !matches!(open_parent_from(&root, rel), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let stage = open_private(root.as_raw_fd(), stage_name)?;
    let sm = stage.metadata()?;
    if !sm.is_dir() || (sm.dev(), sm.ino()) != (id.0, stage_ino) {
        return Ok(None);
    }
    let dup = unsafe { libc::dup(stage.as_raw_fd()) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    let dir = unsafe { libc::fdopendir(dup) };
    if dir.is_null() {
        unsafe { libc::close(dup) };
        return Err(io::Error::last_os_error());
    }
    let mut only_item = true;
    while let Some(ent) = std::ptr::NonNull::new(unsafe { libc::readdir(dir) }) {
        let name = unsafe { std::ffi::CStr::from_ptr((*ent.as_ptr()).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." && name != b"item" {
            only_item = false;
            break;
        }
    }
    unsafe { libc::closedir(dir) };
    if !only_item
        || matches!(open_regular(stage.as_raw_fd(), c"item"), Err(e) if e.kind() != io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    Ok(Some(PinnedOrphan(
        root,
        stage,
        CString::new(stage_name.as_bytes())?,
    )))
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

#[cfg(not(target_os = "linux"))]
pub(crate) fn scoped_lsof(paths: &[&Path], deadline: Instant) -> io::Result<Option<String>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "probe timeout"));
    }
    run_lsof(default_lsof(), &["-nP", "-t", "--"], paths, true, remaining)
}

pub(crate) fn open_file_processes_until(path: &Path, deadline: Instant) -> io::Result<Vec<u32>> {
    #[cfg(target_os = "linux")]
    {
        open_pids_in_proc_until(Path::new("/proc"), path, Some(deadline))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Some(stdout) = scoped_lsof(&[path], deadline)? else {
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
        // Only an unambiguous no-match clears the batch. Mixed listings and
        // failed probes still require individual checks within the same deadline.
        if paths.len() > 1 && matches!(scoped_lsof(paths, deadline), Ok(None)) {
            return Ok(vec![Vec::new(); paths.len()]);
        }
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
    slices[1..].iter().fold(first, |acc, s| {
        let n = acc.iter().zip(*s).take_while(|(a, b)| a == b).count();
        &acc[..n]
    })
}

fn inspect_proc_pid_batch(
    dir: &Path,
    targets: &[(&[u8], Option<&[u8]>)],
    lcp: &[u8],
    hits: &mut [bool],
    deadline: Option<Instant>,
) -> io::Result<bool> {
    check_proc_deadline(deadline)?;
    let (mut seen, mut hit_count) = (false, 0usize);
    let mut check = |entry: &[u8]| {
        if !lcp.is_empty() && !entry.starts_with(lcp) {
            return false;
        }
        for (i, (raw, canon)) in targets.iter().enumerate() {
            if !hits[i] && (proc_match(entry, raw) || canon.is_some_and(|c| proc_match(entry, c))) {
                hits[i] = true;
                hit_count += 1;
            }
        }
        hit_count == targets.len()
    };
    for link in ["cwd", "root", "exe"] {
        check_proc_deadline(deadline)?;
        if let Some(t) = proc_opt(fs::read_link(dir.join(link)))? {
            seen = true;
            if check(t.as_os_str().as_bytes()) {
                return Ok(true);
            }
        }
    }
    check_proc_deadline(deadline)?;
    if let Some(fds) = proc_opt(fs::read_dir(dir.join("fd")))? {
        seen = true;
        for entry in fds {
            check_proc_deadline(deadline)?;
            if let Some(e) = proc_opt(entry)? {
                if let Some(t) = proc_opt(fs::read_link(e.path()))? {
                    if check(t.as_os_str().as_bytes()) {
                        return Ok(true);
                    }
                }
            }
        }
    }
    check_proc_deadline(deadline)?;
    if let Some(bytes) = proc_opt(fs::read(dir.join("maps")))? {
        seen = true;
        for line in bytes.split(|&b| b == b'\n') {
            check_proc_deadline(deadline)?;
            let p = line
                .splitn(6, |&b| b == b' ')
                .nth(5)
                .map(<[u8]>::trim_ascii_start);
            if p.is_some_and(|p| p.starts_with(b"/") && check(p)) {
                return Ok(true);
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
    Ok(open_pids_in_proc_batch_until(proc_root, &[path], deadline)?
        .pop()
        .unwrap_or_default())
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
    let mut pairs = Vec::with_capacity(paths.len());
    for path in paths {
        let raw = trim(path.as_os_str().as_bytes());
        if raw.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"));
        }
        let canon = fs::canonicalize(path).ok();
        check_proc_deadline(deadline)?;
        pairs.push((raw, canon));
    }
    let targets: Vec<_> = pairs
        .iter()
        .map(|(raw, canon)| {
            let c = canon
                .as_deref()
                .map(|p| trim(p.as_os_str().as_bytes()))
                .filter(|b| *b != *raw);
            (*raw, c)
        })
        .collect();
    let prefixes: Vec<_> = targets
        .iter()
        .flat_map(|(r, c)| std::iter::once(*r).chain(*c))
        .collect();
    let lcp = common_prefix(&prefixes);
    let (require_self, self_pid) = (proc_root == Path::new("/proc"), std::process::id());
    let (mut pid_lists, mut hits) = (vec![Vec::new(); targets.len()], vec![false; targets.len()]);
    let (mut readable, mut saw_self) = (0usize, false);
    for entry in fs::read_dir(proc_root)? {
        check_proc_deadline(deadline)?;
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        hits.fill(false);
        let seen = inspect_proc_pid_batch(&entry.path(), &targets, lcp, &mut hits, deadline)?;
        for (list, hit) in pid_lists.iter_mut().zip(&hits) {
            if *hit {
                list.push(pid);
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
    capture_bytes(command, input.map(String::into_bytes), limit)
}

pub(crate) fn capture_bytes(
    command: &mut Command,
    input: Option<Vec<u8>>,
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
        std::thread::spawn(move || stdin.write_all(&text));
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
    cmd.args(args).args(if scoped { targets } else { &[] });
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
