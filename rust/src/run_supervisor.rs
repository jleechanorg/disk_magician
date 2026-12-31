use crate::time_windows::RUN_CHILD_POLL;
#[cfg(unix)]
use std::collections::HashSet;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
static RECEIVED_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn record_signal(signal: libc::c_int) {
    RECEIVED_SIGNAL.store(signal, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(unix)]
struct SignalGuard {
    interrupt: libc::sighandler_t,
    terminate: libc::sighandler_t,
}

#[cfg(unix)]
impl SignalGuard {
    fn install() -> Self {
        RECEIVED_SIGNAL.store(0, std::sync::atomic::Ordering::Relaxed);
        unsafe {
            Self {
                interrupt: libc::signal(
                    libc::SIGINT,
                    record_signal as *const () as libc::sighandler_t,
                ),
                terminate: libc::signal(
                    libc::SIGTERM,
                    record_signal as *const () as libc::sighandler_t,
                ),
            }
        }
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGINT, self.interrupt);
            libc::signal(libc::SIGTERM, self.terminate);
        }
    }
}

pub(crate) struct Outcome {
    pub status: u8,
    pub peak: u64,
    pub evidence_peak: u64,
    pub reason: Option<&'static str>,
    pub channels: serde_json::Value,
}

fn scan_delay(cost: Duration, used: u64, budget: u64) -> Duration {
    use crate::time_windows::{RUN_SCAN_MAX_DELAY, RUN_SCAN_NEAR_LIMIT};
    let limit = if used >= budget - budget / 10 {
        RUN_SCAN_NEAR_LIMIT
    } else {
        RUN_SCAN_MAX_DELAY
    };
    // Leave roughly twelve walk durations idle between expensive scans.
    cost.saturating_mul(12).clamp(RUN_CHILD_POLL, limit)
}

// Free space is a wake-up hint only. Charge and stop only on a tree measurement.
// Sample before walking so writes during the walk count toward the next check.
fn rescan_early(before: Option<u64>, now: Option<u64>, remaining: u64) -> bool {
    match (before, now) {
        (Some(a), Some(b)) => a.saturating_sub(b) >= remaining.div_ceil(2).max(1),
        _ => true,
    }
}

/// Runs a command in a fresh process group and stops that group if its output
/// tree exceeds the caller's byte budget. `root` must be the leased output
/// directory selected by the caller.
pub(crate) fn supervise(
    command: &mut Command,
    root: &Path,
    record_file: Option<&Path>,
    budget: u64,
    id: &str,
    reservation: &mut crate::run_admission::Reservation,
    build: Option<&crate::scratch_lease::BundleLease>,
) -> io::Result<Outcome> {
    if budget == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "zero run budget",
        ));
    }
    let meta = fs::symlink_metadata(root)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output root is not a real directory",
        ));
    }
    if record_file.is_some_and(|path| path.parent() != root.parent()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "producer record file must be a sibling of the leased output root",
        ));
    }

    reservation.bind_output_root(root)?;
    let second = build.map(|b| (b.filepath.as_path(), b.inode));
    if let Some((path, _)) = second {
        reservation.bind_output_root(path)?;
    }
    let measure = || measure_tree_usage_with(root, record_file, second, &mut |_| {});
    // The writer runs in its own process group. The child records that
    // group in the lease sidecars from `pre_exec` *before* it execs, so a
    // supervisor crash right after spawn can never leave an unrecorded
    // writer group. A failed record aborts the spawn.
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        let paths: Vec<std::ffi::CString> = std::iter::once(root)
            .chain(build.map(|b| b.filepath.as_path()))
            .map(|bundle| {
                crate::scratch_lease::owner_group_record_path(bundle).and_then(|path| {
                    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        unsafe {
            command.pre_exec(move || {
                // Only async-signal-safe raw syscalls are allowed here.
                let pgid = libc::getpgrp() as u32;
                for path in &paths {
                    crate::scratch_lease::record_group_file_signal_safe(path, pgid)?;
                }
                Ok(())
            });
        }
    }
    #[cfg(unix)]
    let _signals = SignalGuard::install();
    let mut child = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut last_free = None;
    let mut next_scan = Instant::now();
    let mut usage = TreeUsage::default();
    let mut peak = 0;
    let mut evidence_peak = 0;
    let mut owned_stop = false;
    let mut watcher: Option<thread::JoinHandle<()>> = None;
    let mut next_watch = Instant::now() + Duration::from_secs(2);
    let mut last_pressure_poll = Instant::now() - Duration::from_secs(2);
    loop {
        #[cfg(unix)]
        {
            let signal = RECEIVED_SIGNAL.load(std::sync::atomic::Ordering::Relaxed);
            if signal != 0 {
                stop_owned_group(child.id());
                let _ = child.wait();
                return Ok(Outcome {
                    status: 128u8.saturating_add(signal as u8),
                    peak,
                    evidence_peak,
                    reason: Some("interrupted"),
                    channels: serde_json::Value::Null,
                });
            }
        }
        let started = Instant::now();
        let free = crate::run_admission::available_bytes(root).ok();
        if started >= next_scan
            || rescan_early(last_free, free, budget.saturating_sub(usage.budget_bytes))
        {
            last_free = free;
            usage = match measure() {
                Ok(value) => value,
                Err(error) => {
                    stop_owned_group(child.id());
                    let _ = child.wait();
                    return Err(error);
                }
            };
            next_scan = Instant::now() + scan_delay(started.elapsed(), usage.budget_bytes, budget);
        }
        let current = usage.budget_bytes;
        peak = peak.max(current);
        evidence_peak = evidence_peak.max(usage.apparent_bytes);
        if let Err(error) = reservation.record_consumed(usage.physical_bytes, budget) {
            eprintln!("diskm run: allocation accounting failed for {id}: {error}");
        }
        if last_pressure_poll.elapsed() >= Duration::from_secs(2) {
            last_pressure_poll = Instant::now();
            // Volume probes must never delay byte-budget enforcement.
            if Instant::now() >= next_watch
                && watcher.as_ref().is_none_or(thread::JoinHandle::is_finished)
            {
                next_watch = Instant::now() + crate::time_windows::WRITER_SAMPLE_INTERVAL;
                watcher = Some(thread::spawn(|| {
                    if let Err(error) = crate::intervention::watch() {
                        eprintln!("diskm run: pressure watch: {error}");
                    }
                }));
            }
            if build.is_none() {
                if let Err(error) =
                    crate::intervention::poll(id, child.id(), usage.physical_bytes, &mut owned_stop)
                {
                    eprintln!("diskm run: pressure observation failed for {id}: {error}");
                }
            }
        }
        if current > budget {
            stop_owned_group(child.id());
            let _ = child.wait();
            return Ok(Outcome {
                status: 74,
                peak,
                evidence_peak,
                reason: Some("output_budget_exceeded"),
                channels: serde_json::Value::Null,
            });
        }
        if let Some(status) = child.try_wait()? {
            // Reap any helpers left in this invocation's process group.
            stop_owned_group(child.id());
            // Catch files written immediately before child exit.
            let final_usage = measure()?;
            let final_size = final_usage.budget_bytes;
            peak = peak.max(final_size);
            evidence_peak = evidence_peak.max(final_usage.apparent_bytes);
            if let Err(error) = reservation.record_consumed(final_usage.physical_bytes, budget) {
                eprintln!("diskm run: final allocation accounting failed for {id}: {error}");
            }
            if final_size > budget {
                return Ok(Outcome {
                    status: 74,
                    peak,
                    evidence_peak,
                    reason: Some("output_budget_exceeded"),
                    channels: serde_json::Value::Null,
                });
            }
            return Ok(Outcome {
                status: status.code().map_or(128, |code| code.clamp(0, 255) as u8),
                peak,
                evidence_peak,
                reason: None,
                channels: final_usage.channels(),
            });
        }
        thread::sleep(RUN_CHILD_POLL);
    }
}

#[cfg(test)]
fn allocated_tree(root: &Path) -> io::Result<u64> {
    Ok(allocated_tree_usage(root, None)?.budget_bytes)
}

#[cfg(test)]
fn measure_tree(root: &Path, mut before_listing: impl FnMut(&Path)) -> io::Result<u64> {
    Ok(measure_tree_usage_with(root, None, None, &mut before_listing)?.budget_bytes)
}

#[derive(Default)]
struct TreeUsage {
    budget_bytes: u64,
    physical_bytes: u64,
    apparent_bytes: u64,
    record: bool,
    profile: bool,
    misplaced_record: bool,
    misplaced_profile: bool,
}

pub(crate) fn browser_profile(root: &Path) -> std::path::PathBuf {
    let mut path = root.as_os_str().to_owned();
    path.push(".browser-profile");
    path.into()
}

pub(crate) fn measured_physical(root: &Path, build: Option<(&Path, u64)>) -> io::Result<u64> {
    Ok(measure_tree_usage_with(root, None, build, &mut |_| {})?.physical_bytes)
}

impl TreeUsage {
    fn channels(&self) -> serde_json::Value {
        serde_json::json!({"record":self.record,"profile":self.profile,
        "misplaced_record":self.misplaced_record,"misplaced_profile":self.misplaced_profile})
    }
}

#[cfg(test)]
fn allocated_tree_usage(root: &Path, record_file: Option<&Path>) -> io::Result<TreeUsage> {
    measure_tree_usage_with(root, record_file, None, &mut |_| {})
}

fn measure_tree_usage_with(
    root: &Path,
    record_file: Option<&Path>,
    build: Option<(&Path, u64)>,
    before_listing: &mut impl FnMut(&Path),
) -> io::Result<TreeUsage> {
    let mut usage = TreeUsage::default();
    let root_meta = fs::symlink_metadata(root)?;
    #[cfg(unix)]
    let mut unique_files = HashSet::new();
    let profile = browser_profile(root);
    let mut pending = vec![root.to_path_buf(), profile.clone()];
    if let Some(path) = record_file {
        pending.push(path.to_path_buf());
    }
    if let Some((path, _)) = build {
        pending.insert(0, path.to_owned());
    }
    while let Some(path) = pending.pop() {
        let required = path == root || build.is_some_and(|(b, _)| path == b);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if !required && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some((b, ino)) = build {
            if path == b
                && (!meta.is_dir()
                    || meta.dev() != root_meta.dev()
                    || meta.uid() != root_meta.uid()
                    || meta.ino() != ino)
            {
                return Err(io::Error::other("build lease changed during run"));
            }
        }
        let record = record_file == Some(path.as_path());
        if (record || path == profile)
            && (meta.dev() != root_meta.dev()
                || meta.uid() != root_meta.uid()
                || (record && !meta.is_file())
                || (path == profile && !meta.is_dir()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid managed record or profile sibling",
            ));
        }
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            if record {
                usage.record = meta.len() > 0;
            } else if path.starts_with(&profile) {
                usage.profile = true;
            } else if path.starts_with(root) {
                usage.misplaced_record |= path
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("jsonl"));
                usage.misplaced_profile |=
                    matches!(
                        path.file_name().and_then(|v| v.to_str()),
                        Some("Cookies" | "Preferences" | "Login Data" | "Web Data")
                    ) && path.components().any(|part| part.as_os_str() == "Default");
            }
        }
        if meta.is_dir() {
            before_listing(&path);
            // Test fixtures and compiler output may disappear after stat.
            // Losing the lease root itself must still stop the producer.
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(e) if !required && e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for entry in entries {
                match entry {
                    Ok(entry) => pending.push(entry.path()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                }
            }
        } else if meta.is_file() {
            #[cfg(unix)]
            {
                let unique = unique_files.insert((meta.dev(), meta.ino()));
                if unique {
                    usage.budget_bytes = usage
                        .budget_bytes
                        .saturating_add(meta.blocks().saturating_mul(512));
                    if !build.is_some_and(|(b, _)| path.starts_with(b)) {
                        usage.apparent_bytes = usage.apparent_bytes.saturating_add(meta.len());
                    }
                }
                if meta.dev() == root_meta.dev() && meta.nlink() == 1 && unique {
                    usage.physical_bytes = usage
                        .physical_bytes
                        .saturating_add(meta.blocks().saturating_mul(512));
                }
            }
            #[cfg(not(unix))]
            {
                usage.budget_bytes = usage.budget_bytes.saturating_add(meta.len());
                if !build.is_some_and(|(b, _)| path.starts_with(b)) {
                    usage.apparent_bytes = usage.apparent_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    Ok(usage)
}

fn stop_owned_group(pid: u32) {
    #[cfg(unix)]
    unsafe {
        // `process_group(0)` makes this child the leader of a new group, so a
        // negative pid targets only the process tree launched by this call.
        let _ = libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
        thread::sleep(Duration::from_millis(300));
        let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(test)]
#[path = "../tests/unit/run_supervisor.rs"]
mod tests;
