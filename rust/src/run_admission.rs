//! Serialized admission for concurrent producers sharing registered Scratch.
//!
//! Authority: AGENTS.md workspace and method fidelity requires each job to
//! have a positive byte budget and says concurrent writers share capacity.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const SAFETY_RESERVE: u64 = 1024 * 1024 * 1024;

pub(crate) struct Reservation {
    path: PathBuf,
    lock: File,
}

impl Reservation {
    /// Record the leased output root so later admissions count only the bytes
    /// this run may still write; written bytes already show up as used space.
    pub(crate) fn attach_root(&mut self, root: &Path) -> io::Result<()> {
        let budget = self.budget()?;
        // The new record extends the old one in place, so a concurrent reader
        // never sees an empty file.
        self.lock.seek(SeekFrom::Start(0))?;
        self.lock
            .write_all(format!("{budget}\n{}\n", root.display()).as_bytes())?;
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

/// Budget a live record can still consume. A record with a leased root under
/// `runs` counts budget minus bytes already written there (those are already
/// excluded from free space); anything else counts in full.
fn outstanding(contents: &str, runs: &Path) -> io::Result<u64> {
    let mut lines = contents.lines();
    let budget = lines
        .next()
        .and_then(|l| l.trim().parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("corrupt active admission record"))?;
    let used = lines
        .next()
        .map(Path::new)
        .filter(|p| p.starts_with(runs) && p.is_absolute())
        .and_then(|p| crate::run_supervisor::allocated_tree(p).ok())
        .unwrap_or(0);
    Ok(budget.saturating_sub(used))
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
    if !root.is_dir() {
        return Err(io::Error::other("invalid Scratch root"));
    }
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
        let amount = outstanding(&contents, &root.join("runs"))?;
        reserved = reserved
            .checked_add(amount)
            .ok_or_else(|| io::Error::other("admission overflow"))?;
    }
    let free = available_bytes(&root)?;
    let available = free.min(available_bytes(&dir)?);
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
mod tests {
    use super::outstanding;
    use std::path::Path;

    #[test]
    fn written_bytes_stop_counting_against_a_live_run_budget() {
        let base = std::env::temp_dir().join(format!("diskm-adm-{}", std::process::id()));
        let runs = base.join("runs");
        let root = runs.join("job");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("out"), vec![7u8; 1 << 20]).unwrap();
        let full = outstanding("5000000\n", &runs).unwrap();
        let attached = outstanding(&format!("5000000\n{}\n", root.display()), &runs).unwrap();
        let outside = outstanding("5000000\n/etc\n", &runs).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(full, 5_000_000);
        assert_eq!(outside, 5_000_000);
        assert!(attached <= 5_000_000 - (1 << 20), "attached={attached}");
        assert!(outstanding("junk", Path::new("/x")).is_err());
    }
}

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
