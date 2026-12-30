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

// Jeffrey, 2026-12-29: leave 10 GiB after commitments on every affected pool.
// Pressure percentages still drive alerts and cleanup, not admission.
pub(crate) const SAFETY_RESERVE: u64 = 10 << 30;

pub(crate) struct Reservation {
    path: PathBuf,
    _lock_file: File,
    ledger_lock: File,
    last_consumed: Option<u64>,
    last_recorded: Instant,
    scratch_root: PathBuf,
}

impl Reservation {
    pub(crate) fn bind_output_root(&mut self, root: &Path) -> io::Result<()> {
        let canonical = root.canonicalize()?;
        if canonical != root
            || !canonical.is_dir()
            || !canonical.starts_with(self.scratch_root.join("runs"))
        {
            return Err(io::Error::other("invalid managed output root"));
        }
        lock(self.ledger_lock.as_raw_fd(), libc::LOCK_EX)?;
        let result = (|| {
            let meta = canonical.metadata()?;
            writeln!(
                self._lock_file,
                "{}",
                serde_json::to_string(&(canonical, meta.dev(), meta.ino()))?
            )?;
            self._lock_file.sync_data()
        })();
        lock(self.ledger_lock.as_raw_fd(), libc::LOCK_UN)?;
        result
    }

    pub(crate) fn record_consumed(&mut self, consumed: u64, budget: u64) -> io::Result<()> {
        if self.last_consumed == Some(consumed)
            || self.last_recorded.elapsed() < Duration::from_secs(2)
        {
            return Ok(());
        }
        self.last_recorded = Instant::now();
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
        if result.is_ok() {
            self.last_consumed = Some(consumed);
        }
        result
    }
}

/// Return measured allocations for active reservations. Abandoned lock files
/// are excluded and cleaned on the next serialized admission.
pub(crate) fn live_allocations(
    owners: &mut BTreeMap<String, String>,
) -> io::Result<BTreeMap<String, u64>> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?;
    let dir = PathBuf::from(home).join(".disk_magician_state/run-admission");
    validate_dir(&dir, &fs::symlink_metadata(&dir)?)?;
    let ledger = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("ledger.lock"))?;
    validate_file(&ledger)?;
    lock(ledger.as_raw_fd(), libc::LOCK_EX)?;
    let mut active = BTreeMap::new();
    scan_records(&dir, None, |id, _budget, measured, surface| {
        if let Some(s) = surface {
            owners.insert(id.to_owned(), format!("cmux:{s}"));
        }
        if let Some(consumed) = measured {
            active.insert(id.to_owned(), consumed);
        }
        Ok(())
    })?;
    lock(ledger.as_raw_fd(), libc::LOCK_UN)?;
    Ok(active)
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if lock(self.ledger_lock.as_raw_fd(), libc::LOCK_EX).is_err() {
            return;
        }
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
    scan_records(&dir, Some(&root), |other, budget, measured, _| {
        if other == id {
            return Err(io::Error::other("run id already active"));
        }
        // Only a fresh, identity-checked allocation can reduce a commitment.
        reserved = reserved
            .checked_add(remaining_measurement(budget, measured))
            .ok_or_else(|| io::Error::other("admission overflow"))?;
        Ok(())
    })?;
    let available = available_bytes(&root)?.min(available_bytes(&dir)?);
    let pressure = crate::pressure::sample()?;
    if pressure["incomplete"].as_bool().unwrap_or(true) {
        return Err(io::Error::other(
            "deferred: pressure measurement incomplete",
        ));
    }
    let remaining = remaining_capacity(&pressure, available, reserved);
    if budget > remaining {
        return Err(io::Error::other(format!(
            "insufficient Scratch capacity: requested {budget}, available {remaining} after reserving {reserved} and keeping 10 GiB free"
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
    let surface = if let Ok(surface) = std::env::var("CMUX_SURFACE_ID") {
        if !surface.is_empty() && surface.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            Some(surface)
        } else {
            None
        }
    } else {
        None
    };
    writeln!(lock_file, "{budget}")?;
    writeln!(lock_file, "{}", surface.as_deref().unwrap_or(""))?;
    lock_file.sync_all()?;
    lock(ledger_lock.as_raw_fd(), libc::LOCK_UN)?;
    Ok(Reservation {
        path,
        _lock_file: lock_file,
        ledger_lock,
        last_consumed: None,
        last_recorded: Instant::now() - Duration::from_secs(2),
        scratch_root: root,
    })
}

fn read_record(
    mut lease: File,
    path: &Path,
    scratch: Option<&Path>,
) -> io::Result<(u64, Option<u64>, Option<String>)> {
    let mut text = String::new();
    lease.read_to_string(&mut text)?;
    let mut lines = text.lines();
    let budget = lines
        .next()
        .unwrap_or_default()
        .parse::<u64>()
        .map_err(|_| io::Error::other("corrupt active admission record"))?;
    let surface = lines
        .next()
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let measured = match scratch {
        None => read_usage(path, budget),
        Some(mount) => lines.next().and_then(|first| {
            let parse =
                |line: &str| -> Option<(PathBuf, u64, u64)> { serde_json::from_str(line).ok() };
            let primary = parse(first)?;
            let secondary = match lines.next() {
                Some(line) => Some(parse(line)?),
                None => None,
            };
            let root = &primary.0;
            if lines.next().is_some()
                || secondary
                    .as_ref()
                    .is_some_and(|(b, _, _)| b.starts_with(root) || root.starts_with(b))
            {
                return None;
            }
            let dev = mount.metadata().ok()?.dev();
            let valid = || {
                std::iter::once(&primary)
                    .chain(&secondary)
                    .all(|(path, d, i)| {
                        *d == dev
                            && path.starts_with(mount.join("runs"))
                            && path.canonicalize().is_ok_and(|p| p == *path)
                            && path
                                .symlink_metadata()
                                .is_ok_and(|m| m.is_dir() && m.dev() == dev && m.ino() == *i)
                    })
            };
            if !valid() {
                return None;
            }
            let bytes = crate::run_supervisor::measured_physical(
                root,
                secondary
                    .as_ref()
                    .map(|(path, _, ino)| (path.as_path(), *ino)),
            )
            .ok()?;
            valid().then_some(bytes)
        }),
    };
    Ok((budget, measured, surface))
}

fn read_usage(lease: &Path, budget: u64) -> Option<u64> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lease.with_extension("usage"))
        .ok()?;
    let mut value = String::new();
    file.read_to_string(&mut value).ok()?;
    let mut rows = value.lines();
    let recorded_budget = rows.next()?.parse::<u64>().ok()?;
    let consumed = rows.next()?.parse::<u64>().ok()?;
    (recorded_budget == budget && consumed <= budget && rows.next().is_none()).then_some(consumed)
}

fn remaining_measurement(budget: u64, measured: Option<u64>) -> u64 {
    match measured {
        Some(consumed) if consumed <= budget => budget - consumed,
        _ => budget,
    }
}

fn remaining_capacity(pressure: &serde_json::Value, available: u64, reserved: u64) -> u64 {
    available
        .min(pressure["free_bytes"].as_u64().unwrap_or(0))
        .saturating_sub(SAFETY_RESERVE)
        .saturating_sub(reserved)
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

pub(crate) fn available_bytes(path: &Path) -> io::Result<u64> {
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

fn scan_records(
    dir: &Path,
    scratch: Option<&Path>,
    mut visit: impl FnMut(&str, u64, Option<u64>, Option<String>) -> io::Result<()>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == "ledger.lock" {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(io::Error::other("non-UTF8 admission entry"));
        };
        if name.ends_with(".usage") || name.contains(".usage.tmp.") {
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
            if scratch.is_none() {
                continue;
            }
            fs::remove_file(entry.path())?;
            let _ = fs::remove_file(entry.path().with_extension("usage"));
            continue;
        }
        let (id, _) = name
            .split_once('.')
            .ok_or_else(|| io::Error::other("invalid admission record"))?;
        let (budget, measured, surface) = read_record(file, &entry.path(), scratch)?;
        visit(id, budget, measured, surface)?;
    }
    Ok(())
}
