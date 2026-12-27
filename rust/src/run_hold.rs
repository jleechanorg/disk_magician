//! Durable evidence holds owned by a managed `diskm run`.

use crate::evidence_holds::Holds;
use crate::job_receipt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const HOLDS_FILE: &str = "evidence-holds.json";

fn update(root: &Path, id: &str, add: bool) -> io::Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid run id",
        ));
    }
    let root = root.canonicalize()?;
    if !root.is_dir() || root.parent().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "run root must be a directory",
        ));
    }
    let state = job_receipt::state_dir(None)?;
    fs::create_dir_all(&state)?;
    let _lock = crate::evidence_holds::UpdateLock::acquire(&state)?;
    let path = state.join(HOLDS_FILE);
    let mut holds: Holds =
        job_receipt::read_json_if_exists(&path, 16 * 1024 * 1024)?.unwrap_or_default();
    let reason = format!("diskm-run:{id}");
    if add {
        match holds.get(&root) {
            Some(existing) if existing != &reason => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "run path already has another hold",
                ));
            }
            _ => {
                holds.insert(root.clone(), reason);
            }
        }
    } else if holds.get(&root).is_some_and(|existing| existing == &reason) {
        holds.remove(&root);
    }
    let temporary: PathBuf = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(&holds).map_err(io::Error::other)?)?;
    file.sync_all()?;
    fs::rename(&temporary, &path)?;
    Ok(())
}

pub(crate) fn hold(root: &Path, id: &str) -> io::Result<()> {
    update(root, id, true)
}

pub(crate) fn release(root: &Path, id: &str) -> io::Result<()> {
    update(root, id, false)
}
