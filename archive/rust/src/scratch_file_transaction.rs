//! File identity, process inspection, and bounded command helpers.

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

/// Remove one previously qualified pack after binding its unique recovery stage.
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
    if operation_deadline.is_some_and(|limit| Instant::now() >= limit) {
        return Ok(Outcome::DeferredCheck {
            reason: "deadline".into(),
        });
    }
    let anchor = open_directory(root)?;
    let metadata = anchor.metadata()?;
    if !metadata.is_dir() || (metadata.dev(), metadata.ino()) != root_identity {
        return Err(io::Error::other("registered Scratch root identity changed"));
    }
    if !protected_anchor(&anchor)? {
        return Ok(Outcome::Unsupported {
            reason: "unsafe-staging-root".into(),
        });
    }
    if expected.device != root_identity.0 || expected.link_count != 1 {
        return Ok(Outcome::Unsupported {
            reason: "only nominated single-link files on the Scratch device are supported".into(),
        });
    }
    let (parent, original) = match open_parent_from(&anchor, relative) {
        Ok(pair) => pair,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::AlreadyAbsent),
        Err(error) => return Err(error),
    };
    let source = match open_regular(parent.as_raw_fd(), &original) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::AlreadyAbsent),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(Outcome::PermissionDenied);
        }
        Err(error) => return Err(error),
    };
    if FileIdentity::read(&source.metadata()?) != expected {
        return Ok(Outcome::Changed);
    }
    drop(source);
    verify_parent(root, relative, &parent)?;

    let stage = CString::new(stage_name.as_bytes())?;
    if unsafe { libc::mkdirat(anchor.as_raw_fd(), stage.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let private = match open_private(anchor.as_raw_fd(), stage_name) {
        Ok(file) => file,
        Err(error) => {
            let _ = remove_stage_dir(&anchor, &stage);
            return Err(error);
        }
    };
    let stage_meta = private.metadata()?;
    if let Err(error) = bind_stage((stage_meta.dev(), stage_meta.ino())) {
        let _ = remove_stage_dir(&anchor, &stage);
        return Err(error);
    }
    if let Err(error) =
        rename_exclusive(parent.as_raw_fd(), &original, private.as_raw_fd(), c"item")
    {
        let _ = remove_stage_dir(&anchor, &stage);
        return Ok(match error.kind() {
            io::ErrorKind::NotFound => Outcome::AlreadyAbsent,
            io::ErrorKind::PermissionDenied => Outcome::PermissionDenied,
            _ => Outcome::RecoveryRequired {
                stage_created: false,
                reason: format!("cannot stage entry: {error}"),
            },
        });
    }
    if let Err(error) = parent.sync_all().and_then(|()| private.sync_all()) {
        return Ok(
            restore_private(&anchor, &parent, &private, &stage, &original).map_or_else(
                |restore| Outcome::RecoveryRequired {
                    stage_created: true,
                    reason: restore.to_string(),
                },
                |()| Outcome::DeferredCheck {
                    reason: format!("cannot sync staged entry: {error}"),
                },
            ),
        );
    }
    let staged = open_regular(private.as_raw_fd(), c"item")?;
    let staged_meta = staged.metadata()?;
    let captured = FileIdentity::read(&staged_meta);
    if !expected.matches_after_rename(captured) {
        let _ = restore_private(&anchor, &parent, &private, &stage, &original);
        return Ok(Outcome::RestoredMismatch);
    }
    drop(staged);
    let staged_path = root.join(stage_name).join("item");
    let pids =
        match open_file_processes_until(&staged_path, bounded_probe_deadline(operation_deadline)) {
            Ok(pids) => pids
                .into_iter()
                .filter(|pid| *pid != std::process::id())
                .collect::<Vec<_>>(),
            Err(error) => {
                let _ = restore_private(&anchor, &parent, &private, &stage, &original);
                return Ok(Outcome::DeferredCheck {
                    reason: error.to_string(),
                });
            }
        };
    if !pids.is_empty() {
        let _ = restore_private(&anchor, &parent, &private, &stage, &original);
        return Ok(Outcome::DeferredOpen { open_pids: pids });
    }
    let checked = verify_parent(root, relative, &parent)
        .and_then(|()| open_regular(private.as_raw_fd(), c"item"))
        .and_then(|file| file.metadata());
    let Ok(final_meta) = checked else {
        let _ = restore_private(&anchor, &parent, &private, &stage, &original);
        return Ok(Outcome::RestoredMismatch);
    };
    if FileIdentity::read(&final_meta) != captured {
        let _ = restore_private(&anchor, &parent, &private, &stage, &original);
        return Ok(Outcome::RestoredMismatch);
    }
    if unsafe { libc::unlinkat(private.as_raw_fd(), c"item".as_ptr(), 0) } != 0 {
        return Ok(Outcome::RecoveryRequired {
            stage_created: true,
            reason: format!("unlink failed: {}", io::Error::last_os_error()),
        });
    }
    let allocated_bytes = final_meta.blocks().saturating_mul(512);
    let parent_synced = private.sync_all().is_ok()
        && remove_stage_dir(&anchor, &stage).is_ok()
        && anchor.sync_all().is_ok();
    Ok(Outcome::Removed {
        allocated_bytes,
        parent_synced,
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

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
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

/// Query open descriptors on the verified Scratch filesystem, never walk it
/// with +D. Keep an FD on the mount so an empty listing is still an error.
#[cfg(target_os = "macos")]
pub(crate) fn open_on_mount(root: &Path, paths: &[&Path], timeout: Duration) -> io::Result<bool> {
    let _mount = File::open(root)?;
    let mount = root
        .to_str()
        .ok_or_else(|| io::Error::other("invalid mount"))?;
    let listing = run_lsof(
        default_lsof(),
        &["-nP", "-F", "n", "+f", "--", mount],
        paths,
        false,
        timeout,
    )?
    .ok_or_else(|| io::Error::other("lsof listed nothing on Scratch"))?;
    listing_busy(&listing, paths)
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
    capture_stream(command, input, limit, None)
}

/// Share subprocess deadlines and process-group cleanup with pinned recovery reads.
pub(crate) fn capture_stream(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limit: Duration,
    hash_size: Option<u64>,
) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    capture_configured(command, input, limit, hash_size)
}

pub(crate) fn capture_file(
    command: &mut Command,
    file: std::fs::File,
    limit: Duration,
) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    capture_configured(command.stdin(file), None, limit, None)
}

fn capture_configured(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limit: Duration,
    hash_size: Option<u64>,
) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    command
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
            let read = match (stream, hash_size.filter(|_| is_stdout)) {
                (Some(stream), Some(size)) => {
                    use sha2::{Digest, Sha256};
                    let mut hash = Sha256::new();
                    io::copy(&mut stream.take(size.saturating_add(1)), &mut hash).and_then(|n| {
                        if n != size {
                            return Err(io::Error::other("recovery size mismatch"));
                        }
                        Ok(format!("{:x}", hash.finalize()).into_bytes())
                    })
                }
                (Some(mut stream), _) => stream.read_to_end(&mut bytes).map(|_| bytes),
                (None, _) => Ok(bytes),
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
