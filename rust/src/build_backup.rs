//! Verify an operator-provided private recovery directory for one Scratch run.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const MANIFEST: &str = "contents.json";
const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;

/// Verify every curated manifest entry in both the exact run and backup.
/// Returns SHA-256 of the manifest bytes for the caller's apply-time recheck.
pub fn verify(source: &Path, backup_dir: &Path) -> io::Result<String> {
    let source_meta = fs::symlink_metadata(source)?;
    let backup_meta = fs::symlink_metadata(backup_dir)?;
    if !source.is_absolute()
        || !backup_dir.is_absolute()
        || !source_meta.is_dir()
        || source_meta.file_type().is_symlink()
        || !backup_meta.is_dir()
        || backup_meta.file_type().is_symlink()
        || backup_meta.uid() != unsafe { libc::geteuid() }
        || backup_meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other("backup must be a private real directory"));
    }
    let source = source.canonicalize()?;
    let backup = backup_dir.canonicalize()?;
    if source.starts_with(&backup) || backup.starts_with(&source) {
        return Err(io::Error::other(
            "backup and run must be separate directories",
        ));
    }
    let manifest_path = backup.join(MANIFEST);
    let manifest_meta = fs::symlink_metadata(&manifest_path)?;
    if !manifest_meta.is_file()
        || manifest_meta.file_type().is_symlink()
        || manifest_meta.nlink() != 1
        || manifest_meta.uid() != unsafe { libc::geteuid() }
        || manifest_meta.len() > MAX_MANIFEST_BYTES
    {
        return Err(io::Error::other(
            "contents.json must be a bounded regular file",
        ));
    }
    let bytes = fs::read(&manifest_path)?;
    let entries: BTreeMap<String, (u64, String)> =
        serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if entries.is_empty() {
        return Err(io::Error::other("backup manifest is empty"));
    }
    for (relative, (size, expected)) in entries {
        let relative = Path::new(&relative);
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            || expected.len() != 64
            || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(io::Error::other("invalid backup manifest entry"));
        }
        let original = checked_file(&source, relative)?;
        let backup_file = checked_file(&backup, relative)?;
        for file in [original, backup_file] {
            if fs::metadata(&file)?.len() != size || sha256_file(file)? != expected {
                return Err(io::Error::other(format!(
                    "backup mismatch for {}",
                    relative.display()
                )));
            }
        }
    }
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn checked_file(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("unsafe backup path"));
        };
        current.push(name);
        let metadata = fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink() {
            return Err(io::Error::other("backup entries cannot traverse symlinks"));
        }
    }
    let metadata = fs::symlink_metadata(&current)?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other(
            "backup entries must be singly-linked regular files",
        ));
    }
    Ok(current)
}

fn sha256_file(path: PathBuf) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
