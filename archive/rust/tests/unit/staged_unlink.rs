use super::unlink_staged_if_unchanged;
use std::ffi::CString;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn fixture(label: &str) -> (PathBuf, PathBuf, File, CString) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "diskm-session-unlink-{label}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let stage = dir.join("staged.jsonl");
    fs::write(&stage, b"verified bytes from the private archive\n").unwrap();
    let parent = File::open(&dir).unwrap();
    let name = CString::new("staged.jsonl").unwrap();
    (dir, stage, parent, name)
}

#[test]
fn same_inode_rewrite_after_read_keeps_staged_file() {
    let (dir, stage, parent, name) = fixture("rewrite");
    let expected = fs::metadata(&stage).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    let changed = b"modified bytes from the private archive\n";
    assert_eq!(fs::metadata(&stage).unwrap().len(), changed.len() as u64);
    fs::write(&stage, changed).unwrap();
    let times = [libc::timespec {
        tv_sec: expected.mtime() as libc::time_t,
        tv_nsec: expected.mtime_nsec() as libc::c_long,
    }; 2];
    let path = CString::new(stage.as_os_str().as_bytes()).unwrap();
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) },
        0
    );

    assert_eq!(
        unlink_staged_if_unchanged(parent.as_raw_fd(), &name, &expected).unwrap(),
        Some(false)
    );
    assert_eq!(fs::read(&stage).unwrap(), changed);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pathname_replacement_after_read_keeps_replacement() {
    let (dir, stage, parent, name) = fixture("replacement");
    let expected = fs::metadata(&stage).unwrap();
    let archived_name = dir.join("archived-original.jsonl");
    fs::rename(&stage, &archived_name).unwrap();
    fs::write(&stage, b"replacement bytes\n").unwrap();

    assert_eq!(
        unlink_staged_if_unchanged(parent.as_raw_fd(), &name, &expected).unwrap(),
        Some(false)
    );
    assert_eq!(fs::read(&stage).unwrap(), b"replacement bytes\n");
    assert_eq!(
        fs::read(&archived_name).unwrap(),
        b"verified bytes from the private archive\n"
    );
    fs::remove_dir_all(dir).unwrap();
}
