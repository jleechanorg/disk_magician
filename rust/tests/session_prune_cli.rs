use serde_json::{json, Value};
use std::fs::{self, File};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn diskm(home: &Path, log: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(args)
        .env("HOME", home)
        .env("DISK_MAGICIAN_DELETION_LOG", log)
        .env_remove("DISK_MAGICIAN_STATE_DIR")
        .output()
        .expect("run diskm")
}

fn set_mtime_days_ago(path: &Path, days: u64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ts = (now - days * 86_400) as libc::time_t;
    let times = [
        libc::timespec {
            tv_sec: ts,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: ts,
            tv_nsec: 0,
        },
    ];
    let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed on {}", path.display());
}

fn make_temp_home(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "diskm-session-prune-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn write_aged(path: &Path, content: &[u8], days_ago: u64) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    set_mtime_days_ago(path, days_ago);
}

#[test]
fn rejects_min_days_below_30d_floor() {
    let home = make_temp_home("reject");
    let log = home.join("deletions.log");
    let old = home.join(".codex/sessions/2026/01/old.jsonl");
    write_aged(&old, b"old-session-data\n", 100);

    for bad in ["0", "15", "29"] {
        let out = diskm(
            &home,
            &log,
            &["session-prune", "--clean", "--min-days", bad],
        );
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad}");
        assert!(old.exists(), "file must remain untouched on rejected {bad}");
    }
    let rel_state = diskm(
        &home,
        &log,
        &["session-prune", "--state-dir", "relative/state"],
    );
    assert_eq!(rel_state.status.code(), Some(2));
    let overflow = diskm(
        &home,
        &log,
        &["session-prune", "--deadline-ms", "18446744073709551615"],
    );
    assert!(matches!(overflow.status.code(), Some(0 | 2)));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn preview_and_clean_only_remove_unprotected_files_older_than_30d() {
    let home = make_temp_home("clean");
    let log = home.join("deletions.log");
    let state = home.join("state");

    // Eligible (>30d regular files across all 6 stores)
    let codex_old = home.join(".codex/sessions/2026/01/rollout-old.jsonl");
    let codex_arch_old = home.join(".codex/sessions_archive/2026/01/arch-old.jsonl");
    let claude_old = home.join(".claude/projects/proj-a/subagents/old.jsonl");
    let brain_old = home.join(".gemini/antigravity-cli/brain/conv-1/steps/old.txt");
    let hermes_old = home.join(".hermes/sessions/old.jsonl");
    let pi_old = home.join(".pi/agent/sessions/old.jsonl");
    for p in [
        &codex_old,
        &codex_arch_old,
        &claude_old,
        &brain_old,
        &hermes_old,
        &pi_old,
    ] {
        write_aged(p, &[b'x'; 8192], 31);
    }

    // Must be preserved (<30d)
    let codex_29d = home.join(".codex/sessions/2026/09/rollout-29d.jsonl");
    let claude_7d = home.join(".claude/projects/proj-a/recent.jsonl");
    write_aged(&codex_29d, b"keep-29d", 29);
    write_aged(&claude_7d, b"keep-7d", 7);

    // Must be preserved even when >30d (memory, sqlite/db + backups, settings, out-of-scope roots, symlinks)
    let memory_file = home.join(".claude/projects/proj-a/memory/feedback.md");
    let memory_md = home.join(".claude/projects/proj-a/MEMORY.md");
    let sqlite_file = home.join(".claude/projects/proj-a/cache.sqlite");
    let sqlite3_file = home.join(".claude/projects/proj-a/index.sqlite3");
    let sqlite_backup = home.join(".claude/projects/proj-a/state.sqlite.backup");
    let db_file = home.join(".hermes/sessions/index.db-wal");
    let db_journal = home.join(".hermes/sessions/index.db-journal");
    let db_bak = home.join(".hermes/sessions/state.db.bak");
    let settings_file = home.join(".claude/projects/proj-a/settings.json");
    let codex_state_db = home.join(".codex/state_5.sqlite");
    let codex_log = home.join(".codex/log/codex.log");
    let conv_pb = home.join(".gemini/antigravity-cli/conversations/old.pb");
    let external_target = home.join("outside_secret.txt");
    for p in [
        &memory_file,
        &memory_md,
        &sqlite_file,
        &sqlite3_file,
        &sqlite_backup,
        &db_file,
        &db_journal,
        &db_bak,
        &settings_file,
        &codex_state_db,
        &codex_log,
        &conv_pb,
        &external_target,
    ] {
        write_aged(p, b"protected-data", 120);
    }
    let symlink_inside = home.join(".codex/sessions/2026/01/link.jsonl");
    symlink(&external_target, &symlink_inside).unwrap();

    // Preview does not delete anything
    let prev_out = diskm(
        &home,
        &log,
        &["session-prune", "--state-dir", state.to_str().unwrap()],
    );
    assert!(prev_out.status.success(), "{:?}", prev_out);
    let prev: Value = serde_json::from_slice(&prev_out.stdout).unwrap();
    assert_eq!(prev["mode"], "preview");
    assert_eq!(prev["min_days"], 30);
    assert_eq!(prev["totals"]["eligible_files"], 6);
    assert_eq!(prev["totals"]["removed_files"], 0);
    assert!(codex_old.exists());
    assert!(!log.exists());

    // Clean removes only the 6 eligible >30d files and prunes now-empty child dirs
    let clean_out = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert!(clean_out.status.success(), "{:?}", clean_out);
    let clean: Value = serde_json::from_slice(&clean_out.stdout).unwrap();
    assert_eq!(clean["mode"], "clean");
    assert_eq!(clean["totals"]["removed_files"], 0);
    assert_eq!(clean["totals"]["recovery_required"], 6);
    assert_eq!(clean["totals"]["recovery_verified"], 0);
    assert_eq!(clean["totals"]["freed_bytes"], 0);
    assert!(clean["totals"]["protected_skipped"].as_u64().unwrap() >= 8);

    for p in [
        &codex_old,
        &codex_arch_old,
        &claude_old,
        &brain_old,
        &hermes_old,
        &pi_old,
    ] {
        assert!(
            p.exists(),
            "session needs verified private backup: {}",
            p.display()
        );
    }
    assert!(home.join(".claude/projects/proj-a/subagents").is_dir());
    assert!(home.join(".hermes/sessions").is_dir());

    for p in [
        &codex_29d,
        &claude_7d,
        &memory_file,
        &memory_md,
        &sqlite_file,
        &sqlite3_file,
        &sqlite_backup,
        &db_file,
        &db_journal,
        &db_bak,
        &settings_file,
        &codex_state_db,
        &codex_log,
        &conv_pb,
        &external_target,
    ] {
        assert!(p.exists(), "protected path {} must survive", p.display());
    }
    assert!(fs::symlink_metadata(&symlink_inside).is_ok());

    assert!(
        !fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .any(|row| row.contains(".jsonl") || row.contains("old.txt")),
        "retained sessions do not emit deletion audit rows"
    );
    let receipts = fs::read_dir(state.join("receipts/session-prune"))
        .unwrap()
        .count();
    assert!(receipts >= 2);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn verified_private_sixty_day_backup_allows_staged_session_removal() {
    use sha2::{Digest, Sha256};
    let home = make_temp_home("private-backup");
    let log = home.join("deletions.log");
    let state = home.join("state");
    let session = home.join(".codex/sessions/old.jsonl");
    let content = b"recoverable private conversation\n";
    write_aged(&session, content, 31);
    let audience = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                "gs://private",
                &json!([{"type":"project","id":"test"}]),
                &vec![json!({"bindings": []}), json!({"bindings": []})],
            ))
            .unwrap()
        )
    );
    let config = home.join("config.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "session_private_media_offload": {
                "bucket":"private", "prefix":"sessions", "durable":false,
                "retention_days":60, "audience_sha256":audience,
                "reviewed":{".codex/sessions/old.jsonl":format!("{:x}", Sha256::digest(content))}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let bin = home.join("mock-bin");
    fs::create_dir_all(&bin).unwrap();
    let capture = home.join("uploaded-bytes");
    let mock = bin.join("gcloud");
    fs::write(&mock, format!(r##"#!/bin/sh
set -eu
case "$*" in
  *"--raw"*) echo '{{"projectNumber":"123"}}'; exit 0 ;;
  *get-ancestors*) echo '[{{"type":"project","id":"test"}}]'; exit 0 ;;
  *managed-folders*) echo '[]'; exit 0 ;;
  *get-iam-policy*) echo '{{"bindings":[]}}'; exit 0 ;;
  *"buckets describe"*) echo '{{"public_access_prevention":"enforced","uniform_bucket_level_access":true,"lifecycle_config":{{"rule":[{{"action":{{"type":"Delete"}},"condition":{{"age":60,"matchesPrefix":["sessions/"]}}}}]}}}}'; exit 0 ;;
  *"storage cp"*) /bin/cat > "{}"; exit 0 ;;
  *"objects describe"*) echo '{{"generation":"42","size":"{}"}}'; exit 0 ;;
  *"storage cat"*) /bin/cat "{}"; exit 0 ;;
  *) exit 1 ;;
esac
"##, capture.display(), content.len(), capture.display())).unwrap();
    let mut permissions = fs::metadata(&mock).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&mock, permissions).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("DISK_MAGICIAN_CONFIG", &config)
        .env("DISK_MAGICIAN_DELETION_LOG", &log)
        .env("PATH", &bin)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["totals"]["removed_files"], 1, "report: {report:#}");
    assert_eq!(
        report["totals"]["recovery_verified"], 1,
        "report: {report:#}"
    );
    assert!(!session.exists());
    assert_eq!(fs::read(&capture).unwrap(), content);
    let receipt_dir = state.join("session-prune-intent");
    let receipts = fs::read_dir(receipt_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "recovery")
        })
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 1);
    assert!(fs::read_to_string(receipts[0].path())
        .unwrap()
        .contains("#42"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn reviewed_session_keys_are_qualified_by_store_root() {
    use sha2::{Digest, Sha256};
    let home = make_temp_home("private-backup-store-keys");
    let log = home.join("deletions.log");
    let state = home.join("state");
    let codex = home.join(".codex/sessions/2026/x.jsonl");
    let claude = home.join(".claude/projects/2026/x.jsonl");
    let codex_bytes = b"reviewed codex conversation\n";
    let claude_bytes = b"different claude conversation\n";
    write_aged(&codex, codex_bytes, 31);
    write_aged(&claude, claude_bytes, 31);
    let audience = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                "gs://private",
                &json!([{"type":"project","id":"test"}]),
                &vec![json!({"bindings": []}), json!({"bindings": []})],
            ))
            .unwrap()
        )
    );
    let config = home.join("config.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "session_private_media_offload": {
                "bucket":"private", "prefix":"sessions", "durable":false,
                "retention_days":60, "audience_sha256":audience,
                "reviewed":{".codex/sessions/2026/x.jsonl":format!("{:x}", Sha256::digest(codex_bytes))}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let bin = home.join("mock-bin");
    fs::create_dir_all(&bin).unwrap();
    let capture = home.join("uploaded-bytes");
    let mock = bin.join("gcloud");
    fs::write(&mock, format!(r##"#!/bin/sh
set -eu
case "$*" in
  *"--raw"*) echo '{{"projectNumber":"123"}}'; exit 0 ;;
  *get-ancestors*) echo '[{{"type":"project","id":"test"}}]'; exit 0 ;;
  *managed-folders*) echo '[]'; exit 0 ;;
  *get-iam-policy*) echo '{{"bindings":[]}}'; exit 0 ;;
  *"buckets describe"*) echo '{{"public_access_prevention":"enforced","uniform_bucket_level_access":true,"lifecycle_config":{{"rule":[{{"action":{{"type":"Delete"}},"condition":{{"age":60,"matchesPrefix":["sessions/"]}}}}]}}}}'; exit 0 ;;
  *"storage cp"*) /bin/cat > "{}"; exit 0 ;;
  *"objects describe"*) echo '{{"generation":"42","size":"{}"}}'; exit 0 ;;
  *"storage cat"*) /bin/cat "{}"; exit 0 ;;
  *) exit 1 ;;
esac
"##, capture.display(), codex_bytes.len(), capture.display())).unwrap();
    let mut permissions = fs::metadata(&mock).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&mock, permissions).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("DISK_MAGICIAN_CONFIG", &config)
        .env("DISK_MAGICIAN_DELETION_LOG", &log)
        .env("PATH", &bin)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["totals"]["removed_files"], 1, "report: {report:#}");
    assert_eq!(
        report["totals"]["recovery_verified"], 1,
        "report: {report:#}"
    );
    assert!(
        !codex.exists(),
        "the exact store-qualified review should authorize Codex"
    );
    assert!(
        claude.exists(),
        "the Codex digest must not authorize Claude at the same relative path"
    );
    assert_eq!(fs::read(&capture).unwrap(), codex_bytes);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn same_inode_rewrite_after_backup_is_restored_and_kept() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    let home = make_temp_home("private-backup-race");
    let log = home.join("deletions.log");
    let state = home.join("state");
    let session = home.join(".codex/sessions/old.jsonl");
    let original = b"recoverable private conversation\n";
    let changed = b"modified private conversation!!!\n";
    assert_eq!(original.len(), changed.len());
    write_aged(&session, original, 31);
    let original_meta = fs::metadata(&session).unwrap();
    let audience = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                "gs://private",
                &json!([{"type":"project","id":"test"}]),
                &vec![json!({"bindings": []}), json!({"bindings": []})],
            ))
            .unwrap()
        )
    );
    let config = home.join("config.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "session_private_media_offload": {
                "bucket":"private", "prefix":"sessions", "durable":false,
                "retention_days":60, "audience_sha256":audience,
                "reviewed":{".codex/sessions/old.jsonl":format!("{:x}", Sha256::digest(original))}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let bin = home.join("mock-bin");
    fs::create_dir_all(&bin).unwrap();
    let capture = home.join("uploaded-bytes");
    let mock = bin.join("gcloud");
    fs::write(&mock, format!(r##"#!/bin/sh
set -eu
case "$*" in
  *"--raw"*) echo '{{"projectNumber":"123"}}'; exit 0 ;;
  *get-ancestors*) echo '[{{"type":"project","id":"test"}}]'; exit 0 ;;
  *managed-folders*) echo '[]'; exit 0 ;;
  *get-iam-policy*) echo '{{"bindings":[]}}'; exit 0 ;;
  *"buckets describe"*) echo '{{"public_access_prevention":"enforced","uniform_bucket_level_access":true,"lifecycle_config":{{"rule":[{{"action":{{"type":"Delete"}},"condition":{{"age":60,"matchesPrefix":["sessions/"]}}}}]}}}}'; exit 0 ;;
  *"storage cp"*) /bin/cat > "{}"; exit 0 ;;
  *"objects describe"*) echo '{{"generation":"42","size":"{}"}}'; exit 0 ;;
  *"storage cat"*) /bin/cat "{}"; exit 0 ;;
  *) exit 1 ;;
esac
"##, capture.display(), original.len(), capture.display())).unwrap();
    let mut permissions = fs::metadata(&mock).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&mock, permissions).unwrap();

    fs::create_dir_all(&state).unwrap();
    let lock = File::create(state.join("evidence-holds.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let mut child = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("DISK_MAGICIAN_CONFIG", &config)
        .env("DISK_MAGICIAN_DELETION_LOG", &log)
        .env("PATH", &bin)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    // The rename precedes the first digest check. Wait for its receipt
    // so the rewrite exercises the final check under the hold lock.
    let intents = state.join("session-prune-intent");
    let staged = loop {
        if let Some(receipt) = fs::read_dir(&intents)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "recovery"))
        {
            let intent: Value =
                serde_json::from_slice(&fs::read(receipt.with_extension("json")).unwrap()).unwrap();
            break session
                .parent()
                .unwrap()
                .join(intent["stage_rel"].as_str().unwrap());
        }
        assert!(
            child.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "session should have a recovery receipt before hold lock is released"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let staged_ino = fs::metadata(&staged).unwrap().ino();
    let cpath = std::ffi::CString::new(staged.to_str().unwrap()).unwrap();
    let old_sec = original_meta.mtime() as libc::time_t;
    let old_nsec = original_meta.mtime_nsec() as libc::c_long;
    let mut file = File::options().write(true).open(&staged).unwrap();
    file.write_all(changed).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let times = [libc::timespec {
        tv_sec: old_sec,
        tv_nsec: old_nsec,
    }; 2];
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) },
        0
    );
    assert_eq!(fs::metadata(&staged).unwrap().ino(), staged_ino);
    drop(lock);

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["totals"]["removed_files"], 0, "report: {report:#}");
    assert_eq!(fs::read(&session).unwrap(), changed);
    assert_eq!(fs::metadata(&session).unwrap().ino(), staged_ino);
    assert_eq!(fs::read(&capture).unwrap(), original);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn failed_private_backup_keeps_staged_session_source() {
    use sha2::{Digest, Sha256};
    let home = make_temp_home("private-backup-failure");
    let log = home.join("deletions.log");
    let state = home.join("state");
    let session = home.join(".codex/sessions/old.jsonl");
    let content = b"keep me when backup proof fails\n";
    write_aged(&session, content, 31);
    let config = home.join("config.json");
    let audience = format!("{:x}", Sha256::digest(b"reviewed private audience"));
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "session_private_media_offload": {
                "bucket":"private", "prefix":"sessions", "durable":false,
                "retention_days":60, "audience_sha256":audience,
                "reviewed":{".codex/sessions/old.jsonl":format!("{:x}", Sha256::digest(b"different bytes"))}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("DISK_MAGICIAN_CONFIG", &config)
        .env("DISK_MAGICIAN_DELETION_LOG", &log)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["totals"]["removed_files"], 0);
    assert_eq!(report["totals"]["recovery_required"], 1);
    assert_eq!(report["totals"]["recovery_verified"], 0);
    assert_eq!(fs::read(&session).unwrap(), content);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn default_prunes_only_named_gemini_artifacts_after_7d() {
    let home = make_temp_home("gemini-artifacts");
    let log = home.join("deletions.log");
    let state = home.join("state");
    let brain = home.join(".gemini/antigravity-cli/brain/123e4567-e89b-12d3-a456-426614174000");

    let held = brain.join(".system_generated/steps/24/output.txt");
    write_aged(&held, b"held", 10);
    fs::create_dir_all(&state).unwrap();
    fs::write(
        state.join("evidence-holds.json"),
        serde_json::to_vec(&json!({
            (held.parent().unwrap().to_str().unwrap()): "manual:active"
        }))
        .unwrap(),
    )
    .unwrap();
    let old_step = brain.join(".system_generated/steps/27/output.txt");
    let old_task = brain.join(".system_generated/tasks/task-27.log");
    let old_media = brain.join(".system_generated/logs/media/step_27_media_0.jpg");
    let old_transcript = brain.join(".system_generated/logs/transcript.jsonl");
    for path in [&old_step, &old_task, &old_media] {
        write_aged(path, b"generated artifact", 10);
    }
    write_aged(&old_transcript, b"conversation record", 95);

    let fresh_step = brain.join(".system_generated/steps/28/output.txt");
    let unrelated_step = brain.join(".system_generated/steps/27/notes.txt");
    let scratch_image = brain.join("scratch/step_27_media_1.jpg");
    let other_store = home.join(".codex/sessions/2026/12/output.txt");
    write_aged(&fresh_step, b"recent", 2);
    let transcript_chunk = brain.join(".system_generated/logs/chunks/transcript/00000000.jsonl");
    for path in [
        &transcript_chunk,
        &unrelated_step,
        &scratch_image,
        &other_store,
    ] {
        write_aged(path, b"keep", 10);
    }

    let preview_out = diskm(
        &home,
        &log,
        &["session-prune", "--state-dir", state.to_str().unwrap()],
    );
    assert!(preview_out.status.success(), "{:?}", preview_out);
    let preview: Value = serde_json::from_slice(&preview_out.stdout).unwrap();
    assert_eq!(preview["totals"]["eligible_files"], 4);
    assert!(old_step.exists() && old_task.exists() && old_media.exists());
    assert!(!log.exists());

    let clean_out = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert!(clean_out.status.success(), "{:?}", clean_out);
    let clean: Value = serde_json::from_slice(&clean_out.stdout).unwrap();
    assert!(held.exists() && transcript_chunk.exists());
    assert_eq!(preview["totals"]["artifact_eligible_files"], 3);
    assert_eq!(clean["totals"]["artifact_removed_files"], 3);
    assert_eq!(clean["artifact_min_days"], 7);
    assert!(fs::read_to_string(&log)
        .unwrap()
        .contains("artifacts=3 artifact_days=7"));
    assert_eq!(clean["totals"]["removed_files"], 3);
    for path in [&old_step, &old_task, &old_media] {
        assert!(!path.exists(), "expected {} to be removed", path.display());
    }
    assert!(
        old_transcript.exists(),
        "ordinary transcript needs private recovery"
    );
    for path in [&fresh_step, &unrelated_step, &scratch_image, &other_store] {
        assert!(path.exists(), "expected {} to remain", path.display());
    }

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn keeps_open_and_linked_gemini_artifacts_and_unrelated_paths() {
    let home = make_temp_home("gemini-open");
    let log = home.join("deletions.log");
    let brain = home.join(".gemini/antigravity-cli/brain/123e4567-e89b-12d3-a456-426614174000");
    let media = brain.join(".system_generated/logs/media");
    let open = media.join("step_1_media_0.png");
    let linked = media.join("step_2_media_0.jpg");
    let sibling = media.join("step_3_media_0.png");
    let arbitrary = media.join("step_4_media_0_user.png");
    let external = home.join("external.png");
    let non_uuid = brain
        .parent()
        .unwrap()
        .join("personal/.system_generated/tasks/task-7.log");
    for p in [&open, &linked, &sibling, &arbitrary, &external, &non_uuid] {
        write_aged(p, b"sample", 10);
    }
    let _reader = File::open(&open).unwrap();
    fs::hard_link(&linked, home.join("linked.jpg")).unwrap();
    symlink(&external, media.join("step_5_media_0.png")).unwrap();
    let result = diskm(&home, &log, &["session-prune", "--clean"]);
    assert!(result.status.success(), "{result:?}");
    assert!(!sibling.exists());
    for p in [&open, &linked, &arbitrary, &external, &non_uuid] {
        assert!(p.exists(), "unexpected removal {}", p.display());
    }
    assert!(media.join("step_5_media_0.png").is_symlink());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn restores_gemini_output_when_hold_arrives_after_discovery() {
    late_hold(10, &[]);
    late_hold(100, &["--min-days", "90"]);
}

fn late_hold(days: u64, args: &[&str]) {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    let home = make_temp_home("late-hold");
    let state = home.join("state");
    fs::create_dir_all(&state).unwrap();
    let output = home.join(".gemini/antigravity-cli/brain/123e4567-e89b-12d3-a456-426614174000/.system_generated/steps/1/output.txt");
    write_aged(&output, b"evidence", days);
    let lock = File::create(state.join("evidence-holds.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let mut child = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(["session-prune", "--clean", "--state-dir"])
        .arg(&state)
        .args(args)
        .env("HOME", &home)
        .env("DISK_MAGICIAN_DELETION_LOG", home.join("deletions.log"))
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while output.exists() && child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let staged = !output.exists();
    fs::write(
        state.join("evidence-holds.json"),
        serde_json::to_vec(&json!({
            (output.to_str().unwrap()): "manual:late"
        }))
        .unwrap(),
    )
    .unwrap();
    drop(lock);
    let result = child.wait_with_output().unwrap();
    assert!(staged && result.status.success(), "{result:?}");
    assert_eq!(fs::read(&output).unwrap(), b"evidence");
    let d: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(d["totals"]["artifact_removed_files"], 0);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn contention_restores_output_before_deadline_exit() {
    use std::os::fd::AsRawFd;
    use std::time::Duration;
    let home = make_temp_home("hold-timeout");
    let state = home.join(".disk_magician_state");
    fs::create_dir_all(&state).unwrap();
    let path = home.join(".gemini/antigravity-cli/brain/123e4567-e89b-12d3-a456-426614174000/.system_generated/tasks/task-7.log");
    write_aged(&path, b"safe", 10);
    let lock = File::create(state.join("evidence-holds.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        drop(lock);
    });
    let started = std::time::Instant::now();
    let result = diskm(
        &home,
        &home.join("log"),
        &["session-prune", "--clean", "--deadline-ms", "1500"],
    );
    assert_eq!(result.status.code(), Some(75));
    assert!(started.elapsed() < Duration::from_secs(5));
    let data: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(data["timed_out"], true);
    assert_eq!(fs::read(&path).unwrap(), b"safe");
    worker.join().unwrap();
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn explicit_ninety_day_floor_keeps_seven_to_ninety_day_gemini_artifacts() {
    let home = make_temp_home("gemini-artifacts-90d");
    let log = home.join("deletions.log");
    let state = home.join("state");
    let old = home.join(
        ".gemini/antigravity-cli/brain/123e4567-e89b-12d3-a456-426614174000/.system_generated/steps/27/output.txt",
    );
    write_aged(&old, b"keep at explicit 90d floor", 10);

    let out = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--min-days",
            "90",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{:?}", out);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["min_days"], 90);
    assert!(report["artifact_min_days"].is_null());
    assert_eq!(report["totals"]["removed_files"], 0);
    assert!(old.exists());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn allows_stricter_min_days_and_skips_symlinked_store_root() {
    let home = make_temp_home("stricter");
    let log = home.join("deletions.log");
    let d100 = home.join(".pi/agent/sessions/d100.jsonl");
    let d130 = home.join(".pi/agent/sessions/d130.jsonl");
    write_aged(&d100, b"100d", 100);
    write_aged(&d130, b"130d", 130);

    let outside = home.join("outside_codex_sessions");
    let outside_old = outside.join("old.jsonl");
    write_aged(&outside_old, b"outside", 150);
    fs::create_dir_all(home.join(".codex")).unwrap();
    symlink(&outside, home.join(".codex/sessions")).unwrap();

    // Symlinked ancestor (.hermes -> outside) must also never be traversed
    let outside_anc = home.join("outside_hermes");
    let outside_anc_old = outside_anc.join("sessions/old.jsonl");
    write_aged(&outside_anc_old, b"outside-anc", 150);
    symlink(&outside_anc, home.join(".hermes")).unwrap();

    // Aged empty child dir inside a store with no eligible files is pruned,
    // while a fresh <30d empty dir and a live process cwd are preserved.
    let empty_only = home.join(".claude/projects/empty-proj/sub");
    let fresh_empty = home.join(".claude/projects/fresh-empty");
    let live_cwd_dir = home.join(".claude/projects/live-cwd-dir");
    fs::create_dir_all(&empty_only).unwrap();
    fs::create_dir_all(&fresh_empty).unwrap();
    fs::create_dir_all(&live_cwd_dir).unwrap();
    set_mtime_days_ago(&empty_only, 130);
    set_mtime_days_ago(empty_only.parent().unwrap(), 130);
    set_mtime_days_ago(&live_cwd_dir, 130);
    let mut sleeper = Command::new("sleep")
        .arg("30")
        .current_dir(&live_cwd_dir)
        .spawn()
        .expect("spawn cwd holder");

    let out = diskm(
        &home,
        &log,
        &["session-prune", "--clean", "--min-days", "120"],
    );
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert!(out.status.success(), "{:?}", out);
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["min_days"], 120);
    assert_eq!(rep["totals"]["removed_files"], 0);
    assert!(d100.exists(), "100d file must stay under --min-days 120");
    assert!(
        d130.exists(),
        "130d conversation remains without private recovery"
    );
    assert!(outside_old.exists(), "symlinked store root must be skipped");
    assert!(
        outside_anc_old.exists(),
        "symlinked store ancestor must be skipped"
    );
    assert!(!empty_only.exists(), "aged empty child dir must be pruned");
    assert!(
        fresh_empty.exists(),
        "fresh <min-days empty dir must be preserved"
    );
    assert!(
        live_cwd_dir.exists(),
        "live working directory must be preserved"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn holds_open_file_and_fails_on_unwritable_audit_or_state_and_marks_unreadable_partial() {
    let home = make_temp_home("safety");
    let log = home.join("deletions.log");
    let state = home.join("state");

    // Exercise open-file and permission checks on disposable outputs.
    // Unarchived conversations are held before staging.
    let generated = home.join(
        ".gemini/antigravity-cli/brain/123e4567-e89b-12d3-a456-426614174000/.system_generated",
    );
    let open_old = generated.join("tasks/task-1.log");
    let closed_old = generated.join("tasks/task-2.log");
    write_aged(&open_old, &[b'a'; 4096], 100);
    write_aged(&closed_old, &[b'b'; 4096], 100);
    let _held = File::open(&open_old).unwrap();

    let out = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{:?}", out);
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["totals"]["removed_files"], 1);
    assert!(
        open_old.exists(),
        "open >30d file must be held and restored"
    );
    assert!(!closed_old.exists(), "closed >30d sibling must be removed");
    let leftovers: Vec<_> = fs::read_dir(generated.join("tasks"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".diskm-prune."))
        .collect();
    assert!(leftovers.is_empty(), "no staged leftovers after restore");
    drop(_held);

    // 2. Unwritable deletion log (directory path) fails before deleting anything
    let bad_log = home.join("log-is-a-dir");
    fs::create_dir_all(&bad_log).unwrap();
    let victim = generated.join("tasks/task-3.log");
    write_aged(&victim, b"old", 100);
    let log_fail = diskm(
        &home,
        &bad_log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(log_fail.status.code(), Some(1));
    assert!(
        victim.exists(),
        "must not delete when audit log is unwritable"
    );

    // 3. Regular file as --state-dir fails cleanly before deleting anything
    let bad_state = home.join("state-file");
    fs::write(&bad_state, b"not-a-dir").unwrap();
    let state_fail = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            bad_state.to_str().unwrap(),
        ],
    );
    assert_eq!(state_fail.status.code(), Some(1));
    assert!(victim.exists(), "must not delete when state-dir is invalid");

    // 4. Unwritable existing --state-dir fails before deleting anything
    let ro_state = home.join("ro-state");
    fs::create_dir_all(&ro_state).unwrap();
    fs::set_permissions(&ro_state, fs::Permissions::from_mode(0o500)).unwrap();
    let ro_fail = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            ro_state.to_str().unwrap(),
        ],
    );
    fs::set_permissions(&ro_state, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(ro_fail.status.code(), Some(1));
    assert!(
        victim.exists(),
        "must not delete when state-dir is read-only"
    );

    // 5. Readable-only (0555) directory causes unlinkat EACCES -> exit 75 + unreadable >= 1
    let ro_dir = generated.join("steps/4");
    let ro_file = ro_dir.join("output.txt");
    write_aged(&ro_file, b"stuck", 100);
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let unlink_fail = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(unlink_fail.status.code(), Some(75), "{:?}", unlink_fail);
    let unlink_rep: Value = serde_json::from_slice(&unlink_fail.stdout).unwrap();
    assert!(unlink_rep["totals"]["unreadable"].as_u64().unwrap() >= 1);
    assert!(ro_file.exists());

    // 6. Unreadable subdirectory marks run partial with exit 75
    let blocked = home.join(".pi/agent/sessions/blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let partial = diskm(
        &home,
        &log,
        &["session-prune", "--state-dir", state.to_str().unwrap()],
    );
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(partial.status.code(), Some(75), "{:?}", partial);
    let partial_rep: Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert!(partial_rep["totals"]["unreadable"].as_u64().unwrap() >= 1);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn recovers_interrupted_stage_logs_empty_dirs_and_skips_hardlinks_in_preview() {
    let home = make_temp_home("recovery");
    let log = home.join("deletions.log");
    let state = home.join("state");

    // Obtain a guaranteed-dead PID by spawning and reaping a trivial process.
    let mut exited = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
    let dead_pid = exited.id();
    let _ = exited.wait();

    // 1. Plant an interrupted stage + StageIntent JSON for a fresh file -> must restore to orig_rel.
    let staged_fresh = home.join(".codex/sessions/sub/.diskm-prune.999.1");
    write_aged(&staged_fresh, b"keep-restored", 5);
    let fresh_ino = fs::symlink_metadata(&staged_fresh).unwrap().ino();

    // 2. Plant an interrupted stage + StageIntent JSON for an >30d file -> restores then prunes.
    let staged_old = home.join(".codex/sessions/sub/.diskm-prune.999.2");
    write_aged(&staged_old, &[b'o'; 4096], 120);
    let old_ino = fs::symlink_metadata(&staged_old).unwrap().ino();

    // 3. Plant an interrupted post-unlink intent (stage & orig both absent) -> must emit recovered audit row.
    // 4. Plant an interrupted pre-rename intent (stage absent, orig intact with same ino) -> no false audit row.
    let intact_orig = home.join(".codex/sessions/sub/pre-rename-intact.jsonl");
    write_aged(&intact_orig, b"still-here", 5);
    let intact_ino = fs::symlink_metadata(&intact_orig).unwrap().ino();

    let intent_dir = state.join("session-prune-intent");
    fs::create_dir_all(&intent_dir).unwrap();
    let intent_fresh = intent_dir.join(format!("{dead_pid}-1.json"));
    let intent_old = intent_dir.join(format!("{dead_pid}-2.json"));
    let intent_unlinked = intent_dir.join(format!("{dead_pid}-3.json"));
    let intent_prerename = intent_dir.join(format!("{dead_pid}-4.json"));
    fs::write(
        &intent_fresh,
        serde_json::to_vec(&json!({
            "pid": dead_pid,
            "store_rel": ".codex/sessions",
            "orig_rel": "sub/restored-fresh.jsonl",
            "stage_rel": "sub/.diskm-prune.999.1",
            "ino": fresh_ino,
            "bytes": 4096,
            "min_days": 90,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &intent_old,
        serde_json::to_vec(&json!({
            "pid": dead_pid,
            "store_rel": ".codex/sessions",
            "orig_rel": "sub/restored-old.jsonl",
            "stage_rel": "sub/.diskm-prune.999.2",
            "ino": old_ino,
            "bytes": 4096,
            "min_days": 90,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &intent_unlinked,
        serde_json::to_vec(&json!({
            "pid": dead_pid,
            "store_rel": ".codex/sessions",
            "orig_rel": "sub/unlinked-before-crash.jsonl",
            "stage_rel": "sub/.diskm-prune.999.3",
            "ino": 123456,
            "bytes": 4096,
            "min_days": 90,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &intent_prerename,
        serde_json::to_vec(&json!({
            "pid": dead_pid,
            "store_rel": ".codex/sessions",
            "orig_rel": "sub/pre-rename-intact.jsonl",
            "stage_rel": "sub/.diskm-prune.999.4",
            "ino": intact_ino,
            "bytes": 4096,
            "min_days": 90,
        }))
        .unwrap(),
    )
    .unwrap();

    // 5. Hardlinked >30d file must NOT appear eligible in preview and must be preserved on --clean.
    let hl_a = home.join(".hermes/sessions/hardlinked-a.jsonl");
    let hl_b = home.join(".hermes/sessions/hardlinked-b.jsonl");
    write_aged(&hl_a, &[b'h'; 4096], 120);
    fs::hard_link(&hl_a, &hl_b).unwrap();

    // 6. Store with ONLY aged empty directories (removed_files == 0) must still log a canonical deletion row.
    let empty_dir = home.join(".claude/projects/empty-audit-only/nested");
    fs::create_dir_all(&empty_dir).unwrap();
    set_mtime_days_ago(&empty_dir, 120);
    set_mtime_days_ago(empty_dir.parent().unwrap(), 120);

    // Preview first: hardlinks must be excluded from eligible_files and counted as protected_skipped.
    let prev = diskm(
        &home,
        &log,
        &["session-prune", "--state-dir", state.to_str().unwrap()],
    );
    assert!(prev.status.success(), "{:?}", prev);
    let prev_rep: Value = serde_json::from_slice(&prev.stdout).unwrap();
    assert_eq!(prev_rep["totals"]["eligible_files"], 0);
    assert!(prev_rep["totals"]["protected_skipped"].as_u64().unwrap() >= 2);

    // Clean pass: recovers interrupted stages + post-unlink audit, keeps fresh/intact, prunes old & aged empty dirs.
    let out = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{:?}", out);
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["totals"]["removed_files"], 0);
    assert_eq!(rep["totals"]["removed_dirs"], 2);
    assert_eq!(
        fs::read(home.join(".codex/sessions/sub/restored-fresh.jsonl")).unwrap(),
        b"keep-restored"
    );
    assert!(intact_orig.exists(), "pre-rename intact file must remain");
    assert!(!staged_fresh.exists());
    assert!(!staged_old.exists());
    assert_eq!(
        fs::read(home.join(".codex/sessions/sub/restored-old.jsonl")).unwrap(),
        vec![b'o'; 4096]
    );
    assert!(!intent_fresh.exists());
    assert!(!intent_old.exists());
    assert!(!intent_unlinked.exists());
    assert!(!intent_prerename.exists());
    assert!(hl_a.exists() && hl_b.exists(), "hardlinks must remain");
    assert!(!empty_dir.exists(), "aged empty nested dir must be removed");

    let log_text = fs::read_to_string(&log).unwrap();
    assert!(
        log_text.contains("\t0\t")
            && log_text.contains(".claude/projects\tmin_days=30 files=0 dirs=2 bytes=0"),
        "empty-dir-only prune must emit canonical audit row: {log_text}"
    );
    assert!(
        !log_text.contains("restored-old.jsonl"),
        "restored session without a backup receipt must not be logged as deleted: {log_text}"
    );
    assert!(
        log_text.contains("\t4\t")
            && log_text.contains("unlinked-before-crash.jsonl\tmin_days=90 files=1 dirs=0 bytes=4096 recovered_audit=1"),
        "interrupted post-unlink intent must emit recovered audit row: {log_text}"
    );
    assert!(
        !log_text.contains("pre-rename-intact.jsonl"),
        "pre-rename intent with intact orig must not emit false audit row: {log_text}"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn holds_keep_claude_and_codex_sessions() {
    let home = make_temp_home("held");
    let log = home.join("deletions.log");
    let state = home.join("state");
    fs::create_dir_all(&state).unwrap();
    let claude = home.join(".claude/projects/p/old.jsonl");
    let codex = home.join(".codex/sessions/old.jsonl");
    write_aged(&claude, b"x", 31);
    write_aged(&codex, b"x", 31);
    let holds = serde_json::json!({
        (home.join(".claude/projects/p").to_str().unwrap()): "manual:dir",
        (codex.to_str().unwrap()): "manual:file",
    });
    fs::write(state.join("evidence-holds.json"), holds.to_string()).unwrap();
    let out = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(claude.exists() && codex.exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn db_hash_artifacts_are_eligible_for_archive_while_real_db_extensions_stay_protected() {
    let home = make_temp_home("db-hash");
    let log = home.join("deletions.log");
    let state = home.join("state");
    fs::create_dir_all(&state).unwrap();
    let dir = home.join(".claude/projects/p");

    let disposable = [
        "rules_movement-5afee9c3db039173.dbcfe30a3q98woolk8pez98z4.1wcvwnu.rcgu.o",
        "foo.dbm0e5j5.rcgu.o",
        "foo.db123.o",
        "foo.dbcfe.d",
        "foo.dbcfe.rmeta",
        "foo.db3abc.rcgu.o",
    ];
    let protected = [
        "app.db",
        "app.db-wal",
        "app.db-shm",
        "app.db-journal",
        "app.db.bak",
        "app.db3",
        "app.db3-wal",
        "app.db3.bak",
        "state.sqlite",
        "state.sqlite3",
        "state.sqlite-wal",
        "state.sqlite-shm",
        "state.sqlite-journal",
        "state.sqlite.bak",
        "MEMORY.md",
        "foo.dbx.db-wal",
    ];
    for name in disposable {
        write_aged(&dir.join(name), b"cargo-artifact", 31);
    }
    for name in protected {
        write_aged(&dir.join(name), b"protected-db", 31);
    }

    let out = diskm(
        &home,
        &log,
        &[
            "session-prune",
            "--clean",
            "--state-dir",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["totals"]["eligible_files"], disposable.len() as u64);
    assert_eq!(rep["totals"]["recovery_required"], disposable.len() as u64);
    assert_eq!(rep["totals"]["removed_files"], 0);
    for name in disposable {
        assert!(
            dir.join(name).exists(),
            "must preserve {name} until archived"
        );
    }
    for name in protected {
        assert!(dir.join(name).exists(), "expected {name} to stay protected");
    }
    let _ = fs::remove_dir_all(&home);
}
