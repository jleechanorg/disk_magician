use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use std::process::Command;
pub(crate) fn user_temp_root() -> io::Result<Option<PathBuf>> {
    if let Some(root) = std::env::var_os("DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE") {
        return Ok(existing_canonical(&PathBuf::from(root)));
    }
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let output = Command::new("getconf")
        .arg("DARWIN_USER_TEMP_DIR")
        .output()?;
    if !output.status.success() {
        return Ok(None);
    }
    let root = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    Ok(existing_canonical(Path::new(root.trim())))
}

/// macOS keeps the legacy `~/scratch` on the Data volume, outside the registered
/// Scratch volume, so it is swept like the other temporary roots (operator
/// decision 2026-12-13). A symlink, such as one to the volume, is not a root.
pub(crate) fn home_scratch_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("DISK_MAGICIAN_HOME_SCRATCH_OVERRIDE") {
        return existing_canonical(&PathBuf::from(root));
    }
    let path = PathBuf::from(std::env::var_os("HOME")?).join("scratch");
    // A volume mounted here is not the Data-volume directory this root means.
    let home_dev = fs::metadata(path.parent()?).ok()?.dev();
    let real_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && m.dev() == home_dev);
    (cfg!(target_os = "macos") && real_dir).then(|| existing_canonical(&path))?
}

fn existing_canonical(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path == Path::new("/") || !path.is_dir() {
        return None;
    }
    fs::canonicalize(path).ok().filter(|path| path.is_dir())
}
