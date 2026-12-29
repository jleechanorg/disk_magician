//! Verify an operator-provided private recovery directory for one Scratch run.

use crate::scratch_file_transaction::FileIdentity;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};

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
        || !backup_meta.is_dir()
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
        || manifest_meta.nlink() != 1
        || manifest_meta.uid() != unsafe { libc::geteuid() }
        || manifest_meta.len() > MAX_MANIFEST_BYTES
    {
        return Err(io::Error::other(
            "contents.json must be a bounded regular file",
        ));
    }
    let bytes = crate::job_receipt::read_bounded(&manifest_path, MAX_MANIFEST_BYTES)?;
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
        for root in [&source, &backup] {
            let path = root.join(relative);
            if path.canonicalize()? != path {
                return Err(io::Error::other("backup path crosses a symlink"));
            }
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)?;
            let meta = file.metadata()?;
            let mut hash = Sha256::new();
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.len() != size
                || io::copy(&mut file, &mut hash)? != size
                || format!("{:x}", hash.finalize()) != expected
                || FileIdentity::read(&fs::symlink_metadata(&path)?) != FileIdentity::read(&meta)
            {
                return Err(io::Error::other(format!(
                    "backup mismatch for {}",
                    relative.display()
                )));
            }
        }
    }
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
