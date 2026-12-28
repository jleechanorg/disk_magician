//! Read-only cleanup health over terminal receipts and local job logs.

use crate::job_receipt;
use crate::time_windows::CLEANUP_HEALTH_RECEIPT_STALE_AFTER;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CONSECUTIVE_PARTIAL_ALERT: u32 = 3;
pub const DEFAULT_LOG_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_MAP_KEYS: usize = 64;
const DELETION_LOG_NAME: &[u8] = b"disk-magician-deletions.log";
use crate::time_windows::CLEANUP_HEALTH_CLOCK_SKEW_TOLERANCE;

pub struct HealthOptions {
    pub state_dir: Option<PathBuf>,
    pub root: Option<PathBuf>,
    pub log_dir: Option<PathBuf>,
}

#[derive(Default)]
struct JobHealth {
    last_outcome: String,
    last_reason: Option<String>,
    last_run_id: Option<String>,
    ended_at: Option<String>,
    consecutive_partial: u32,
    freed_bytes: Option<i64>,
    removed: Option<u64>,
    blocked: Option<Value>,
    holders: Option<Value>,
    blocked_truncated: bool,
    holders_truncated: bool,
    unreadable: u64,
    stale: bool,
}

#[derive(Clone)]
struct ReceiptSummary {
    epoch: u64,
    nanos: u32,
    run_id: String,
    outcome: String,
}

struct ReceiptDetails {
    epoch: u64,
    nanos: u32,
    run_id: String,
    filename: Vec<u8>,
    outcome: String,
    last_reason: Option<String>,
    ended_at: String,
    freed_bytes: Option<i64>,
    removed: Option<u64>,
    blocked: Option<Value>,
    holders: Option<Value>,
    blocked_truncated: bool,
    holders_truncated: bool,
}

fn now_epoch_nanos() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn digits(bytes: &[u8], start: usize, end: usize) -> Option<i64> {
    let slice = bytes.get(start..end)?;
    if slice.is_empty() || !slice.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value = 0_i64;
    for byte in slice {
        value = value
            .checked_mul(10)?
            .checked_add(i64::from(*byte - b'0'))?;
    }
    Some(value)
}

/// Strict UTC parser: YYYY-MM-DDTHH:MM:SS[.fraction](Z|+00:00).
/// Returns (epoch_seconds, subsecond_nanos).
fn parse_utc_parts(value: &str) -> Option<(u64, u32)> {
    let trimmed = value
        .strip_suffix('Z')
        .or_else(|| value.strip_suffix("+00:00"))?;
    let bytes = trimmed.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let (y, m, day) = (
        digits(bytes, 0, 4)?,
        digits(bytes, 5, 7)?,
        digits(bytes, 8, 10)?,
    );
    let (hh, mm, ss) = (
        digits(bytes, 11, 13)?,
        digits(bytes, 14, 16)?,
        digits(bytes, 17, 19)?,
    );
    let mut nanos: u32 = 0;
    if bytes.len() > 19 {
        if bytes[19] != b'.' || bytes.len() == 20 {
            return None;
        }
        let frac = &bytes[20..];
        if frac.len() > 9 || !frac.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let mut value = 0_u32;
        for byte in frac {
            value = value
                .checked_mul(10)?
                .checked_add(u32::from(*byte - b'0'))?;
        }
        for _ in frac.len()..9 {
            value = value.checked_mul(10)?;
        }
        nanos = value;
    }
    if !(1..=12).contains(&m)
        || day < 1
        || !(0..=23).contains(&hh)
        || !(0..=59).contains(&mm)
        || !(0..=59).contains(&ss)
        || y <= 0
    {
        return None;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let month_days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        _ => 28,
    };
    if day > month_days {
        return None;
    }
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = (if y_adj >= 0 { y_adj } else { y_adj - 399 }) / 400;
    let yoe = y_adj - era * 400;
    let m_adj = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hh * 3600 + mm * 60 + ss)?;
    Some((u64::try_from(seconds).ok()?, nanos))
}

struct BoundedMap {
    value: Value,
    truncated: bool,
}

fn bounding_map(value: Option<&Value>) -> Option<BoundedMap> {
    let object = value?.as_object()?;
    let mut bounded = Map::new();
    for (k, v) in object.iter().take(MAX_MAP_KEYS) {
        bounded.insert(k.clone(), v.clone());
    }
    Some(BoundedMap {
        value: Value::Object(bounded),
        truncated: object.len() > MAX_MAP_KEYS,
    })
}

#[cfg(target_os = "macos")]
fn stat_dev_ino(stat: &libc::stat) -> Option<(u64, u64)> {
    Some((u64::try_from(stat.st_dev).ok()?, stat.st_ino))
}
#[cfg(target_os = "linux")]
fn stat_dev_ino(stat: &libc::stat) -> Option<(u64, u64)> {
    Some((stat.st_dev, stat.st_ino))
}

fn parse_receipt(filename: &[u8], bytes: &[u8]) -> Result<ReceiptDetails, ()> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    if !value.is_object() {
        return Err(());
    }
    let id = value["run_id"]
        .as_str()
        .or_else(|| value["id"].as_str())
        .filter(|s| s.len() <= 256)
        .ok_or(())?
        .to_owned();
    let outcome = value["outcome"]
        .as_str()
        .filter(|s| s.len() <= 64)
        .ok_or(())?
        .to_owned();
    let ended_at = value["times"]["ended_at"].as_str().ok_or(())?.to_owned();
    let (epoch, nanos) = parse_utc_parts(&ended_at).ok_or(())?;
    let ended_ns = i128::from(epoch) * 1_000_000_000 + i128::from(nanos);
    if ended_ns
        > now_epoch_nanos()
            + i128::try_from(CLEANUP_HEALTH_CLOCK_SKEW_TOLERANCE.as_nanos()).map_err(|_| ())?
    {
        return Err(());
    }
    let post = &value["postcondition"];
    let report = &post["report"];
    let removed = post["removed"]
        .as_u64()
        .or_else(|| report["removed"].as_array().map(|a| a.len() as u64));
    let blocked = bounding_map(report.get("blocked_gib_by_reason"));
    let holders = bounding_map(report.get("holder_pids"));
    Ok(ReceiptDetails {
        epoch,
        nanos,
        run_id: id,
        filename: filename.to_vec(),
        outcome,
        last_reason: value["reason"].as_str().map(str::to_owned),
        ended_at,
        freed_bytes: post["freed_bytes"].as_i64(),
        removed,
        blocked: blocked.as_ref().map(|m| m.value.clone()),
        holders: holders.as_ref().map(|m| m.value.clone()),
        blocked_truncated: blocked.as_ref().is_some_and(|m| m.truncated),
        holders_truncated: holders.as_ref().is_some_and(|m| m.truncated),
    })
}

fn collect_jobs(
    state: &Path,
) -> io::Result<(BTreeMap<String, JobHealth>, &'static str, Option<String>)> {
    let directory = state.join("receipts");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((BTreeMap::new(), "absent", None))
        }
        Err(error) => return Ok((BTreeMap::new(), "unreadable", Some(error.to_string()))),
    };
    let mut jobs = BTreeMap::new();
    let mut job_dirs = 0usize;
    let mut dir_errors = 0u64;
    let mut top_errors = 0u64;
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                top_errors += 1;
                continue;
            }
        };
        match entry.file_type() {
            Ok(kind) if !kind.is_dir() => continue,
            Err(_) => {
                top_errors += 1;
                continue;
            }
            Ok(_) => {}
        }
        job_dirs += 1;
        let job_name = entry.file_name();
        let job = match job_name.to_str() {
            Some(name) if name.starts_with("bytes:") || name.starts_with("name:") => {
                format!("name:{name}")
            }
            Some(name) => name.to_owned(),
            None => {
                dir_errors += 1;
                use std::fmt::Write;
                let mut escaped = String::new();
                for b in job_name.as_bytes() {
                    write!(escaped, "{b:02x}").expect("writing to String");
                }
                let h = JobHealth {
                    last_outcome: "unknown".into(),
                    unreadable: 1,
                    ..JobHealth::default()
                };
                let key = format!("bytes:{escaped}");
                jobs.insert(key, h);
                continue;
            }
        };
        let mut unreadable: u64 = 0;
        let mut names: Vec<OsString> = Vec::new();
        let mut max_unreadable_name: Option<OsString> = None;
        match fs::read_dir(entry.path()) {
            Ok(items) => {
                for item in items {
                    let item = match item {
                        Ok(i) => i,
                        Err(_) => {
                            unreadable += 1;
                            continue;
                        }
                    };
                    let raw = item.file_name();
                    let bytes = raw.as_bytes();
                    if !bytes.ends_with(b".json") {
                        continue;
                    }
                    match item.file_type() {
                        Ok(kind) if !kind.is_file() => continue,
                        Err(_) => {
                            unreadable += 1;
                            if max_unreadable_name.as_ref().is_none_or(|m| &raw > m) {
                                max_unreadable_name = Some(raw);
                            }
                            continue;
                        }
                        Ok(_) => {}
                    }
                    names.push(raw);
                }
            }
            Err(_) => {
                unreadable += 1;
            }
        }
        names.sort();
        let mut tuples: Vec<ReceiptSummary> = Vec::new();
        let mut winning: Option<ReceiptDetails> = None;
        for name in names.iter().rev() {
            let path = entry.path().join(name);
            let parsed = job_receipt::read_bounded(&path, 1 << 20)
                .map_err(|_| ())
                .and_then(|bytes| parse_receipt(name.as_bytes(), &bytes));
            match parsed {
                Ok(details) => {
                    let tuple = ReceiptSummary {
                        epoch: details.epoch,
                        nanos: details.nanos,
                        run_id: details.run_id.clone(),
                        outcome: details.outcome.clone(),
                    };
                    let wins = winning.as_ref().is_none_or(|prev| {
                        match (details.epoch, details.nanos, &details.run_id).cmp(&(
                            prev.epoch,
                            prev.nanos,
                            &prev.run_id,
                        )) {
                            std::cmp::Ordering::Greater => true,
                            std::cmp::Ordering::Equal => {
                                match (details.outcome == "success", prev.outcome == "success") {
                                    (false, true) => true,
                                    (true, false) => false,
                                    _ => details.filename > prev.filename,
                                }
                            }
                            std::cmp::Ordering::Less => false,
                        }
                    });
                    if wins {
                        winning = Some(details);
                    }
                    tuples.push(tuple);
                }
                Err(()) => {
                    unreadable += 1;
                    if max_unreadable_name.as_ref().is_none_or(|m| name > m) {
                        max_unreadable_name = Some(name.clone());
                    }
                }
            }
        }
        tuples.sort_by(|a, b| {
            a.epoch
                .cmp(&b.epoch)
                .then_with(|| a.nanos.cmp(&b.nanos))
                .then_with(|| a.run_id.cmp(&b.run_id))
                .then_with(|| (a.outcome == "success").cmp(&(b.outcome == "success")))
        });
        tuples.dedup_by(|a, b| a.epoch == b.epoch && a.nanos == b.nanos && a.run_id == b.run_id);
        if let (Some(w), Some(tuple)) = (winning.as_mut(), tuples.last()) {
            if w.epoch == tuple.epoch && w.nanos == tuple.nanos && w.run_id == tuple.run_id {
                w.outcome = tuple.outcome.clone();
            }
        }
        let latest_unreadable = max_unreadable_name.as_ref().is_some_and(|bad| {
            let bad_bytes = bad.as_bytes();
            winning
                .as_ref()
                .is_none_or(|w| bad_bytes > w.filename.as_slice())
        });
        let mut h = JobHealth {
            unreadable,
            ..JobHealth::default()
        };
        if let Some(last) = winning {
            h.consecutive_partial = u32::try_from(
                tuples
                    .iter()
                    .rev()
                    .take_while(|s| s.outcome != "success")
                    .count(),
            )
            .unwrap_or(u32::MAX);
            let last_ns = i128::from(last.epoch) * 1_000_000_000 + i128::from(last.nanos);
            h.stale = now_epoch_nanos().saturating_sub(last_ns)
                > i128::from(CLEANUP_HEALTH_RECEIPT_STALE_AFTER.as_secs()) * 1_000_000_000;
            h.last_reason = last.last_reason;
            h.last_run_id = Some(last.run_id);
            h.ended_at = Some(last.ended_at);
            h.freed_bytes = last.freed_bytes;
            h.removed = last.removed;
            h.blocked = last.blocked;
            h.holders = last.holders;
            h.blocked_truncated = last.blocked_truncated;
            h.holders_truncated = last.holders_truncated;
            h.last_outcome = if latest_unreadable {
                "unknown".into()
            } else {
                last.outcome
            };
        } else {
            h.last_outcome = "unknown".into();
        }
        jobs.insert(job, h);
    }
    let observation = if top_errors > 0 {
        "unreadable"
    } else if job_dirs == 0 {
        "empty"
    } else {
        "present"
    };
    let error = if top_errors > 0 {
        Some(format!("{top_errors} receipts entries unreadable"))
    } else if dir_errors > 0 {
        Some(format!("{dir_errors} job entries unreadable"))
    } else {
        None
    };
    Ok((jobs, observation, error))
}

pub struct LogRow {
    pub path: String,
    pub size_bytes: u64,
    pub over_limit: bool,
}

pub struct LogScan {
    pub rows: Vec<LogRow>,
    pub errors: Vec<Value>,
    pub dir_error: Option<String>,
}

fn is_rotatable_log(raw: &[u8]) -> bool {
    raw.starts_with(b"disk-magician-") && raw.ends_with(b".log") && raw != DELETION_LOG_NAME
}

pub struct AnchoredDir {
    pub file: fs::File,
    pub dir_fd: libc::c_int,
}

fn open_anchored_dir(dir: &Path) -> io::Result<AnchoredDir> {
    use std::ffi::CString;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    if !dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory must be absolute",
        ));
    }
    let raw_path = dir
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "directory must be UTF-8"))?;
    if raw_path.split('/').any(|part| part == "." || part == "..") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory must not contain . or ..",
        ));
    }
    let root_c = CString::new("/").unwrap();
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut current = unsafe { fs::File::from_raw_fd(root_fd) };
    for component in dir.components() {
        let std::path::Component::Normal(part) = component else {
            if matches!(component, std::path::Component::RootDir) {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory must not contain . or ..",
            ));
        };
        let name = part.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "directory must be UTF-8")
        })?;
        let name = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in directory"))?;
        let next = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "directory path contains a symlink or non-directory",
                ));
            }
            return Err(error);
        }
        current = unsafe { fs::File::from_raw_fd(next) };
    }
    let dir_fd = current.as_raw_fd();
    Ok(AnchoredDir {
        file: current,
        dir_fd,
    })
}

unsafe fn errno_location() -> *mut libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    {
        libc::__error()
    }
}

fn anchored_names(dir: &AnchoredDir) -> Result<Vec<Vec<u8>>, String> {
    use std::ffi::CStr;
    let dup = unsafe { libc::dup(dir.dir_fd) };
    if dup < 0 {
        return Err(format!("dup: {}", io::Error::last_os_error()));
    }
    let stream = unsafe { libc::fdopendir(dup) };
    if stream.is_null() {
        let e = io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(format!("fdopendir: {e}"));
    }
    let mut names = Vec::new();
    let mut error = None;
    loop {
        unsafe { *errno_location() = 0 };
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let errno = unsafe { *errno_location() };
            if errno != 0 {
                error = Some(format!("readdir: {}", io::Error::from_raw_os_error(errno)));
            }
            break;
        }
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        names.push(bytes.to_vec());
    }
    unsafe { libc::closedir(stream) };
    if let Some(error) = error {
        return Err(error);
    }
    names.sort();
    Ok(names)
}

pub fn scan_logs(dir: &Path) -> LogScan {
    let anchored = match open_anchored_dir(dir) {
        Ok(a) => a,
        Err(error) => {
            return LogScan {
                rows: vec![],
                errors: vec![],
                dir_error: Some(error.to_string()),
            }
        }
    };
    let names = match anchored_names(&anchored) {
        Ok(n) => n,
        Err(error) => {
            return LogScan {
                rows: vec![],
                errors: vec![],
                dir_error: Some(error),
            }
        }
    };
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    for raw in names {
        if !is_rotatable_log(&raw) {
            continue;
        }
        let name = match std::str::from_utf8(&raw) {
            Ok(name) => name.to_owned(),
            Err(_) => {
                let display = String::from_utf8_lossy(&raw).into_owned();
                errors.push(json!({"path": dir.join(&display).to_string_lossy(), "stage": "name", "error": "non-UTF-8 log filename"}));
                continue;
            }
        };
        let path_string = dir.join(&name).to_string_lossy().into_owned();
        let Ok(name_c) = std::ffi::CString::new(name.as_bytes()) else {
            errors.push(json!({"path": path_string, "stage": "name", "error": "NUL in name"}));
            continue;
        };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                anchored.dir_fd,
                name_c.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            errors.push(json!({"path": path_string, "stage": "fstatat", "error": io::Error::last_os_error().to_string()}));
            continue;
        }
        let is_reg = (stat.st_mode & libc::S_IFMT) == libc::S_IFREG;
        if !is_reg || stat.st_uid != unsafe { libc::geteuid() } {
            continue;
        }
        let Ok(size) = u64::try_from(stat.st_size) else {
            errors.push(json!({"path": path_string, "stage": "size", "error": "negative size"}));
            continue;
        };
        rows.push(LogRow {
            path: path_string,
            size_bytes: size,
            over_limit: size > DEFAULT_LOG_MAX_BYTES,
        });
    }
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    LogScan {
        rows,
        errors,
        dir_error: None,
    }
}

pub fn health(options: &HealthOptions) -> io::Result<Value> {
    let state = job_receipt::state_dir(options.state_dir.as_deref())?;
    let (jobs, receipts_observation, receipts_error) = collect_jobs(&state)?;
    let mut alerts = Vec::new();
    let mut degraded = receipts_observation != "present";
    let mut jobs_json = Map::new();
    for (job, h) in &jobs {
        if h.unreadable > 0 {
            degraded = true;
        }
        if h.blocked_truncated || h.holders_truncated {
            degraded = true;
        }
        if h.consecutive_partial >= CONSECUTIVE_PARTIAL_ALERT {
            alerts.push(format!("partial_streak:{job}:{}", h.consecutive_partial));
        }
        if h.stale {
            alerts.push(format!("stale_receipt:{job}"));
        }
        if h.last_outcome != "success" {
            degraded = true;
        }
        let mut row = Map::new();
        row.insert("last_outcome".into(), json!(h.last_outcome));
        row.insert("last_reason".into(), json!(h.last_reason));
        row.insert("last_run_id".into(), json!(h.last_run_id));
        row.insert("ended_at".into(), json!(h.ended_at));
        row.insert("consecutive_partial".into(), json!(h.consecutive_partial));
        row.insert("freed_bytes".into(), json!(h.freed_bytes));
        row.insert("removed".into(), json!(h.removed));
        row.insert("unreadable_receipts".into(), json!(h.unreadable));
        row.insert("stale_receipt".into(), json!(h.stale));
        if let Some(blocked) = &h.blocked {
            row.insert("blocked_gib_by_reason".into(), blocked.clone());
        }
        if let Some(holders) = &h.holders {
            row.insert("holder_pids".into(), holders.clone());
        }
        if h.blocked_truncated {
            row.insert("blocked_truncated".into(), json!(true));
        }
        if h.holders_truncated {
            row.insert("holders_truncated".into(), json!(true));
        }
        jobs_json.insert(job.clone(), Value::Object(row));
    }
    let mut coverage_value = None;
    let mut coverage_warnings = Vec::new();
    let mut coverage_error = None;
    if let Some(root) = &options.root {
        match crate::status::status(root, Some(&state)) {
            Ok(report) => {
                let (snap_state, snap_warn) = match &report.snapshot.state {
                    crate::status::ObservationState::Fresh => ("fresh", None),
                    crate::status::ObservationState::Partial => {
                        ("partial", Some("snapshot_partial"))
                    }
                    crate::status::ObservationState::Stale => ("stale", Some("snapshot_stale")),
                    crate::status::ObservationState::Absent => ("absent", Some("snapshot_absent")),
                    crate::status::ObservationState::Unreadable => {
                        ("unreadable", Some("snapshot_unreadable"))
                    }
                    crate::status::ObservationState::Unknown => {
                        ("unknown", Some("snapshot_unknown"))
                    }
                };
                let (ledger_state, ledger_warn) = match &report.ledger.state {
                    crate::status::ObservationState::Fresh => ("fresh", None),
                    crate::status::ObservationState::Partial => ("partial", Some("ledger_partial")),
                    crate::status::ObservationState::Stale => ("stale", Some("ledger_stale")),
                    crate::status::ObservationState::Absent => ("absent", Some("ledger_absent")),
                    crate::status::ObservationState::Unreadable => {
                        ("unreadable", Some("ledger_unreadable"))
                    }
                    crate::status::ObservationState::Unknown => ("unknown", Some("ledger_unknown")),
                };
                if let Some(w) = snap_warn {
                    coverage_warnings.push(w);
                }
                if let Some(w) = ledger_warn {
                    coverage_warnings.push(w);
                }
                if !coverage_warnings.is_empty() {
                    degraded = true;
                }
                coverage_value = Some(json!({
                    "snapshot": {"state": snap_state, "reason": report.snapshot.reason,
                        "coverage_pct": report.snapshot.coverage_pct,
                        "measurement_status": report.snapshot.measurement_status},
                    "ledger": {"state": ledger_state, "reason": report.ledger.reason,
                        "mode": report.ledger.mode}
                }));
            }
            Err(error) => {
                degraded = true;
                coverage_warnings.push("coverage_unavailable");
                coverage_error = Some(error.to_string());
            }
        }
    }
    let mut logs = Vec::new();
    let mut log_observation = "not_requested";
    let mut log_dir_error = None;
    let mut log_errors = Vec::new();
    if let Some(dir) = &options.log_dir {
        let scan = scan_logs(dir);
        for row in scan.rows {
            if row.over_limit {
                alerts.push(format!("log_over_limit:{}", row.path));
            }
            logs.push(json!({"path": row.path, "size_bytes": row.size_bytes, "over_limit": row.over_limit}));
        }
        if !scan.errors.is_empty() {
            log_errors = scan.errors;
            degraded = true;
        }
        if let Some(error) = scan.dir_error {
            log_observation = "unreadable";
            log_dir_error = Some(error);
            degraded = true;
            logs.clear();
        } else {
            log_observation = "present";
        }
    }
    if receipts_error.is_some() {
        degraded = true;
    }
    let status = if !alerts.is_empty() {
        "alert"
    } else if degraded {
        "degraded"
    } else {
        "healthy"
    };
    let mut body = Map::new();
    body.insert("status".into(), json!(status));
    body.insert("alerts".into(), json!(alerts));
    body.insert("receipts_observation".into(), json!(receipts_observation));
    if let Some(error) = receipts_error {
        body.insert("receipts_error".into(), json!(error));
    }
    if let Some(error) = coverage_error {
        body.insert("coverage_error".into(), json!(error));
    }
    if let Some(error) = log_dir_error {
        body.insert("log_dir_error".into(), json!(error));
    }
    body.insert("log_errors".into(), json!(log_errors));
    if let Some(coverage) = coverage_value {
        body.insert("coverage".into(), coverage);
    }
    if options.root.is_some() {
        body.insert("coverage_warnings".into(), json!(coverage_warnings));
    }
    body.insert("jobs".into(), Value::Object(jobs_json));
    body.insert("logs".into(), json!(logs));
    body.insert("log_observation".into(), json!(log_observation));
    Ok(Value::Object(body))
}

pub struct RotateOptions {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub clean: bool,
}

pub fn rotate_logs(options: &RotateOptions) -> io::Result<(Value, u8)> {
    use std::ffi::CString;
    use std::os::unix::io::FromRawFd;
    if options.max_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "max-bytes must be positive",
        ));
    }
    let anchored = match open_anchored_dir(&options.dir) {
        Ok(a) => a,
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => return Err(error),
        Err(error) => {
            return Ok((
                json!({"logs": [], "truncated_bytes": 0,
                "errors": [{"path": options.dir.to_string_lossy(), "stage": "dir_walk", "error": error.to_string()}]}),
                75,
            ));
        }
    };
    let names = match anchored_names(&anchored) {
        Ok(n) => n,
        Err(error) => {
            return Ok((
                json!({"logs": [], "truncated_bytes": 0,
                "errors": [{"path": options.dir.to_string_lossy(), "stage": "read_dir", "error": error}]}),
                75,
            ));
        }
    };
    let mut logs = Vec::new();
    let mut errors = Vec::new();
    let mut truncated_bytes: u64 = 0;
    for raw in names {
        if !is_rotatable_log(&raw) {
            continue;
        }
        let name = match std::str::from_utf8(&raw) {
            Ok(name) => name.to_owned(),
            Err(_) => {
                let display = String::from_utf8_lossy(&raw).into_owned();
                let path = options.dir.join(&display).to_string_lossy().into_owned();
                errors.push(
                    json!({"path": path, "stage": "name", "error": "non-UTF-8 log filename"}),
                );
                logs.push(json!({"path": path, "verdict": "error"}));
                continue;
            }
        };
        let path_string = options.dir.join(&name).to_string_lossy().into_owned();
        let Ok(name_c) = CString::new(name.as_bytes()) else {
            errors.push(json!({"path": path_string, "stage": "name", "error": "NUL in name"}));
            logs.push(json!({"path": path_string, "verdict": "error"}));
            continue;
        };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                anchored.dir_fd,
                name_c.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            errors.push(json!({"path": path_string, "stage": "fstatat", "error": io::Error::last_os_error().to_string()}));
            logs.push(json!({"path": path_string, "verdict": "error"}));
            continue;
        }
        let is_reg = (stat.st_mode & libc::S_IFMT) == libc::S_IFREG;
        if !is_reg || stat.st_uid != unsafe { libc::geteuid() } {
            continue;
        }
        let Ok(size) = u64::try_from(stat.st_size) else {
            errors.push(json!({"path": path_string, "stage": "size", "error": "negative size"}));
            logs.push(json!({"path": path_string, "verdict": "error"}));
            continue;
        };
        if stat.st_nlink != 1 {
            logs.push(
                json!({"path": path_string, "size_bytes": size, "verdict": "skipped:hardlink"}),
            );
            continue;
        }
        if size <= options.max_bytes {
            continue;
        }
        let mut row = json!({"path": path_string, "size_bytes": size, "before_bytes": size, "verdict": "would_truncate"});
        if options.clean {
            let Some((dev, ino)) = stat_dev_ino(&stat) else {
                errors.push(json!({"path": path_string, "stage": "identity", "error": "identity conversion"}));
                row["verdict"] = json!("error");
                logs.push(row);
                continue;
            };
            let fd = unsafe {
                libc::openat(
                    anchored.dir_fd,
                    name_c.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                errors.push(json!({"path": path_string, "stage": "openat", "error": io::Error::last_os_error().to_string()}));
                row["verdict"] = json!("error");
                logs.push(row);
                continue;
            }
            let file = unsafe { fs::File::from_raw_fd(fd) };
            let check = match file.metadata() {
                Ok(m) => m,
                Err(error) => {
                    errors.push(
                        json!({"path": path_string, "stage": "fstat", "error": error.to_string()}),
                    );
                    row["verdict"] = json!("error");
                    logs.push(row);
                    continue;
                }
            };
            if !check.is_file()
                || check.uid() != unsafe { libc::geteuid() }
                || check.dev() != dev
                || check.ino() != ino
                || check.nlink() != 1
            {
                errors.push(json!({"path": path_string, "stage": "identity", "error": "candidate identity changed before open"}));
                row["verdict"] = json!("skipped:changed");
                logs.push(row);
                continue;
            }
            if check.len() <= options.max_bytes {
                row["size_bytes"] = json!(check.len());
                row["before_bytes"] = json!(check.len());
                row["verdict"] = json!("skipped:changed");
                logs.push(row);
                continue;
            }
            let before = check.len();
            row["before_bytes"] = json!(before);
            if let Err(error) = file.set_len(0) {
                errors.push(
                    json!({"path": path_string, "stage": "truncate", "error": error.to_string()}),
                );
                row["verdict"] = json!("error");
            } else {
                truncated_bytes = truncated_bytes.saturating_add(before);
                row["truncated"] = json!(true);
                let sync_error = file.sync_all().err().map(|e| e.to_string());
                if let Some(error) = &sync_error {
                    errors.push(json!({"path": path_string, "stage": "sync", "error": error}));
                }
                let after = match file.metadata() {
                    Ok(m) => Some(m.len()),
                    Err(error) => {
                        row["after_error"] = json!(error.to_string());
                        errors.push(json!({"path": path_string, "stage": "post_sync_fstat", "error": error.to_string()}));
                        None
                    }
                };
                row["after_bytes"] = json!(after);
                row["verdict"] = json!(if sync_error.is_some() {
                    "truncated_sync_error"
                } else if after.is_none() {
                    "truncated_after_unavailable"
                } else {
                    "truncated"
                });
            }
        }
        logs.push(row);
    }
    let code = if errors.is_empty() { 0 } else { 75 };
    Ok((
        json!({"logs": logs, "truncated_bytes": truncated_bytes, "errors": errors}),
        code,
    ))
}

pub fn dispatch(args: &[std::ffi::OsString]) -> Option<std::process::ExitCode> {
    let command = args.first()?.to_str()?;
    if !matches!(command, "cleanup-health" | "rotate-logs") {
        return None;
    }
    let mut state_dir = None;
    let mut root = None;
    let mut log_dir = None;
    let mut dir = None;
    let mut max_bytes = DEFAULT_LOG_MAX_BYTES;
    let mut clean = false;
    let mut seen = std::collections::BTreeSet::new();
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].to_str().unwrap_or("");
        if flag == "--help" || flag == "-h" {
            println!(
                "{}",
                if command == "cleanup-health" {
                    "diskm cleanup-health [--state-dir DIR] [--root DIR] [--log-dir DIR] [--json]"
                } else {
                    "diskm rotate-logs --dir DIR [--max-bytes N] [--clean] [--json]"
                }
            );
            return Some(std::process::ExitCode::SUCCESS);
        }
        let allowed = match command {
            "cleanup-health" => matches!(flag, "--state-dir" | "--root" | "--log-dir" | "--json"),
            _ => matches!(flag, "--dir" | "--max-bytes" | "--clean" | "--json"),
        };
        if !allowed {
            eprintln!("diskm {command}: unknown option {flag}");
            return Some(std::process::ExitCode::from(2));
        }
        if !seen.insert(flag.to_owned()) {
            eprintln!("diskm {command}: repeated option {flag}");
            return Some(std::process::ExitCode::from(2));
        }
        if flag == "--clean" || flag == "--json" {
            clean |= flag == "--clean";
            i += 1;
            continue;
        }
        let value = args.get(i + 1).and_then(|s| s.to_str());
        let Some(value) = value else {
            eprintln!("diskm {command}: missing value for {flag}");
            return Some(std::process::ExitCode::from(2));
        };
        match flag {
            "--state-dir" => state_dir = Some(PathBuf::from(value)),
            "--root" => root = Some(PathBuf::from(value)),
            "--log-dir" => log_dir = Some(PathBuf::from(value)),
            "--dir" => dir = Some(PathBuf::from(value)),
            "--max-bytes" => match value.parse::<u64>() {
                Ok(n) if n > 0 => max_bytes = n,
                _ => {
                    eprintln!("diskm rotate-logs: max-bytes must be positive");
                    return Some(std::process::ExitCode::from(2));
                }
            },
            _ => {
                eprintln!("diskm {command}: unknown option {flag}");
                return Some(std::process::ExitCode::from(2));
            }
        }
        i += 2;
    }
    let result = if command == "cleanup-health" {
        health(&HealthOptions {
            state_dir,
            root,
            log_dir,
        })
        .map(|v| {
            let code = if v["status"] == "alert" { 75 } else { 0 };
            (v, code)
        })
    } else if let Some(dir) = dir {
        rotate_logs(&RotateOptions {
            dir,
            max_bytes,
            clean,
        })
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--dir is required",
        ))
    };
    Some(match result {
        Ok((value, code)) => {
            println!("{}", value);
            std::process::ExitCode::from(code)
        }
        Err(error) => {
            eprintln!("diskm {command}: {error}");
            std::process::ExitCode::from(if error.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                75
            })
        }
    })
}
