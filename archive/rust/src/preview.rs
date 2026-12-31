use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const CHECKPOINT_MAX_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn registered_scratch() -> io::Result<(PathBuf, u64)> {
    let root = crate::verified_scratch_volume(None, false)?
        .ok_or_else(|| io::Error::other("registered Scratch volume is unavailable"))?;
    if root.to_str().is_none()
        || !root.is_absolute()
        || root == Path::new("/")
        || fs::canonicalize(&root)? != root
    {
        return Err(io::Error::other("invalid registered Scratch root"));
    }
    let info = fs::symlink_metadata(&root)?;
    if !info.is_dir() {
        return Err(io::Error::other(
            "registered Scratch root is not a directory",
        ));
    }
    Ok((root, info.dev()))
}

pub(crate) fn check_path(root: &Path, path: &Path, device: u64) -> Option<&'static str> {
    let Ok(relative) = path.strip_prefix(root) else {
        return Some("kept:outside-scratch");
    };
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Some("kept:invalid-path");
    }
    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(info) if info.is_symlink() => return Some("kept:symlink"),
            Ok(info) if info.dev() != device => return Some("kept:filesystem-boundary"),
            Ok(info) if !info.is_file() && !info.is_dir() => return Some("kept:unsupported-path"),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Some("missing"),
            Err(_) => return Some("deferred:metadata"),
        }
    }
    None
}

fn marker_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn repository_ancestor(root: &Path, first: &Path) -> Option<&'static str> {
    // Partial discovery may miss repository markers even after seeing old files.
    for ancestor in first
        .ancestors()
        .take_while(|ancestor| ancestor.starts_with(root))
    {
        let is_repository = marker_exists(&ancestor.join(".git")).and_then(|found| {
            if found || !marker_exists(&ancestor.join("HEAD"))? {
                Ok(found)
            } else {
                marker_exists(&ancestor.join("objects"))
            }
        });
        match is_repository {
            Ok(true) => return Some("kept:repository-use-worktree-route"),
            Ok(false) => {}
            Err(_) => return Some("deferred:repository-metadata"),
        }
    }
    None
}

pub(crate) fn current_cutoff(min_hours: u32) -> io::Result<i64> {
    let min_hours =
        crate::time_windows::validate_automatic_min_hours(min_hours).map_err(io::Error::other)?;
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs(),
    )
    .map_err(io::Error::other)?;
    Ok(now - i64::from(min_hours) * 3600)
}

pub(crate) fn write_checkpoint(path: &Path, checkpoint: &impl Serialize) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::other("resume checkpoint path must be absolute"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("resume checkpoint requires an existing parent"))?;
    let parent = fs::canonicalize(parent)?;
    if !parent.is_dir() {
        return Err(io::Error::other(
            "resume checkpoint parent is not a directory",
        ));
    }
    let target = parent.join(
        path.file_name()
            .ok_or_else(|| io::Error::other("resume checkpoint filename is missing"))?,
    );
    if fs::symlink_metadata(&target).is_ok_and(|metadata| !metadata.file_type().is_file()) {
        return Err(io::Error::other(
            "resume checkpoint target is not a regular file",
        ));
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let temp = parent.join(format!(
        ".{}.tmp-{}-{nonce}",
        target.file_name().unwrap().to_string_lossy(),
        std::process::id()
    ));
    let bytes = serde_json::to_vec(checkpoint).map_err(io::Error::other)?;
    if bytes.len() as u64 > CHECKPOINT_MAX_BYTES {
        return Err(io::Error::other(
            "updated resume checkpoint exceeds the size limit; previous checkpoint was preserved",
        ));
    }
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp, &target)?;
        File::open(&parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
