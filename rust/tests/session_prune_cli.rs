use serde_json::Value;
use std::fs;
use std::os::unix::fs::symlink;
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
fn rejects_min_days_below_90d_floor() {
    let home = make_temp_home("reject");
    let log = home.join("deletions.log");
    let old = home.join(".codex/sessions/2026/01/old.jsonl");
    write_aged(&old, b"old-session-data\n", 100);

    for bad in ["0", "30", "89"] {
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
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn preview_and_clean_only_remove_unprotected_files_older_than_90d() {
    let home = make_temp_home("clean");
    let log = home.join("deletions.log");
    let state = home.join("state");

    // Eligible (>90d regular files)
    let codex_old = home.join(".codex/sessions/2026/01/rollout-old.jsonl");
    let claude_old = home.join(".claude/projects/proj-a/subagents/old.jsonl");
    let brain_old = home.join(".gemini/antigravity-cli/brain/conv-1/steps/old.txt");
    let hermes_old = home.join(".hermes/sessions/old.jsonl");
    let pi_old = home.join(".pi/agent/sessions/old.jsonl");
    for p in [&codex_old, &claude_old, &brain_old, &hermes_old, &pi_old] {
        write_aged(p, &[b'x'; 8192], 95);
    }

    // Must be preserved (<90d)
    let codex_89d = home.join(".codex/sessions/2026/09/rollout-89d.jsonl");
    let claude_30d = home.join(".claude/projects/proj-a/recent.jsonl");
    write_aged(&codex_89d, b"keep-89d", 89);
    write_aged(&claude_30d, b"keep-30d", 30);

    // Must be preserved even when >90d (memory, sqlite/db, settings, out-of-scope roots, symlinks)
    let memory_file = home.join(".claude/projects/proj-a/memory/feedback.md");
    let memory_md = home.join(".claude/projects/proj-a/MEMORY.md");
    let sqlite_file = home.join(".claude/projects/proj-a/cache.sqlite");
    let sqlite3_file = home.join(".claude/projects/proj-a/index.sqlite3");
    let db_file = home.join(".hermes/sessions/index.db-wal");
    let db_journal = home.join(".hermes/sessions/index.db-journal");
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
        &db_file,
        &db_journal,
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
    assert_eq!(prev["min_days"], 90);
    assert_eq!(prev["totals"]["eligible_files"], 5);
    assert_eq!(prev["totals"]["removed_files"], 0);
    assert!(codex_old.exists());
    assert!(!log.exists());

    // Clean removes only the 5 eligible >90d files and prunes now-empty child dirs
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
    assert_eq!(clean["totals"]["removed_files"], 5);
    assert!(clean["totals"]["freed_bytes"].as_u64().unwrap() > 0);
    assert!(clean["totals"]["protected_skipped"].as_u64().unwrap() >= 6);

    for p in [&codex_old, &claude_old, &brain_old, &hermes_old, &pi_old] {
        assert!(!p.exists(), "expected {} to be deleted", p.display());
    }
    // Empty child dir pruned, store root preserved
    assert!(!home.join(".claude/projects/proj-a/subagents").exists());
    assert!(home.join(".hermes/sessions").is_dir());

    // Everything protected or <90d remains intact
    for p in [
        &codex_89d,
        &claude_30d,
        &memory_file,
        &memory_md,
        &sqlite_file,
        &sqlite3_file,
        &db_file,
        &db_journal,
        &settings_file,
        &codex_state_db,
        &codex_log,
        &conv_pb,
        &external_target,
    ] {
        assert!(p.exists(), "protected path {} must survive", p.display());
    }
    assert!(fs::symlink_metadata(&symlink_inside).is_ok());

    // Deletion log and native receipt recorded
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("diskm-session-prune\tsession_prune\t"));
    let receipts = fs::read_dir(state.join("receipts/session-prune"))
        .unwrap()
        .count();
    assert!(receipts >= 2);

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

    // Symlinked store root must never be traversed
    let outside = home.join("outside_codex_sessions");
    let outside_old = outside.join("old.jsonl");
    write_aged(&outside_old, b"outside", 150);
    fs::create_dir_all(home.join(".codex")).unwrap();
    symlink(&outside, home.join(".codex/sessions")).unwrap();

    let out = diskm(
        &home,
        &log,
        &["session-prune", "--clean", "--min-days", "120"],
    );
    assert!(out.status.success(), "{:?}", out);
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["min_days"], 120);
    assert_eq!(rep["totals"]["removed_files"], 1);
    assert!(d100.exists(), "100d file must stay under --min-days 120");
    assert!(!d130.exists(), "130d file must be removed");
    assert!(outside_old.exists(), "symlinked store root must be skipped");

    let _ = fs::remove_dir_all(&home);
}
