//! Native Scratch pressure pass: one run qualifies every batch it can check
//! before its deadline, and the persisted discovery queue fits its checkpoint.
use diskm_shadow::{preview, scan, scratch_sweep};
use serde_json::json;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Qualification reads the process-wide state-dir variable.
static STATE_ENV: Mutex<()> = Mutex::new(());

/// Five stale files in a completed legacy build run, qualified in batches of two.
fn qualify(name: &str, single_batch: bool) -> Vec<String> {
    let _guard = STATE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let base = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("diskm-sweep-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (root, state) = (base.join("scratch"), base.join("state"));
    let run = root.join("runs/20261101/repo/build-done");
    fs::create_dir_all(&run).unwrap();
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let paths: Vec<PathBuf> = (0..5)
        .map(|index| {
            let path = run.join(format!("file-{index}"));
            fs::write(&path, b"x").unwrap();
            path
        })
        .collect();
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let metadata = fs::metadata(&run).unwrap();
    let owner = json!({"pid": pid, "start_epoch": 1, "comm": "codex"});
    let record = json!({"schema_version": 1, "path": run, "creator": "scratch-new",
        "kind": "build", "owner": owner, "owners": [owner], "checkout_dev": metadata.dev(),
        "checkout_ino": metadata.ino(), "released_at": null});
    let lease = state.join("worktree_leases/build-done.json");
    fs::write(lease, serde_json::to_vec(&record).unwrap()).unwrap();
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &state);
    std::thread::sleep(Duration::from_secs(2));
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 1;
    let options = scan::ScanOptions {
        deadline: Duration::from_secs(60),
        max_entries: usize::MAX,
    };
    let report = scratch_sweep::qualify_queue(&paths, &root, cutoff, options, 2, single_batch);
    fs::remove_dir_all(&base).unwrap();
    let report = report.unwrap().unwrap();
    report.entries.into_iter().map(|row| row.verdict).collect()
}

#[test]
fn one_run_qualifies_every_batch_within_its_deadline() {
    assert_eq!(qualify("batches", false), ["remove"; 5]);
}

#[test]
fn explicit_paths_stay_one_batch() {
    assert_eq!(qualify("explicit", true), ["remove"; 2]);
}

#[test]
fn discovery_queue_fits_the_resume_checkpoint() {
    let runs = PathBuf::from("/scratch/runs");
    let name = "x".repeat(240);
    let all: Vec<PathBuf> = (0..300_000)
        .map(|index| runs.join(format!("{index:06}-{name}")))
        .collect();
    let (mut paths, mut gaps) = (all.clone(), Vec::new());
    assert!(scratch_sweep::bound_queue(&runs, &mut paths, &mut gaps));
    let bytes = serde_json::to_vec(&((0u64, 0u64), &gaps, &paths)).unwrap();
    assert!(bytes.len() as u64 <= preview::CHECKPOINT_MAX_BYTES);
    assert!(!paths.is_empty() && all.starts_with(&paths));
    assert!(gaps
        .iter()
        .any(|gap| gap.kind == scan::ScanGapKind::EntryLimit && gap.path == "/scratch/runs"));
}

#[test]
fn small_discovery_queue_is_kept_whole() {
    let runs = PathBuf::from("/scratch/runs");
    let all: Vec<_> = (0..3).map(|index| runs.join(format!("f{index}"))).collect();
    let (mut paths, mut gaps) = (all.clone(), Vec::new());
    assert!(!scratch_sweep::bound_queue(&runs, &mut paths, &mut gaps));
    assert_eq!(paths, all);
    assert!(gaps.is_empty());
}
