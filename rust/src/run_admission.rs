//! Serialized admission for concurrent producers sharing registered Scratch.
//!
//! Authority: AGENTS.md workspace and method fidelity requires each job to
//! have a positive byte budget and says concurrent writers share capacity.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SAFETY_RESERVE: u64 = 1024 * 1024 * 1024;

pub(crate) struct Reservation {
    path: PathBuf,
    _lock_file: File,
    ledger_lock: File,
    last_consumed: Option<u64>,
    last_recorded: Instant,
}

impl Reservation {
    pub(crate) fn record_consumed(&mut self, consumed: u64, budget: u64) -> io::Result<()> {
        if self.last_consumed == Some(consumed)
            || self.last_recorded.elapsed() < Duration::from_secs(2)
        {
            return Ok(());
        }
        lock(self.ledger_lock.as_raw_fd(), libc::LOCK_EX)?;
        let result = (|| {
            let temp = self
                .path
                .with_extension(format!("usage.tmp.{}", std::process::id()));
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temp)?;
            writeln!(file, "{budget}\n{consumed}")?;
            file.sync_all()?;
            fs::rename(temp, self.path.with_extension("usage"))
        })();
        lock(self.ledger_lock.as_raw_fd(), libc::LOCK_UN)?;
        if result.is_ok() {
            self.last_consumed = Some(consumed);
            self.last_recorded = Instant::now();
        }
        result
    }
}

/// Return measured allocations for active reservations. Abandoned lock files
/// are excluded and cleaned on the next serialized admission.
pub(crate) fn live_allocations() -> io::Result<BTreeMap<String, u64>> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?;
    let dir = PathBuf::from(home).join(".disk_magician_state/run-admission");
    let ledger = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("ledger.lock"))?;
    lock(ledger.as_raw_fd(), libc::LOCK_EX)?;
    let mut active = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name.split_once('.').map(|(id, _)| id) else {
            continue;
        };
        if !name.ends_with(".lease") {
            continue;
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(entry.path())
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if lock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB).is_ok() {
            continue;
        }
        let (_budget, consumed) = read_record(file, &entry.path())?;
        active.insert(id.to_owned(), consumed);
    }
    lock(ledger.as_raw_fd(), libc::LOCK_UN)?;
    Ok(active)
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(self.path.with_extension("usage"));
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
        if name.contains(".usage") {
            continue;
        }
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
            let _ = fs::remove_file(entry.path().with_extension("usage"));
            continue;
        }
        if name.starts_with(&format!("{id}.")) {
            return Err(io::Error::other("run id already active"));
        }
        let (budget, consumed) = read_record(file, &entry.path())?;
        let amount = unconsumed(budget, consumed)?;
        reserved = reserved
            .checked_add(amount)
            .ok_or_else(|| io::Error::other("admission overflow"))?;
    }
    let available = available_bytes(&root)?.min(available_bytes(&dir)?);
    let pressure = crate::pressure::sample()?;
    if pressure["incomplete"].as_bool().unwrap_or(true) {
        return Err(io::Error::other(
            "deferred: pressure measurement incomplete",
        ));
    }
    if projected_critical(&pressure, reserved, budget) {
        return Err(io::Error::other(
            "deferred: current pressure is at least 80% and projected capacity reaches 90%",
        ));
    }
    let remaining = available
        .saturating_sub(SAFETY_RESERVE)
        .saturating_sub(reserved);
    if budget > remaining {
        return Err(io::Error::other(format!(
            "insufficient Scratch capacity: requested {budget}, available {remaining}"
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
    lock(ledger_lock.as_raw_fd(), libc::LOCK_UN)?;
    Ok(Reservation {
        path,
        _lock_file: lock_file,
        ledger_lock,
        last_consumed: None,
        last_recorded: Instant::now() - Duration::from_secs(2),
    })
}

fn read_consumed(lease: &Path, budget: u64) -> io::Result<u64> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lease.with_extension("usage"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut value = String::new();
    file.read_to_string(&mut value)?;
    let mut rows = value.lines();
    let recorded_budget = rows
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("corrupt consumption record"))?;
    let consumed = rows
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("corrupt consumption record"))?;
    if recorded_budget != budget || consumed > budget || rows.next().is_some() {
        return Err(io::Error::other("corrupt consumption record"));
    }
    Ok(consumed)
}

fn read_record(mut lease: File, path: &Path) -> io::Result<(u64, u64)> {
    let mut text = String::new();
    lease.read_to_string(&mut text)?;
    let budget = text
        .trim()
        .parse::<u64>()
        .map_err(|_| io::Error::other("corrupt active admission record"))?;
    let consumed = read_consumed(path, budget)?;
    if consumed > budget {
        return Err(io::Error::other("corrupt active admission record"));
    }
    Ok((budget, consumed))
}

fn projected_critical(pressure: &serde_json::Value, reserved: u64, budget: u64) -> bool {
    let constraints = pressure["constraints"].as_array();
    constraints.is_some_and(|constraints| {
        constraints.iter().any(|row| {
            let capacity = row["capacity_bytes"].as_u64();
            let used = row["used_bytes"].as_u64();
            match (capacity, used) {
                (Some(capacity), Some(used)) if capacity > 0 => {
                    (used as u128) * 100 >= (capacity as u128) * 80
                        && ((used as u128 + reserved as u128 + budget as u128) * 100)
                            >= (capacity as u128) * 90
                }
                _ => true,
            }
        })
    })
}

fn unconsumed(budget: u64, consumed: u64) -> io::Result<u64> {
    budget
        .checked_sub(consumed)
        .ok_or_else(|| io::Error::other("corrupt active admission record"))
}

#[cfg(test)]
#[path = "../tests/unit/admission.rs"]
mod tests;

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

fn available_bytes(path: &Path) -> io::Result<u64> {
    let stats = stats(path)?;
    (stats.f_bavail as u128)
        .checked_mul(stats.f_frsize as u128)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| io::Error::other("Scratch capacity overflow"))
}

fn stats(path: &Path) -> io::Result<libc::statvfs> {
    let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { stats.assume_init() })
}
