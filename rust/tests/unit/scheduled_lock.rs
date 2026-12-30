use super::UpdateLock;
use std::{fs, os::fd::AsRawFd, path::PathBuf, time::Duration};

#[test]
fn scheduled_lock_waits_for_release_until_deadline() {
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("scheduled-lock-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let blocker = fs::File::create(root.join("scratch-clean.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(blocker.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(blocker);
    });
    let started = std::time::Instant::now();
    let lock = UpdateLock::acquire_named_before(
        &root,
        "scratch-clean.lock",
        started + Duration::from_secs(2),
    )
    .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(90));
    drop(lock);
    release.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scheduled_lock_times_out_at_deadline() {
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("scheduled-lock-timeout-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let blocker = fs::File::create(root.join("pressure.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(blocker.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let started = std::time::Instant::now();
    let result = UpdateLock::acquire_named_before(
        &root,
        "pressure.lock",
        started + Duration::from_millis(80),
    );
    assert!(matches!(
        result,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut
    ));
    assert!(started.elapsed() < Duration::from_secs(1));
    drop(blocker);
    fs::remove_dir_all(root).unwrap();
}
