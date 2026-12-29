use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

fn reset_io_counters() {
    for c in &IO_COUNTERS {
        c.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

fn io_counters() -> (usize, usize, usize) {
    (
        IO_COUNTERS[0].load(std::sync::atomic::Ordering::SeqCst),
        IO_COUNTERS[1].load(std::sync::atomic::Ordering::SeqCst),
        IO_COUNTERS[2].load(std::sync::atomic::Ordering::SeqCst),
    )
}

struct EnvGuard(&'static str, Option<std::ffi::OsString>);
impl EnvGuard {
    fn set(key: &'static str, value: &Path) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self(key, prev)
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.1 {
            Some(v) => std::env::set_var(self.0, v),
            None => std::env::remove_var(self.0),
        }
    }
}

fn temp_base(tag: &str) -> PathBuf {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .canonicalize()
        .unwrap()
        .join(format!(
            "diskm-batch-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    base
}

fn setup_temp_manifest(
    base: &Path,
    count: usize,
) -> (PathBuf, PathBuf, String, PathBuf, Vec<PathBuf>) {
    let user_tmp = base.join("user-tmp");
    let state = base.join("state");
    fs::create_dir_all(&user_tmp).unwrap();
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&user_tmp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let user_tmp = fs::canonicalize(&user_tmp).unwrap();
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let mut files = Vec::new();
    let mut entries = Vec::new();
    for i in 0..count {
        let name = format!("diskm-temp-batch-{i:03}");
        let path = user_tmp.join(&name);
        fs::write(&path, format!("payload-{i}")).unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(5 * 3600))
            .unwrap();
        let meta = fs::metadata(&path).unwrap();
        let owner = json!({"pid": pid, "start_epoch": 1, "comm": "codex"});
        let record = json!({
            "schema_version": 1,
            "path": path,
            "creator": "scratch-new",
            "kind": "build",
            "owner": owner,
            "owners": [owner],
            "checkout_dev": meta.dev(),
            "checkout_ino": meta.ino(),
            "released_at": null
        });
        fs::write(
            state.join(format!("worktree_leases/{name}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
        entries.push(json!({
            "path": name,
            "kind": "regular_file",
            "dev": meta.dev(),
            "ino": meta.ino(),
            "size": meta.size(),
            "mtime_ns": mtime_ns as i64,
            "ctime_ns": ctime_ns as i64
        }));
        files.push(path);
    }
    std::thread::sleep(Duration::from_secs(2));
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 1;
    let root_meta = fs::metadata(&user_tmp).unwrap();
    let manifest = json!({
        "version": 1,
        "root": {"path": user_tmp, "dev": root_meta.dev(), "ino": root_meta.ino()},
        "before_epoch_seconds": cutoff,
        "entries": entries
    });
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let manifest_path = base.join("manifest.json");
    let resume_path = base.join("resume.json");
    fs::write(&manifest_path, &bytes).unwrap();
    (manifest_path, resume_path, digest, state, files)
}

#[test]
fn apply_batches_resume_writes_and_audit_flushes() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = temp_base("apply-writes");
    let file_count = 16;
    let (manifest_path, resume_path, digest, state, files) = setup_temp_manifest(&base, file_count);
    let log = base.join("deletions.log");
    let _e1 = EnvGuard::set("DISK_MAGICIAN_STATE_DIR", &state);
    let _e2 = EnvGuard::set("DISK_MAGICIAN_DELETION_LOG", &log);
    let _e3 = EnvGuard::set(
        "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
        files[0].parent().unwrap(),
    );

    reset_io_counters();
    let report = apply(&manifest_path, &digest, &resume_path, 1, &[], true, None).unwrap();
    let (state_writes, audit_flushes, usage_probes) = io_counters();

    assert!(report.complete, "{}", report.status);
    assert_eq!(
        report
            .receipts
            .iter()
            .filter(|r| r.result == "removed")
            .count(),
        file_count
    );
    for f in &files {
        assert!(!f.exists(), "expected removed: {}", f.display());
    }
    let lines: Vec<_> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines.len(),
        file_count,
        "every removed file must be audited once"
    );
    assert_eq!(lines.iter().collect::<HashSet<_>>().len(), file_count);
    assert!(
        state_writes <= 6,
        "expected batched resume.json writes (<=6 for {file_count} files), got {state_writes}"
    );
    assert!(
        audit_flushes <= 2,
        "expected batched audit flushes (<=2 for {file_count} files), got {audit_flushes}"
    );
    assert!(
        usage_probes <= 3,
        "expected batched mounted_usage probes (<=3 for {file_count} files), got {usage_probes}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remove_batch_with_probe_scans_once_and_restores_held_files() {
    use crate::scratch_file_transaction::{self, BatchItem, FileIdentity, Outcome};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    let base = temp_base("probe-once");
    let root = base.join("scratch");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let root_meta = fs::metadata(&root).unwrap();
    let root_id = (root_meta.dev(), root_meta.ino());

    let mut names = Vec::new();
    let mut ids = Vec::new();
    let mut stages = Vec::new();
    for i in 0..4 {
        let name = format!("f-{i}.tmp");
        let p = root.join(&name);
        fs::write(&p, format!("data-{i}")).unwrap();
        ids.push(FileIdentity::read(&fs::metadata(&p).unwrap()));
        names.push(name);
        stages.push(format!(
            ".diskm-remove-{}-root-batch-{i}",
            std::process::id()
        ));
    }
    let items: Vec<BatchItem<'_>> = (0..4)
        .map(|i| BatchItem {
            media: false,
            reviewed_sha256: None,
            relative: Path::new(&names[i]),
            expected: ids[i],
            stage_name: OsStr::new(&stages[i]),
        })
        .collect();

    let probe_calls = AtomicUsize::new(0);
    let mut seen_len = 0usize;
    let mut bound_count = 0usize;
    let outcomes = scratch_file_transaction::remove_batch_with_probe(
        &root,
        root_id,
        &items,
        Some(Instant::now() + Duration::from_secs(30)),
        |bindings| {
            bound_count = bindings.len();
            Ok(())
        },
        |paths, _deadline| {
            probe_calls.fetch_add(1, Ordering::SeqCst);
            seen_len = paths.len();
            let mut pids = vec![Vec::new(); paths.len()];
            // Report index 1 as held by an external PID.
            pids[1].push(99999);
            Ok(pids)
        },
    )
    .unwrap();

    assert_eq!(bound_count, 4);
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        1,
        "expected exactly one batched probe call"
    );
    assert_eq!(
        seen_len, 4,
        "expected all 4 staged paths in the single probe call"
    );
    assert!(matches!(
        outcomes[0],
        Outcome::Removed {
            parent_synced: true,
            ..
        }
    ));
    assert!(
        matches!(outcomes[1], Outcome::DeferredOpen { ref open_pids } if open_pids == &[99999])
    );
    assert!(matches!(
        outcomes[2],
        Outcome::Removed {
            parent_synced: true,
            ..
        }
    ));
    assert!(matches!(
        outcomes[3],
        Outcome::Removed {
            parent_synced: true,
            ..
        }
    ));
    assert!(!root.join("f-0.tmp").exists());
    assert!(root.join("f-1.tmp").exists(), "held file must be restored");
    assert!(!root.join("f-2.tmp").exists());
    assert!(!root.join("f-3.tmp").exists());

    // Now verify that a probe error restores EVERY staged file in the batch.
    let mut err_names = Vec::new();
    let mut err_ids = Vec::new();
    let mut err_stages = Vec::new();
    for i in 0..2 {
        let name = format!("e-{i}.tmp");
        let p = root.join(&name);
        fs::write(&p, format!("err-{i}")).unwrap();
        err_ids.push(FileIdentity::read(&fs::metadata(&p).unwrap()));
        err_names.push(name);
        err_stages.push(format!(".diskm-remove-{}-root-err-{i}", std::process::id()));
    }
    let err_items: Vec<BatchItem<'_>> = (0..2)
        .map(|i| BatchItem {
            media: false,
            reviewed_sha256: None,
            relative: Path::new(&err_names[i]),
            expected: err_ids[i],
            stage_name: OsStr::new(&err_stages[i]),
        })
        .collect();
    let err_outcomes = scratch_file_transaction::remove_batch_with_probe(
        &root,
        root_id,
        &err_items,
        Some(Instant::now() + Duration::from_secs(30)),
        |_| Ok(()),
        |_paths, _deadline| Err(io::Error::new(io::ErrorKind::TimedOut, "probe timeout")),
    )
    .unwrap();
    for (i, outcome) in err_outcomes.iter().enumerate() {
        assert!(
            matches!(outcome, Outcome::DeferredCheck { .. }),
            "{outcome:?}"
        );
        assert!(
            root.join(&err_names[i]).exists(),
            "file {i} must be restored on probe error"
        );
    }
    // Short probe output must fail closed and restore every staged file.
    let (mut short_names, mut short_ids, mut short_stages) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..2 {
        let name = format!("s-{i}.tmp");
        let p = root.join(&name);
        fs::write(&p, format!("short-{i}")).unwrap();
        short_ids.push(FileIdentity::read(&fs::metadata(&p).unwrap()));
        short_names.push(name);
        short_stages.push(format!(
            ".diskm-remove-{}-root-short-{i}",
            std::process::id()
        ));
    }
    let short_items: Vec<BatchItem<'_>> = (0..2)
        .map(|i| BatchItem {
            media: false,
            reviewed_sha256: None,
            relative: Path::new(&short_names[i]),
            expected: short_ids[i],
            stage_name: OsStr::new(&short_stages[i]),
        })
        .collect();
    let short_outcomes = scratch_file_transaction::remove_batch_with_probe(
        &root,
        root_id,
        &short_items,
        Some(Instant::now() + Duration::from_secs(30)),
        |_| Ok(()),
        |_paths, _deadline| Ok(vec![Vec::new()]),
    )
    .unwrap();
    for (i, outcome) in short_outcomes.iter().enumerate() {
        assert!(
            matches!(outcome, Outcome::DeferredCheck { .. }),
            "{outcome:?}"
        );
        assert!(
            root.join(&short_names[i]).exists(),
            "file {i} must be restored on short probe output"
        );
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn recover_sweeps_restores_interrupted_native_batch_and_replays_audits() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = temp_base("recover-batch");
    let user_tmp = base.join("user-tmp");
    let state = base.join("state");
    let attempt = state.join("sweeps/crash-batch");
    fs::create_dir_all(&user_tmp).unwrap();
    fs::create_dir_all(&attempt).unwrap();
    fs::set_permissions(&user_tmp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let user_tmp = fs::canonicalize(&user_tmp).unwrap();
    let _e1 = EnvGuard::set("DISK_MAGICIAN_STATE_DIR", &state);
    let _e2 = EnvGuard::set("DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE", &user_tmp);

    let mut child = Command::new("true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();

    let mut manifest_entries = Vec::new();
    let mut staged_entries = Vec::new();
    let mut pending_paths = Vec::new();
    for i in 0..2 {
        let name = format!("diskm-temp-crash-{i}");
        let orig = user_tmp.join(&name);
        fs::write(&orig, format!("keep-{i}")).unwrap();
        let meta = fs::metadata(&orig).unwrap();
        let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
        manifest_entries.push(json!({
            "path": name,
            "kind": "regular_file",
            "dev": meta.dev(),
            "ino": meta.ino(),
            "size": meta.size(),
            "mtime_ns": mtime_ns as i64,
            "ctime_ns": ctime_ns as i64
        }));
        let stage = format!(".diskm-remove-{dead_pid}-root-crash-{i}");
        let stage_dir = user_tmp.join(&stage);
        fs::create_dir(&stage_dir).unwrap();
        fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let sm = fs::metadata(&stage_dir).unwrap();
        fs::rename(&orig, stage_dir.join("item")).unwrap();
        staged_entries.push(json!({
            "path": name,
            "stage": stage,
            "stage_identity": [sm.dev(), sm.ino()]
        }));
        pending_paths.push(name);
    }

    let root_meta = fs::metadata(&user_tmp).unwrap();
    let manifest = json!({
        "version": 1,
        "root": {"path": user_tmp, "dev": root_meta.dev(), "ino": root_meta.ino()},
        "before_epoch_seconds": 1,
        "entries": manifest_entries
    });
    let mbytes = serde_json::to_vec(&manifest).unwrap();
    let digest = format!("{:x}", Sha256::digest(&mbytes));
    fs::write(attempt.join("manifest.json"), &mbytes).unwrap();

    let log = base.join("deletions.log");
    let audit_row = format!(
        "1\tdiskm\tremove\t1\t{}/gone\t.diskm-remove-{dead_pid}-root-gone\n",
        user_tmp.display()
    );
    let resume = json!({
        "version": 1,
        "manifest_sha256": digest,
        "target_used_bytes": 1,
        "root": {"path": user_tmp, "dev": root_meta.dev(), "ino": root_meta.ino()},
        "filesystem_id": format!("system-tmp:{}:{}", root_meta.dev(), root_meta.ino()),
        "pending_paths": pending_paths,
        "receipts": [],
        "status": format!("applying:{}", pending_paths[0]),
        "native_batch": staged_entries,
        "pending_audits": [[log, audit_row]],
        "used_before_bytes": 100,
        "used_after_bytes": 100
    });
    fs::write(
        attempt.join("resume.json"),
        serde_json::to_vec(&resume).unwrap(),
    )
    .unwrap();

    let recovered = recover_sweeps(&state, &user_tmp).unwrap();
    assert_eq!(recovered.len(), 1, "{recovered:?}");
    let restored = recovered[0]["restored_batch"].as_array().unwrap();
    assert_eq!(restored.len(), 2, "{recovered:?}");
    assert!(user_tmp.join("diskm-temp-crash-0").exists());
    assert!(user_tmp.join("diskm-temp-crash-1").exists());
    assert_eq!(fs::read_to_string(&log).unwrap(), audit_row);
    // Second recovery call is a clean no-op and does not duplicate audit rows.
    assert!(recover_sweeps(&state, &user_tmp).unwrap().is_empty());
    assert_eq!(fs::read_to_string(&log).unwrap(), audit_row);
    let _ = fs::remove_dir_all(&base);
}

fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

fn setup_identity_change_env(
    label: &str,
) -> (PathBuf, PathBuf, PathBuf, u64, u64, EnvGuard, EnvGuard) {
    let base = temp_base(label);
    let user_tmp = base.join("user-tmp");
    let state = base.join("state");
    fs::create_dir_all(&user_tmp).unwrap();
    fs::create_dir_all(state.join("sweeps")).unwrap();
    fs::set_permissions(&user_tmp, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let user_tmp = fs::canonicalize(&user_tmp).unwrap();
    let meta = fs::metadata(&user_tmp).unwrap();
    let e1 = EnvGuard::set("DISK_MAGICIAN_STATE_DIR", &state);
    let e2 = EnvGuard::set("DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE", &user_tmp);
    (base, user_tmp, state, meta.dev(), meta.ino(), e1, e2)
}

fn write_attempt_manifest(attempt: &Path, root: &Path, dev: u64, ino: u64, name: &str) -> String {
    fs::create_dir_all(attempt).unwrap();
    let manifest = json!({
        "version": 1,
        "root": {"path": root, "dev": dev, "ino": ino},
        "before_epoch_seconds": 1,
        "entries": [{
            "path": name,
            "kind": "regular_file",
            "dev": dev,
            "ino": 42,
            "size": 4,
            "mtime_ns": 1_000_000_000i64,
            "ctime_ns": 1_000_000_000i64
        }]
    });
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    fs::write(attempt.join("manifest.json"), &bytes).unwrap();
    digest
}

#[test]
fn recover_sweeps_retires_stale_metadata_on_identity_change_without_payload() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (base, user_tmp, state, dev, ino, _e1, _e2) =
        setup_identity_change_env("retire-identity-change");
    let pid = dead_pid();
    let stale_dev = dev + 1;
    let log = base.join("deletions.log");
    let audit_row = format!(
        "1\tdiskm\tremove\t1\t{}/gone\t.diskm-remove-{pid}-root-gone\n",
        user_tmp.display()
    );

    let batch_dir = state.join("sweeps/stale-batch");
    let batch_digest = write_attempt_manifest(&batch_dir, &user_tmp, stale_dev, ino, "batch.tmp");
    let batch_stage = format!(".diskm-remove-{pid}-root-batch");
    fs::write(
        batch_dir.join("resume.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "manifest_sha256": batch_digest,
            "target_used_bytes": 1,
            "root": {"path": user_tmp, "dev": stale_dev, "ino": ino},
            "filesystem_id": format!("system-tmp:{stale_dev}:{ino}"),
            "pending_paths": ["batch.tmp"],
            "receipts": [],
            "status": "applying:batch.tmp",
            "native_batch": [{"path": "batch.tmp", "stage": batch_stage, "stage_identity": [stale_dev, 99]}],
            "pending_audits": [[log, audit_row]],
            "used_before_bytes": 100,
            "used_after_bytes": 100
        }))
        .unwrap(),
    )
    .unwrap();

    let single_dir = state.join("sweeps/stale-single");
    let single_digest =
        write_attempt_manifest(&single_dir, &user_tmp, stale_dev, ino, "single.tmp");
    let single_stage = format!(".diskm-remove-{pid}-root-single");
    fs::write(
        single_dir.join("resume.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "manifest_sha256": single_digest,
            "target_used_bytes": 1,
            "root": {"path": user_tmp, "dev": stale_dev, "ino": ino},
            "filesystem_id": format!("system-tmp:{stale_dev}:{ino}"),
            "pending_paths": ["single.tmp"],
            "receipts": [],
            "status": "applying:single.tmp",
            "native_stage": single_stage,
            "native_stage_identity": [stale_dev, 100],
            "used_before_bytes": 100,
            "used_after_bytes": 100
        }))
        .unwrap(),
    )
    .unwrap();

    let recovery = recover_sweeps(&state, &user_tmp).unwrap();
    assert_eq!(recovery.len(), 2, "{recovery:?}");
    assert!(
        recovery.iter().all(|entry| entry.get("error").is_none()),
        "stale metadata without payload must not fail recovery: {recovery:?}"
    );
    assert!(
        recovery
            .iter()
            .all(|entry| entry.get("retired_stale_metadata").is_some()),
        "{recovery:?}"
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), audit_row);
    for dir in [&batch_dir, &single_dir] {
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("resume.json")).unwrap()).unwrap();
        assert!(
            saved["status"]
                .as_str()
                .unwrap_or("")
                .starts_with("retired:"),
            "{saved:?}"
        );
        assert!(saved.get("native_batch").is_none());
        assert!(saved.get("native_stage").is_none());
    }
    assert!(recover_sweeps(&state, &user_tmp).unwrap().is_empty());
    assert_eq!(fs::read_to_string(&log).unwrap(), audit_row);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn recover_sweeps_fails_closed_when_payload_or_quarantine_remains_on_identity_change() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (base, user_tmp, state, dev, ino, _e1, _e2) =
        setup_identity_change_env("keep-identity-change");
    let pid = dead_pid();
    let stale_dev = dev + 1;

    let batch_stage = format!(".diskm-remove-{pid}-root-batch");
    fs::create_dir(user_tmp.join(&batch_stage)).unwrap();
    let batch_dir = state.join("sweeps/live-payload-batch");
    let batch_digest = write_attempt_manifest(&batch_dir, &user_tmp, stale_dev, ino, "batch.tmp");
    fs::write(
        batch_dir.join("resume.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "manifest_sha256": batch_digest,
            "target_used_bytes": 1,
            "root": {"path": user_tmp, "dev": stale_dev, "ino": ino},
            "filesystem_id": format!("system-tmp:{stale_dev}:{ino}"),
            "pending_paths": ["batch.tmp"],
            "receipts": [],
            "status": "applying:batch.tmp",
            "native_batch": [{"path": "batch.tmp", "stage": batch_stage, "stage_identity": [stale_dev, 99]}],
            "used_before_bytes": 100,
            "used_after_bytes": 100
        }))
        .unwrap(),
    )
    .unwrap();

    let single_stage = format!(".diskm-remove-{pid}-root-single");
    fs::create_dir(user_tmp.join(&single_stage)).unwrap();
    let single_dir = state.join("sweeps/live-payload-single");
    let single_digest =
        write_attempt_manifest(&single_dir, &user_tmp, stale_dev, ino, "single.tmp");
    fs::write(
        single_dir.join("resume.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "manifest_sha256": single_digest,
            "target_used_bytes": 1,
            "root": {"path": user_tmp, "dev": stale_dev, "ino": ino},
            "filesystem_id": format!("system-tmp:{stale_dev}:{ino}"),
            "pending_paths": ["single.tmp"],
            "receipts": [],
            "status": "applying:single.tmp",
            "native_stage": single_stage,
            "native_stage_identity": [stale_dev, 100],
            "used_before_bytes": 100,
            "used_after_bytes": 100
        }))
        .unwrap(),
    )
    .unwrap();

    let quar_dir = state.join("sweeps/live-quarantine");
    let quar_digest = write_attempt_manifest(&quar_dir, &user_tmp, stale_dev, ino, "quar.tmp");
    let quar_stage = format!(".diskm-remove-{pid}-root-quar");
    fs::write(
        quar_dir.join("resume.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "manifest_sha256": quar_digest,
            "target_used_bytes": 1,
            "root": {"path": user_tmp, "dev": stale_dev, "ino": ino},
            "filesystem_id": format!("system-tmp:{stale_dev}:{ino}"),
            "pending_paths": ["quar.tmp"],
            "receipts": [],
            "status": "applying:quar.tmp",
            "in_flight_quarantine_id": "0123456789abcdef",
            "native_batch": [{"path": "quar.tmp", "stage": quar_stage, "stage_identity": [stale_dev, 101]}],
            "used_before_bytes": 100,
            "used_after_bytes": 100
        }))
        .unwrap(),
    )
    .unwrap();

    let recovery = recover_sweeps(&state, &user_tmp).unwrap();
    assert_eq!(recovery.len(), 3, "{recovery:?}");
    assert!(
        recovery.iter().all(|entry| entry.get("error").is_some()),
        "existing staged payload or quarantine id must fail closed: {recovery:?}"
    );
    for dir in [&batch_dir, &single_dir, &quar_dir] {
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("resume.json")).unwrap()).unwrap();
        assert!(
            saved["status"]
                .as_str()
                .unwrap_or("")
                .starts_with("applying:"),
            "{saved:?}"
        );
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn retire_cleans_orphaned_root_stage_after_same_uuid_dev_change_and_fails_closed_otherwise() {
    let _env_lock = TEST_ENV_LOCK.lock().unwrap();
    let base = temp_base("orphaned-root-stage-remount");
    let log_path = base.join("deletions.log");
    let _log_guard = EnvGuard::set("DISK_MAGICIAN_DELETION_LOG", &log_path);
    let root = base.join("scratch");
    let state = base.join("state");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&state).unwrap();
    let root_meta = fs::metadata(&root).unwrap();
    let current_dev = root_meta.dev();
    let stale_dev = current_dev.wrapping_add(7);
    let pid = dead_pid();

    let stage_name = format!(".diskm-remove-{pid}-root-1797807021491996939");
    let stage_dir = root.join(&stage_name);
    fs::create_dir(&stage_dir).unwrap();
    fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(stage_dir.join("item"), b"old staged bytes").unwrap();
    let stage_ino = fs::symlink_metadata(&stage_dir).unwrap().ino();

    let make_state = |rel: &str, id: Option<(u64, u64)>| ResumeState {
        version: 1,
        manifest_sha256: "deadbeef".into(),
        target_used_bytes: 1,
        root: Root {
            path: root.clone(),
            dev: stale_dev,
            ino: root_meta.ino(),
        },
        filesystem_id: "133d7f25-2b59-463c-897e-97d8c07a0d6d".into(),
        pending_paths: VecDeque::from([rel.to_owned()]),
        receipts: Vec::new(),
        status: format!("applying:{rel}"),
        in_flight_quarantine_id: None,
        native_stage: Some(stage_name.clone()),
        native_stage_identity: id,
        native_batch: Vec::new(),
        pending_audit: None,
        pending_audits: Vec::new(),
        used_before_bytes: Some(100),
        used_after_bytes: Some(100),
    };
    let err = || io::Error::other("Scratch root or filesystem identity changed");
    let resume = state.join("resume.json");

    // 1. Different UUID (same_dev == None) fails closed and keeps stage dir.
    let mut s_diff_uuid = make_state("runs/20261220/gone/map.rs", Some((stale_dev, stage_ino)));
    assert!(retire_if_stale_with_dev(&resume, &mut s_diff_uuid, err(), None).is_err());
    assert!(stage_dir.join("item").exists());

    // 2. Mismatched stage inode fails closed and keeps stage dir.
    let mut s_bad_ino = make_state(
        "runs/20261220/gone/map.rs",
        Some((stale_dev, stage_ino.wrapping_add(1))),
    );
    assert!(retire_if_stale_with_dev(&resume, &mut s_bad_ino, err(), Some(current_dev)).is_err());
    assert!(stage_dir.join("item").exists());

    // 3. Original parent directory still exists -> fails closed and keeps stage dir.
    fs::create_dir_all(root.join("runs/20261220/still-here")).unwrap();
    let mut s_parent_present = make_state(
        "runs/20261220/still-here/map.rs",
        Some((stale_dev, stage_ino)),
    );
    assert!(
        retire_if_stale_with_dev(&resume, &mut s_parent_present, err(), Some(current_dev)).is_err()
    );
    assert!(stage_dir.join("item").exists());

    // 4. Unexpected extra file inside stage dir -> fails closed.
    fs::write(stage_dir.join("unexpected"), b"extra").unwrap();
    let mut s_extra = make_state("runs/20261220/gone/map.rs", Some((stale_dev, stage_ino)));
    assert!(retire_if_stale_with_dev(&resume, &mut s_extra, err(), Some(current_dev)).is_err());
    assert!(stage_dir.join("item").exists());
    fs::remove_file(stage_dir.join("unexpected")).unwrap();

    // 5. Same verified UUID (Some(current_dev)), matching stage inode, missing parent, only regular `item`
    //    -> removes orphaned stage dir and retires stale metadata.
    let mut s_ok = make_state("runs/20261220/gone/map.rs", Some((stale_dev, stage_ino)));
    let retired = retire_if_stale_with_dev(&resume, &mut s_ok, err(), Some(current_dev)).unwrap();
    assert_eq!(
        retired.as_deref(),
        Some("Scratch root or filesystem identity changed")
    );
    assert!(!stage_dir.exists());
    assert!(s_ok.native_stage.is_none());
    assert!(s_ok.native_stage_identity.is_none());
    assert_eq!(
        s_ok.status,
        "retired:Scratch root or filesystem identity changed"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn private_payload_changed_before_staging_is_restored() {
    use crate::scratch_file_transaction::{self, BatchItem, FileIdentity, Outcome};
    let base = temp_base("private-change");
    let root = base.join("scratch");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let root = root.canonicalize().unwrap();
    let meta = fs::metadata(&root).unwrap();
    let path = root.join("capture.png");
    fs::write(&path, b"original").unwrap();
    let initial = fs::metadata(&path).unwrap();
    let digest = format!("{:x}", Sha256::digest(b"original"));
    let stage = format!(".diskm-remove-{}-root-private", std::process::id());
    let item = BatchItem {
        relative: Path::new("capture.png"),
        expected: FileIdentity::read(&initial),
        stage_name: OsStr::new(&stage),
        media: false,
        reviewed_sha256: Some(&digest),
    };
    let result = scratch_file_transaction::remove_batch_with_probe(
        &root,
        (meta.dev(), meta.ino()),
        &[item],
        None,
        |_| {
            fs::write(&path, b"new-data")?;
            File::open(&path)?.set_modified(initial.modified()?)?;
            Ok(())
        },
        |_, _| Ok(vec![vec![]]),
    )
    .unwrap();
    assert!(matches!(result[0], Outcome::RestoredMismatch));
    assert_eq!(fs::read(&path).unwrap(), b"new-data");
}

#[test]
fn private_manifest_cannot_be_replayed_without_a_new_upload() {
    let base = temp_base("private-replay");
    let (path, resume, _, _, files) = setup_temp_manifest(&base, 1);
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["private_sha256"] = json!("old-verified-proof");
    let bytes = serde_json::to_vec(&manifest).unwrap();
    fs::write(&path, &bytes).unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let err = apply(&path, &digest, &resume, 1, &[], true, None)
        .err()
        .unwrap();
    assert!(err.to_string().contains("fresh qualification"), "{err}");
    assert!(files[0].exists());
}

#[test]
fn private_staged_media_restores_on_late_veto() {
    use crate::scratch_file_transaction::{self, BatchItem, FileIdentity, Outcome};
    let _lock = TEST_ENV_LOCK.lock().unwrap();
    for veto in [
        "hold",
        "lease",
        "cwd",
        "rewrite",
        "locked",
        "replacement",
        "open",
        "none",
    ] {
        let base = temp_base("late-veto");
        let root = base.join("scratch");
        let dir = root.join("media");
        let path = dir.join("capture.png");
        let state = base.join("state");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(state.join("worktree_leases")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let config = base.join("config.json");
        fs::write(&config, br#"{"scratch_independent_media_roots":["media"]}"#).unwrap();
        let _config = EnvGuard::set("DISK_MAGICIAN_CONFIG", &config);
        let _state = EnvGuard::set("DISK_MAGICIAN_STATE_DIR", &state);
        fs::write(&path, b"original").unwrap();
        let meta = fs::metadata(&root).unwrap();
        let digest = format!("{:x}", Sha256::digest(b"original"));
        let stage = format!(".diskm-remove-{}-root-private", std::process::id());
        let item = BatchItem {
            relative: Path::new("media/capture.png"),
            expected: FileIdentity::read(&fs::metadata(&path).unwrap()),
            stage_name: OsStr::new(&stage),
            media: true,
            reviewed_sha256: Some(&digest),
        };
        let mut child = None;
        let mut lock = None;
        let mut opened = None;
        let result = scratch_file_transaction::remove_batch_with_probe(
            &root,
            (meta.dev(), meta.ino()),
            &[item],
            None,
            |_| Ok(()),
            |paths, _| {
                assert!(!path.exists());
                match veto {
                    // The probe runs after hashing and before commit.
                    "rewrite" => fs::write(paths[0], b"modified")?,
                    "locked" | "replacement" => {
                        lock = Some(crate::evidence_holds::UpdateLock::acquire(&state)?);
                        if veto == "replacement" {
                            fs::rename(paths[0], dir.join("retained.png"))?;
                        }
                        fs::write(paths[0], b"modified")?;
                    }
                    "open" => opened = Some(File::open(paths[0])?),
                    "hold" => fs::write(
                        state.join("evidence-holds.json"),
                        json!({path.to_str().unwrap():"late"}).to_string(),
                    )?,
                    "lease" => {
                        let m = fs::metadata(&dir)?;
                        fs::write(state.join("worktree_leases/new.json"),json!({"path":dir,"checkout_dev":m.dev(),"checkout_ino":m.ino(),"kind":"worktree","owners":[{"pid":std::process::id()}]}).to_string())?;
                    }
                    "cwd" => {
                        child = Some(Command::new("sleep").arg("15").current_dir(&dir).spawn()?)
                    }
                    _ => {}
                }
                Ok(vec![vec![]])
            },
        );
        if let Some(mut c) = child {
            let _ = c.kill();
            c.wait().unwrap();
        }
        let outcomes = result.unwrap();
        if veto == "none" {
            assert!(!path.exists(), "{outcomes:?}");
        } else {
            assert!(
                matches!(
                    outcomes[0],
                    Outcome::DeferredCheck { .. } | Outcome::RestoredMismatch
                ),
                "{veto}: {outcomes:?}"
            );
            let changed = matches!(veto, "locked" | "replacement" | "rewrite");
            assert_eq!(
                fs::read(&path).unwrap(),
                if changed { b"modified" } else { b"original" }
            );
            if veto == "replacement" {
                assert_eq!(fs::read(dir.join("retained.png")).unwrap(), b"original");
            }
        }
    }
}

#[test]
fn private_media_guard_excludes_producer_after_ancestor_scan() {
    let _env = TEST_ENV_LOCK.lock().unwrap();
    let base = temp_base("producer-fence");
    let root = base.join("scratch");
    let dir = root.join("media/review");
    let state = base.join("state");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let config = base.join("config.json");
    fs::write(&config, br#"{"scratch_independent_media_roots":["media"]}"#).unwrap();
    let _config = EnvGuard::set("DISK_MAGICIAN_CONFIG", &config);
    let _state = EnvGuard::set("DISK_MAGICIAN_STATE_DIR", &state);
    let rel = Path::new("media/review/capture.png");
    let staged = root.join("staged");
    fs::write(&staged, b"unchanged").unwrap();
    let m = fs::metadata(&dir).unwrap();
    let lease = state.join("worktree_leases/covering.json");
    let bytes=serde_json::to_vec(&json!({"path":dir,"checkout_dev":m.dev(),"checkout_ino":m.ino(),"kind":"worktree","owners":[{"pid":std::process::id()}]})).unwrap();
    let guard = staged_media_guard(&root, rel, &staged, None).unwrap();
    // All ancestors have been inspected. A new lease cannot become active
    // during the protected commit interval, even for an unchanged file.
    let publish = || scratch_lease::publish_lease(&lease, &bytes, Some(std::time::Instant::now()));
    let err = std::thread::scope(|scope| scope.spawn(publish).join().unwrap().unwrap_err());
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(!lease.exists());
    drop(guard);
    publish().unwrap();
    assert!(staged_media_guard(&root, rel, &staged, None).is_err());
    assert_eq!(fs::read(staged).unwrap(), b"unchanged");
}

#[test]
fn ordinary_media_preview_and_apply_agree_on_age_overrides() {
    let _env = TEST_ENV_LOCK.lock().unwrap();
    let base = temp_base("age-override");
    let root = base.join("scratch");
    let path = root.join("media/capture.png");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let config = base.join("config.json");
    fs::write(&config, br#"{"scratch_independent_media_roots":["media"]}"#).unwrap();
    let _config = EnvGuard::set("DISK_MAGICIAN_CONFIG", &config);
    let _state = EnvGuard::set("DISK_MAGICIAN_STATE_DIR", &base.join("state"));
    let r = fs::metadata(&root).unwrap();
    let root = Root {
        path: root,
        dev: r.dev(),
        ino: r.ino(),
    };
    let floor = crate::time_windows::CONTENT_FLOOR_HOURS;
    for (age, requested, ordinary_verdict, backup_verdict, apply_eligible, verified_eligible) in [
        (
            floor - 1,
            floor,
            "kept:recent-activity",
            "kept:recent-activity",
            false,
            false,
        ),
        (
            floor + 1,
            floor,
            "kept:private-backup-required",
            "private-backup-required",
            false,
            true,
        ),
        (49, floor, "remove", "remove", true, true),
        (
            floor + 1,
            floor + 2,
            "kept:recent-activity",
            "kept:recent-activity",
            false,
            false,
        ),
    ] {
        fs::write(&path, b"capture").unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(u64::from(age) * 3600))
            .unwrap();
        let m = fs::metadata(&path).unwrap();
        let entry = Entry {
            path: "media/capture.png".into(),
            kind: "regular_file".into(),
            dev: Some(m.dev()),
            ino: Some(m.ino()),
            size: Some(m.size()),
            mtime_ns: Some(m.mtime() * 1_000_000_000 + m.mtime_nsec()),
            ctime_ns: Some(m.ctime() * 1_000_000_000 + m.ctime_nsec()),
        };
        let cutoff = crate::preview::current_cutoff(requested).unwrap();
        let report = crate::scratch_sweep::qualify_queue(
            std::slice::from_ref(&path),
            &root.path,
            ordinary_cutoff(cutoff).unwrap(),
            crate::scan::ScanOptions {
                deadline: Duration::from_secs(30),
                max_entries: usize::MAX,
            },
            1,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(report.entries[0].verdict, ordinary_verdict);
        let backup_report = crate::scratch_sweep::qualify_queue_with_backup_candidate(
            std::slice::from_ref(&path),
            &root.path,
            crate::preview::current_cutoff(requested).unwrap(),
            crate::scan::ScanOptions {
                deadline: Duration::from_secs(30),
                max_entries: usize::MAX,
            },
            1,
            true,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(backup_report.entries[0].verdict, backup_verdict);
        assert_eq!(
            cleanup_policy(&root, &entry, cutoff, false).is_ok(),
            apply_eligible
        );
        assert_eq!(
            cleanup_policy(&root, &entry, cutoff, true).is_ok(),
            verified_eligible
        );
    }
}
