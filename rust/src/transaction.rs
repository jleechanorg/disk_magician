//! Reversible retirement and protected commit for physical removal.
//!
//! A host must establish a write barrier covering existing descriptors and
//! late mutations before physical removal. Without that capability the unit is
//! retained in `retired_pending` and zero bytes are credited as removed.
use crate::util;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct PlatformCommitCapability {
    pub available: bool,
    pub mechanism: Option<&'static str>,
    pub missing: Option<&'static str>,
}

/// Query the platform for a demonstrable filesystem-level write barrier.
/// Advisory locks, stat, hashing, rename and polling never qualify.
pub fn commit_capability(volume_root: &Path) -> PlatformCommitCapability {
    let cap = crate::capabilities::write_barrier(volume_root);
    PlatformCommitCapability {
        available: cap.available,
        mechanism: cap.mechanism,
        missing: cap.missing,
    }
}

pub fn digest_reader(mut reader: impl Read) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

/// Persist a durable transaction journal with sync before any entry mutation.
pub fn journal_dir() -> io::Result<PathBuf> {
    let dir = util::state_dir(None)?.join("transactions");
    util::create_private_dir(&dir)?;
    Ok(dir)
}

pub fn write_journal(tx: &str, value: &Value) -> io::Result<PathBuf> {
    let path = journal_dir()?.join(format!("{tx}.journal.json"));
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    serde_json::to_writer_pretty(&mut file, value).map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(&tmp, &path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(path)
}

pub fn read_journal(tx: &str) -> io::Result<Option<Value>> {
    let path = journal_dir()?.join(format!("{tx}.journal.json"));
    match util::read_json_if_exists(&path, 4 << 20) {
        Ok(v) => Ok(v),
        Err(_) => Ok(None),
    }
}

/// Remove an owned staged unit only after a durable commit decision under a
/// verified write barrier. If the barrier is unavailable, keep the staged or
/// original recoverable inode and credit nothing.
pub fn physical_remove_with_protection(
    path: &Path,
    tx: &str,
    expected_dev: u64,
    expected_ino: u64,
    capability: &PlatformCommitCapability,
) -> io::Result<Value> {
    let meta = fs::symlink_metadata(path)?;
    if meta.dev() != expected_dev || meta.ino() != expected_ino {
        return Ok(json!({
            "tx": tx, "result": "restored", "credited_removal": false,
            "reason": "identity_changed", "log_written": false,
        }));
    }
    let prev = read_journal(tx)?;
    if prev.as_ref().and_then(|v| v["state"].as_str()) == Some("complete") {
        return Ok(json!({
            "tx": tx, "result": "already_removed", "credited_removal": false,
            "reason": "duplicate_transaction", "log_written": false,
        }));
    }
    let mut state = json!({
        "schema_version": 1,
        "tx": tx,
        "path": path,
        "device": expected_dev,
        "inode": expected_ino,
        "state": "intent",
        "protection": capability.mechanism,
        "missing_capability": capability.missing,
    });
    write_journal(tx, &state)?;
    if !capability.available {
        let absent = fs::symlink_metadata(path).is_err();
        state["state"] = json!("retired_pending");
        state["result"] = json!("retired_pending");
        state["credited_removal"] = json!(false);
        state["reason"] = json!(capability.missing.unwrap_or("protection_unavailable"));
        state["present"] = json!(!absent);
        write_journal(tx, &state)?;
        return Ok(json!({
            "tx": tx, "result": "retired_pending", "credited_removal": false,
            "reason": capability.missing.unwrap_or("protection_unavailable"),
            "log_written": false, "present": !absent,
        }));
    }
    // Under a verified barrier, perform protected staging + commit:
    state["state"] = json!("staged");
    write_journal(tx, &state)?;
    let after = fs::symlink_metadata(path)?;
    if after.dev() != expected_dev || after.ino() != expected_ino {
        state["state"] = json!("restored");
        state["reason"] = json!("identity_changed");
        write_journal(tx, &state)?;
        return Ok(
            json!({"tx": tx, "result": "restored", "credited_removal": false, "reason": "identity_changed"}),
        );
    }
    // Commit decision durable, then remove and log.
    state["state"] = json!("commit");
    write_journal(tx, &state)?;
    let allocated = after.blocks().saturating_mul(512);
    fs::remove_file(path)?;
    let absent = fs::symlink_metadata(path).is_err();
    if !absent {
        state["state"] = json!("retired_pending");
        write_journal(tx, &state)?;
        return Ok(
            json!({"tx": tx, "result": "retired_pending", "credited_removal": false, "reason": "still_present"}),
        );
    }
    util::append_deletion("protected_remove", allocated, path, &format!("tx={tx}"))?;
    state["state"] = json!("complete");
    state["result"] = json!("removed");
    state["credited_removal"] = json!(true);
    state["allocated_bytes"] = json!(allocated);
    write_journal(tx, &state)?;
    Ok(json!({
        "tx": tx, "result": "removed", "credited_removal": true,
        "allocated_bytes": allocated, "log_written": true, "present": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture(name: &str) -> PathBuf {
        let base = std::env::var_os("OUTPUT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .unwrap()
                    .join("rust/target-test-fixtures")
            });
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!("diskm-tx-{name}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    #[test]
    fn real_capability_probe_retains_inode_and_credits_nothing_when_unavailable() {
        let root = fixture("cap");
        let file = root.join("payload");
        fs::write(&file, b"real-bytes").unwrap();
        let meta = fs::symlink_metadata(&file).unwrap();
        let cap = commit_capability(&root);
        if !cap.available {
            assert!(cap.missing.is_some());
            let before = fs::read(&file).unwrap();
            let out = physical_remove_with_protection(
                &file,
                "tx-real-retain",
                meta.dev(),
                meta.ino(),
                &cap,
            )
            .unwrap();
            assert_eq!(out["result"], "retired_pending");
            assert_eq!(out["credited_removal"], false);
            assert_eq!(fs::read(&file).unwrap(), before);
            assert!(file.exists());
            assert!(!util::deletions_log_path()
                .map(|p| p.exists()
                    && fs::read_to_string(p)
                        .unwrap_or_default()
                        .contains("tx-real-retain"))
                .unwrap_or(false));
        } else {
            // A real barrier must be exercised against live writers in the
            // platform acceptance suite; never synthesize success here.
            panic!("platform barrier reported available; add real barrier exercise");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn late_write_through_open_descriptor_is_preserved_when_no_barrier() {
        let root = fixture("late");
        let file = root.join("media.bin");
        fs::write(&file, b"initial!").unwrap();
        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        let cap = commit_capability(&root);
        assert!(!cap.available, "test expects unsupported host capability");
        let meta = fs::symlink_metadata(&file).unwrap();
        let out =
            physical_remove_with_protection(&file, "tx-late-idle", meta.dev(), meta.ino(), &cap)
                .unwrap();
        assert_eq!(out["result"], "retired_pending");
        assert_eq!(out["credited_removal"], false);
        handle.seek(SeekFrom::Start(0)).unwrap();
        handle.write_all(b"updated!").unwrap();
        handle.flush().unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"updated!");
        drop(handle);
        assert!(file.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hard_link_and_writable_mapping_mutations_preserve_recoverable_inode() {
        let root = fixture("alias-map");
        let file = root.join("original");
        fs::write(&file, b"00000000").unwrap();
        fs::hard_link(&file, root.join("alias")).unwrap();
        let meta = fs::symlink_metadata(&file).unwrap();
        let cap = commit_capability(&root);
        assert!(!cap.available);
        let out = physical_remove_with_protection(&file, "tx-alias", meta.dev(), meta.ino(), &cap)
            .unwrap();
        assert_eq!(out["credited_removal"], false);
        fs::write(root.join("alias"), b"bbbbbbbb").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"bbbbbbbb");
        // Writable mapping change through mmap on the same inode remains visible.
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        use std::os::fd::AsRawFd;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                8,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        unsafe {
            let bytes = std::slice::from_raw_parts_mut(ptr as *mut u8, 8);
            bytes[0] = b'Z';
            libc::msync(ptr, 8, libc::MS_SYNC);
            libc::munmap(ptr, 8);
        }
        assert_eq!(&fs::read(&file).unwrap()[..1], b"Z");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unsupported_capability_journal_pending_and_replay_never_credits_twice() {
        let root = fixture("journal");
        let file = root.join("x.bin");
        fs::write(&file, b"data").unwrap();
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        std::env::set_var("DISK_MAGICIAN_STATE_DIR", &state);
        std::env::set_var("DISK_MAGICIAN_DELETION_LOG", root.join("deletions.log"));
        let meta = fs::symlink_metadata(&file).unwrap();
        let cap = commit_capability(&root);
        assert!(!cap.available);
        let first =
            physical_remove_with_protection(&file, "tx-journal", meta.dev(), meta.ino(), &cap)
                .unwrap();
        assert_eq!(first["credited_removal"], false);
        let second =
            physical_remove_with_protection(&file, "tx-journal", meta.dev(), meta.ino(), &cap)
                .unwrap();
        assert_eq!(second["credited_removal"], false);
        assert!(file.exists());
        let journal = read_journal("tx-journal").unwrap().unwrap();
        assert_eq!(journal["state"], "retired_pending");
        let _ = fs::remove_dir_all(&root);
    }
}
