use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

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
    pub reason: Option<&'static str>,
}

/// Runs a command in a fresh process group and stops that group if its output
/// tree exceeds the caller's byte budget. `root` must be the leased output
/// directory selected by the caller.
pub(crate) fn supervise(command: &mut Command, root: &Path, budget: u64) -> io::Result<Outcome> {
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

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(unix)]
    let _signals = SignalGuard::install();
    let mut child = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut peak = 0;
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
                    reason: Some("interrupted"),
                });
            }
        }
        let current = match allocated_tree(root) {
            Ok(value) => value,
            Err(error) => {
                stop_owned_group(child.id());
                let _ = child.wait();
                return Err(error);
            }
        };
        peak = peak.max(current);
        if current > budget {
            stop_owned_group(child.id());
            let _ = child.wait();
            return Ok(Outcome {
                status: 74,
                peak,
                reason: Some("output_budget_exceeded"),
            });
        }
        if let Some(status) = child.try_wait()? {
            // Reap any helpers left in this invocation's process group.
            stop_owned_group(child.id());
            // Catch files written immediately before child exit.
            let final_size = allocated_tree(root)?;
            peak = peak.max(final_size);
            if final_size > budget {
                return Ok(Outcome {
                    status: 74,
                    peak,
                    reason: Some("output_budget_exceeded"),
                });
            }
            return Ok(Outcome {
                status: status.code().map_or(128, |code| code.clamp(0, 255) as u8),
                peak,
                reason: None,
            });
        }
        thread::sleep(Duration::from_millis(200));
    }
}

pub(crate) fn allocated_tree(root: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if meta.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                total = total.saturating_add(meta.blocks().saturating_mul(512).max(meta.len()));
            }
            #[cfg(not(unix))]
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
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
