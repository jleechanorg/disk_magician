//! Small shared helpers: time, hashing, locking, atomic files and receipts.
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ns() -> io::Result<u128> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .map_err(io::Error::other)
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn timestamp(secs: i64) -> String {
    let t = secs as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    unsafe { libc::gmtime_r(&t, &mut tm) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn home() -> io::Result<PathBuf> {
    let path = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME is unavailable"))?;
    if !path.is_absolute() {
        return Err(io::Error::other("HOME must be absolute"));
    }
    Ok(path)
}

pub fn state_dir(override_path: Option<&Path>) -> io::Result<PathBuf> {
    let root = override_path
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("DISK_MAGICIAN_STATE_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or(home()?.join(".disk_magician_state"));
    if !root.is_absolute() {
        return Err(io::Error::other("state directory must be absolute"));
    }
    Ok(root)
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => validate_private_dir(path, &meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Create missing parents without loosening existing ones.
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            validate_private_dir(path, &fs::symlink_metadata(path)?)
        }
        Err(e) => Err(e),
    }
}

pub fn validate_private_dir(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if !meta.file_type().is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "unsafe private directory: {}",
            path.display()
        )));
    }
    Ok(())
}

pub fn validate_private_file(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe private file"));
    }
    Ok(())
}

pub fn open_private(path: &Path, write: bool, create: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(write)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    validate_private_file(&file)?;
    Ok(file)
}

pub fn lock(fd: i32, operation: i32) -> io::Result<()> {
    if unsafe { libc::flock(fd, operation) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::Error::other("bounded input is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("input exceeds size limit"));
    }
    Ok(bytes)
}

pub fn read_json_if_exists<T: serde::de::DeserializeOwned>(
    path: &Path,
    limit: u64,
) -> io::Result<Option<T>> {
    match read_bounded(path, limit) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), now_ns()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

pub fn create_once(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("digest input must be a regular file"));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

pub fn deletions_log_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("DISK_MAGICIAN_DELETION_LOG").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let home = home()?;
    let sub = if cfg!(target_os = "linux") {
        ".local/state/disk-magician/deletions.log"
    } else {
        "Library/Logs/disk-magician-deletions.log"
    };
    Ok(home.join(sub))
}

/// Canonical append-only deletion log row.
pub fn append_deletion(
    operation: &str,
    bytes: u64,
    path: &Path,
    detail: &str,
) -> io::Result<String> {
    let log = deletions_log_path()?;
    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent)?;
    }
    let safe = |s: &str| s.replace(['\t', '\r', '\n'], " ");
    let row = format!(
        "{}\tdiskm\t{}\t{}\t{}\t{}\n",
        timestamp(now_secs()),
        operation,
        bytes,
        safe(&path.to_string_lossy()),
        safe(detail)
    );
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&log)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("deletion log must be a regular file"));
    }
    file.write_all(row.as_bytes())?;
    file.sync_all()?;
    Ok(row)
}

pub fn statvfs(path: &Path) -> io::Result<libc::statvfs> {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(c.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { stats.assume_init() })
}

pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let stats = statvfs(path)?;
    (stats.f_bavail as u128)
        .checked_mul(stats.f_frsize as u128)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| io::Error::other("free-space overflow"))
}

pub fn os_eq(a: &OsStr, b: &str) -> bool {
    a == OsStr::new(b)
}

pub fn canonical_dir(path: &Path) -> io::Result<PathBuf> {
    let c = fs::canonicalize(path)?;
    let meta = fs::symlink_metadata(&c)?;
    if !meta.is_dir() {
        return Err(io::Error::other("expected a directory"));
    }
    Ok(c)
}

pub fn safe_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && s != "."
        && s != ".."
}

pub struct Guard {
    pub file: File,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = lock(self.file.as_raw_fd(), libc::LOCK_UN);
    }
}
