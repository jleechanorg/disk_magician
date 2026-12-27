//! Serialized admission for concurrent producers sharing registered Scratch.
//!
//! Authority: AGENTS.md workspace and method fidelity requires each job to
//! have a positive byte budget and says concurrent writers share capacity.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

const SAFETY_RESERVE: u64 = 1024 * 1024 * 1024;

pub(crate) struct Reservation {
    dir: PathBuf,
    path: PathBuf,
    lock: File,
}

impl Reservation {
    /// Record the leased output root so later admissions count only the bytes
    /// this run may still write; written bytes already show up as used space.
    pub(crate) fn attach_root(&mut self, root: &Path) -> io::Result<()> {
        let _ledger = lock_ledger(&self.dir)?;
        let budget = self.budget()?;
        let record = format!("{budget}\n{}\n", root.display());
        self.lock.seek(SeekFrom::Start(0))?;
        self.lock.write_all(record.as_bytes())?;
        self.lock.set_len(record.len() as u64)?;
        self.lock.sync_all()
    }

    fn budget(&mut self) -> io::Result<u64> {
        let mut text = String::new();
        self.lock.seek(SeekFrom::Start(0))?;
        self.lock.read_to_string(&mut text)?;
        text.lines()
            .next()
            .and_then(|l| l.trim().parse().ok())
            .ok_or_else(|| io::Error::other("corrupt admission record"))
    }
}

/// Physical bytes allocated under `root` on `expected_dev`, deduplicating
/// hardlinks and ignoring symlinks and sparse-file apparent lengths.
fn physical_tree_bytes(root: &Path, expected_dev: u64) -> io::Result<u64> {
    let mut total = 0u64;
    let mut seen = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.file_type().is_symlink() || meta.dev() != expected_dev {
            continue;
        }
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if meta.is_file() && seen.insert((meta.dev(), meta.ino())) {
            total = total.saturating_add(meta.blocks().saturating_mul(512));
        }
    }
    Ok(total)
}

/// Budget a live record can still consume. A complete record with a validated
/// run root (`runs/<date>/<repo>/<run>`) counts budget minus physical bytes
/// already allocated there; anything else counts in full.
fn outstanding(contents: &str, runs: &Path, expected_dev: u64) -> io::Result<u64> {
    let mut lines = contents.lines();
    let budget = lines
        .next()
        .and_then(|l| l.trim().parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("corrupt active admission record"))?;
    let used = contents
        .ends_with('\n')
        .then(|| lines.next())
        .flatten()
        .map(Path::new)
        .filter(|p| {
            p.is_absolute()
                && !p.components().any(|c| matches!(c, Component::ParentDir))
                && p.strip_prefix(runs)
                    .is_ok_and(|rel| rel.components().count() >= 3)
        })
        .and_then(|p| physical_tree_bytes(p, expected_dev).ok())
        .unwrap_or(0);
    Ok(budget.saturating_sub(used))
}

fn lock_ledger(dir: &Path) -> io::Result<File> {
    let ledger_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("ledger.lock"))?;
    validate_file(&ledger_lock)?;
    lock(ledger_lock.as_raw_fd(), libc::LOCK_EX)?;
    Ok(ledger_lock)
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Reserve capacity while holding a per-job lock until the producer exits.
/// Existing locked records count toward admission; abandoned records are reaped.
pub(crate) fn reserve(root: &Path, id: &str, budget: u64) -> io::Result<Reservation> {
    if budget == 0
        || id.is_empty()
        || id.len() > 80
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::other("invalid run admission id or budget"));
    }
    let root = fs::canonicalize(root)?;
    let root_meta = fs::symlink_metadata(&root)?;
    if !root_meta.is_dir() {
        return Err(io::Error::other("invalid Scratch root"));
    }
    let root_dev = root_meta.dev();
    if crate::verified_scratch_volume(Some(&root), false)?.as_deref() != Some(root.as_path()) {
        return Err(io::Error::other(
            "run admission requires the registered Scratch mount",
        ));
    }
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?;
    let state = PathBuf::from(home).join(".disk_magician_state");
    if !state.is_absolute() {
        return Err(io::Error::other("state path must be absolute"));
    }
    let dir = state.join("run-admission");
    match fs::symlink_metadata(&dir) {
        Ok(meta) => validate_dir(&dir, &meta)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(false)
                .mode(0o700)
                .create(&dir)?;
            validate_dir(&dir, &fs::symlink_metadata(&dir)?)?;
        }
        Err(error) => return Err(error),
    }
    let ledger_lock = lock_ledger(&dir)?;
    // Sample free space before AND after scanning live trees and take the min,
    // so neither a concurrent delete nor a concurrent write can overcommit.
    let free_before = available_bytes(&root)?;
    let mut reserved = 0u64;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_name() == "ledger.lock" {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(io::Error::other("non-UTF8 admission entry"));
        };
        if !name.ends_with(".lease") || name.len() > 180 {
            return Err(io::Error::other("unexpected admission entry"));
        }
        let meta = match fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if !meta.file_type().is_file() {
            return Err(io::Error::other("unexpected admission entry type"));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(entry.path())?;
        validate_file(&file)?;
        if lock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB).is_ok() {
            fs::remove_file(entry.path())?;
            continue;
        }
        if name.starts_with(&format!("{id}.")) {
            return Err(io::Error::other("run id already active"));
        }
        let mut contents = String::new();
        let mut reader = file;
        reader.seek(SeekFrom::Start(0))?;
        reader.read_to_string(&mut contents)?;
        let amount = outstanding(&contents, &root.join("runs"), root_dev)?;
        reserved = reserved
            .checked_add(amount)
            .ok_or_else(|| io::Error::other("admission overflow"))?;
    }
    let free_after = available_bytes(&root)?;
    let available = free_before.min(free_after).min(available_bytes(&dir)?);
    let remaining = available
        .saturating_sub(SAFETY_RESERVE)
        .saturating_sub(reserved);
    if budget > remaining {
        return Err(io::Error::other(format!(
            "insufficient Scratch capacity: requested {budget}, available {remaining} \
             (free {available}, safety floor {SAFETY_RESERVE}, unused budgets of live runs {reserved})"
        )));
    }
    let path = dir.join(format!("{id}.{}.lease", std::process::id()));
    let mut lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    lock(lock_file.as_raw_fd(), libc::LOCK_EX)?;
    writeln!(lock_file, "{budget}")?;
    lock_file.sync_all()?;
    drop(ledger_lock);
    Ok(Reservation {
        dir,
        path,
        lock: lock_file,
    })
}

fn validate_dir(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if !meta.file_type().is_dir()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other(format!(
            "unsafe admission directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn validate_file(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other("unsafe admission file"));
    }
    Ok(())
}

fn lock(fd: i32, operation: i32) -> io::Result<()> {
    if unsafe { libc::flock(fd, operation) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/run_admission.rs"]
mod tests;

fn available_bytes(path: &Path) -> io::Result<u64> {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    (stats.f_bavail as u128)
        .checked_mul(stats.f_frsize as u128)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| io::Error::other("Scratch capacity overflow"))
}
