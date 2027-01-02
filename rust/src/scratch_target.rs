//! Shared mounted-usage, deletion-audit, and independent-media safety helpers.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "../tests/unit/scratch_batch.rs"]
mod scratch_batch;

pub(crate) fn measure_usage(path: &Path, device: u64) -> io::Result<u64> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.dev() != device {
        return Err(io::Error::other("managed root identity changed"));
    }
    if crate::scratch_lease::is_temp_root(path) || path.ends_with(".cache") {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let opened = directory.metadata()?;
        if (opened.dev(), opened.ino()) != (device, metadata.ino()) {
            return Err(io::Error::other("managed temp root identity changed"));
        }
        let mut volume = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::fstatvfs(directory.as_raw_fd(), volume.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let volume = unsafe { volume.assume_init() };
        let bytes =
            volume.f_blocks.saturating_sub(volume.f_bfree) as u128 * volume.f_frsize as u128;
        return u64::try_from(bytes).map_err(io::Error::other);
    }
    #[cfg(target_os = "linux")]
    {
        crate::volume_linux::mounted_usage(path, device, metadata.ino(), None).map(|(_, used)| used)
    }
    #[cfg(target_os = "macos")]
    {
        crate::volume_macos::mounted_usage(path, device, metadata.ino(), None).map(|(_, used)| used)
    }
}

pub(crate) fn deletion_log_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("DISK_MAGICIAN_DELETION_LOG").filter(|p| !p.is_empty()) {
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
    let Some((path, row)) = pending.take() else {
        return Ok(());
    };
    if let Err(error) = append_audit(&path, &row, replay) {
        *pending = Some((path, row));
        return Err(error);
    }
    Ok(())
}

fn append_audit(path: &Path, row: &str, replay: bool) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut log = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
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
        if let Some(previous) = partial {
            if let Some(suffix) = row.as_bytes().strip_prefix(previous.as_slice()) {
                log.write_all(suffix)?;
                existing.insert(row.as_bytes().to_vec());
            } else {
                log.write_all(b"\n")?;
            }
        }
    }
    if !existing.contains(row.as_bytes()) {
        log.write_all(row.as_bytes())?;
    }
    log.sync_all()
}

/// Recheck that one original media path, possibly staged at `actual`, is still
/// a safe independent output under a registered Scratch media root.
pub(crate) fn check_media(
    root: &Path,
    original: &Path,
    actual: &Path,
    deadline: std::time::Instant,
) -> Result<(), &'static str> {
    if !root.is_absolute() || !original.is_absolute() || !actual.is_absolute() {
        return Err("kept:independent-media-identity");
    }
    let relative = original
        .strip_prefix(root)
        .map_err(|_| "kept:independent-media-escape")?;
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err("kept:independent-media-escape");
    }
    let home = std::env::var_os("HOME").ok_or("deferred:home-unavailable")?;
    let media_roots = crate::scratch_expired::independent_media_roots(Path::new(&home), root)
        .map_err(|_| "deferred:independent-media-config")?;
    if !media_roots.iter().any(|media| original.starts_with(media)) {
        return Err("kept:independent-media-root");
    }
    check_media_path(root, relative, actual, &media_roots, deadline)
}

fn check_media_path(
    root: &Path,
    relative: &Path,
    actual: &Path,
    media_roots: &[PathBuf],
    deadline: std::time::Instant,
) -> Result<(), &'static str> {
    let path = root.join(relative);
    let state = crate::job_receipt::state_dir(None).map_err(|_| "deferred:evidence-holds")?;
    let holds =
        crate::job_receipt::read_json_if_exists::<std::collections::HashMap<PathBuf, String>>(
            &state.join("evidence-holds.json"),
            16 * 1024 * 1024,
        )
        .map_err(|_| "deferred:evidence-holds")?;
    if holds.is_some_and(|entries| {
        entries.keys().any(|held| {
            crate::scratch_expired::held_under(&path, held)
                || crate::scratch_expired::held_under(held, &path)
        })
    }) {
        return Err("kept:pr-evidence");
    }
    match crate::scratch_file_transaction::open_file_processes_until(actual, deadline) {
        Ok(pids) if pids.is_empty() => {}
        Ok(_) => return Err("kept:open-file"),
        Err(_) => return Err("deferred:open-probe"),
    }
    let media_root = media_roots
        .iter()
        .filter(|candidate| path.starts_with(candidate))
        .max_by_key(|candidate| candidate.components().count())
        .ok_or("kept:independent-media-root")?;
    match crate::scratch_lease::live_cwd_in(media_root) {
        Ok(false) => {}
        Ok(true) => return Err("kept:live-working-directory"),
        Err(_) => return Err("deferred:working-directory-check"),
    }
    for ancestor in path.ancestors().take_while(|p| *p != root) {
        let staged = (ancestor == path && actual != path).then_some(actual);
        match crate::scratch_lease::legacy_lease(ancestor, staged, true) {
            Ok(None) => {}
            Ok(Some(_)) => return Err("kept:live-or-unknown-owner"),
            Err(_) => return Err("deferred:lease-unavailable"),
        }
    }
    let check_path = if actual == path {
        &path
    } else {
        path.parent().ok_or("kept:independent-media-escape")?
    };
    let canonical = check_path
        .canonicalize()
        .map_err(|_| "deferred:identity-unavailable")?;
    if !canonical.starts_with(media_root) {
        return Err("kept:independent-media-escape");
    }
    let root_dev = fs::symlink_metadata(root)
        .map_err(|_| "deferred:identity-unavailable")?
        .dev();
    let mut current = root.to_path_buf();
    let mut directories = std::collections::HashSet::new();
    for component in check_path
        .strip_prefix(root)
        .map_err(|_| "kept:independent-media-escape")?
        .components()
    {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err("kept:independent-media-escape");
        }
        current.push(component);
        let part = fs::symlink_metadata(&current).map_err(|_| "deferred:identity-unavailable")?;
        if part.file_type().is_symlink() || part.dev() != root_dev {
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
    let metadata = fs::symlink_metadata(actual).map_err(|_| "deferred:identity-unavailable")?;
    if !metadata.is_file() || metadata.dev() != root_dev {
        return Err("kept:independent-media-identity");
    }
    if metadata.nlink() != 1 {
        return Err("kept:hardlink");
    }
    if crate::scratch_lease::moved_bundle(root, &directories)
        .map_err(|_| "deferred:lease-unavailable")?
    {
        return Err("kept:atomic-build");
    }
    if !crate::scratch_sweep::disposable_output(relative) {
        return Err("kept:independent-media-type");
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err("kept:independent-media-identity");
    }
    if std::time::Instant::now() >= deadline {
        return Err("deferred:open-probe");
    }
    Ok(())
}
