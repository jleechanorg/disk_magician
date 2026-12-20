use diskm_shadow::{frontier, history};
use serde_json::Value;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "diskm-frontier-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        fn restore_perms(dir: &Path) {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if let Ok(meta) = fs::symlink_metadata(&p) {
                        if meta.is_dir() {
                            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
                            restore_perms(&p);
                        }
                    }
                }
            }
        }
        restore_perms(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_mb_file(path: &Path, mib: usize) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = File::create(path).unwrap();
    let chunk = vec![b'x'; 1024 * 1024];
    for _ in 0..mib {
        f.write_all(&chunk).unwrap();
    }
    f.sync_all().unwrap();
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=tester",
            "-c",
            "user.email=tester@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn complete_frontier_fixture_passes_history_qualifying_sample() {
    let tmp = TempDir::new("complete");
    let fixture = tmp.0.join("fixture");
    let out_file = tmp.0.join("out/ledger/topdown-5g.json");

    write_mb_file(&fixture.join("alpha/a.bin"), 2);
    write_mb_file(&fixture.join("beta/b.bin"), 3);
    write_mb_file(&fixture.join("gamma/g.bin"), 2);
    // Symlink must not be followed or double-counted.
    std::os::unix::fs::symlink(fixture.join("beta"), fixture.join("beta_link")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "frontier",
            "--root",
            fixture.to_str().unwrap(),
            "--min-mb",
            "1",
            "--output",
            out_file.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let written: Value = serde_json::from_slice(&fs::read(&out_file).unwrap()).unwrap();
    let stdout_val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(written, stdout_val);
    assert_eq!(written["mode"], "complete");
    assert!(written["gaps"].as_array().unwrap().is_empty());
    assert!(written["unfinished"].as_array().unwrap().is_empty());
    let paths: Vec<&str> = written["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        vec![
            fixture.to_str().unwrap(),
            fixture.join("beta").to_str().unwrap(),
            fixture.join("alpha").to_str().unwrap(),
            fixture.join("gamma").to_str().unwrap()
        ]
    );
    assert!(history::qualifying_sample(&written, "c1", 7).is_some());
}

#[test]
fn unreadable_macos_volume_metadata_sets_partial_and_is_rejected_by_history() {
    let tmp = TempDir::new("apfs-metadata");
    let fixture = tmp.0.join("fixture");
    let apfs_meta = fixture.join(".DocumentRevisions-V100");
    fs::create_dir_all(&apfs_meta).unwrap();
    fs::set_permissions(&apfs_meta, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&apfs_meta).is_ok() {
        return;
    }

    let (ledger, complete) = frontier::run(&frontier::Options {
        root: Some(fixture),
        min_mb: 1,
        deadline: Duration::from_secs(10),
        output: None,
        state_dir: None,
    })
    .unwrap();
    assert!(!complete);
    assert_eq!(ledger["mode"], "partial");
    assert!(ledger["gaps"].as_array().unwrap().iter().any(|gap| {
        gap["path"] == apfs_meta.to_str().unwrap() && gap["kind"] == "read_directory"
    }));
    assert!(history::qualifying_sample(&ledger, "c1", 7).is_none());
}

#[test]
fn two_committed_frontier_ledgers_produce_valid_history_floor() {
    let tmp = TempDir::new("git-history");
    let fixture = tmp.0.join("fixture");
    let state_repo = tmp.0.join("state_repo");
    fs::create_dir_all(&state_repo).unwrap();
    git(&state_repo, &["init", "-q", "-b", "main"]);

    write_mb_file(&fixture.join("first/f1.bin"), 2);

    let run1 = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "frontier",
            "--root",
            fixture.to_str().unwrap(),
            "--min-mb",
            "1",
            "--state-dir",
            state_repo.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        run1.status.success(),
        "{}",
        String::from_utf8_lossy(&run1.stderr)
    );
    git(&state_repo, &["add", "ledger/topdown-5g.json"]);
    git(&state_repo, &["commit", "-qm", "frontier 1"]);

    write_mb_file(&fixture.join("second/f2.bin"), 3);
    let run2 = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "frontier",
            "--root",
            fixture.to_str().unwrap(),
            "--min-mb",
            "1",
            "--state-dir",
            state_repo.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        run2.status.success(),
        "{}",
        String::from_utf8_lossy(&run2.stderr)
    );
    git(&state_repo, &["add", "ledger/topdown-5g.json"]);
    git(&state_repo, &["commit", "-qm", "frontier 2"]);

    let hist = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "history",
            "--state-dir",
            state_repo.to_str().unwrap(),
            "--days",
            "7",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        hist.status.success(),
        "{}",
        String::from_utf8_lossy(&hist.stderr)
    );
    let report: Value = serde_json::from_slice(&hist.stdout).unwrap();
    assert_eq!(report["availability"], "available", "report: {report}");
    assert_eq!(report["valid_samples"], 2);
    assert!(report["floor"]["disk_used_kb"].as_u64().is_some());
    assert_eq!(report["scope"]["mounted_at"], fixture.to_str().unwrap());
}

#[test]
fn unreadable_subdirectory_sets_partial_and_rejected_by_history() {
    let tmp = TempDir::new("unreadable");
    let fixture = tmp.0.join("fixture");
    let out_file = tmp.0.join("ledger.json");
    write_mb_file(&fixture.join("ok/file.bin"), 2);
    let restricted = fixture.join("restricted");
    fs::create_dir_all(&restricted).unwrap();
    fs::set_permissions(&restricted, fs::Permissions::from_mode(0o000)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "frontier",
            "--root",
            fixture.to_str().unwrap(),
            "--min-mb",
            "1",
            "--output",
            out_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(75));
    let ledger: Value = serde_json::from_slice(&fs::read(&out_file).unwrap()).unwrap();
    assert_eq!(ledger["mode"], "partial");
    assert!(ledger["unfinished"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p.as_str().unwrap().ends_with("restricted")));
    assert!(history::qualifying_sample(&ledger, "c1", 7).is_none());
}

#[test]
fn expired_deadline_sets_partial_and_rejected_by_history() {
    let tmp = TempDir::new("deadline");
    let fixture = tmp.0.join("fixture");
    let out_file = tmp.0.join("ledger.json");
    write_mb_file(&fixture.join("sub/file.bin"), 2);

    let (ledger, complete) = frontier::run(&frontier::Options {
        root: Some(fixture.clone()),
        min_mb: 1,
        deadline: Duration::ZERO,
        output: Some(out_file.clone()),
        state_dir: None,
    })
    .unwrap();

    assert!(!complete);
    assert_eq!(ledger["mode"], "partial");
    assert!(!ledger["gaps"].as_array().unwrap().is_empty());
    assert!(!ledger["unfinished"].as_array().unwrap().is_empty());
    assert!(out_file.exists());
    assert!(history::qualifying_sample(&ledger, "c1", 7).is_none());
}

#[test]
fn hardlinks_deduplicated_and_large_dir_itemized_for_history() {
    let tmp = TempDir::new("hardlinks");
    let fixture = tmp.0.join("fixture");
    let file_a = fixture.join("d1/shared.bin");
    write_mb_file(&file_a, 2);
    fs::create_dir_all(fixture.join("d2")).unwrap();
    fs::hard_link(&file_a, fixture.join("d2/shared.bin")).unwrap();

    let (ledger, complete) = frontier::run(&frontier::Options {
        root: Some(fixture.clone()),
        min_mb: 1,
        deadline: Duration::from_secs(10),
        output: None,
        state_dir: None,
    })
    .unwrap();

    assert!(complete);
    // Global deduplication counts the hardlinked file once, while directory inode
    // blocks are included from each directory's already-read metadata.
    let measured = ledger["measured_total_kb"].as_u64().unwrap();
    let expected: u64 = [fixture.clone(), fixture.join("d1"), fixture.join("d2")]
        .iter()
        .map(|path| fs::metadata(path).unwrap().blocks() * 512)
        .sum::<u64>()
        + fs::metadata(&file_a).unwrap().blocks() * 512;
    assert_eq!(measured, expected / 1024);
    assert!(history::qualifying_sample(&ledger, "c1", 7).is_some());
}

#[test]
fn oversize_sparse_file_subdivides_parent_dir_and_passes_history() {
    let tmp = TempDir::new("oversize");
    let fixture = tmp.0.join("fixture");
    let state_repo = tmp.0.join("state");
    fs::create_dir_all(fixture.join("bigdir")).unwrap();
    let sparse = File::create(fixture.join("bigdir/huge_sparse.bin")).unwrap();
    sparse.set_len(105 * 1024 * 1024).unwrap();
    write_mb_file(&fixture.join("bigdir/real.bin"), 2);

    let (ledger, complete) = frontier::run(&frontier::Options {
        root: Some(fixture),
        min_mb: 1,
        deadline: Duration::from_secs(10),
        output: None,
        state_dir: Some(state_repo.clone()),
    })
    .unwrap();

    assert!(complete);
    assert_eq!(
        ledger["oversize_indivisible_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(history::qualifying_sample(&ledger, "c1", 7).is_some());

    let status_out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "status",
            "--state-dir",
            state_repo.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["ledger"]["state"], "fresh");
    assert_eq!(status_json["ledger"]["authoritative"], true);
}

#[test]
fn frontier_rejects_multiple_roots_before_publishing_a_ledger() {
    let tmp = TempDir::new("multi-root");
    let out = tmp.0.join("ledger.json");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_diskm"))
        .arg("frontier")
        .arg("--root")
        .arg(&tmp.0)
        .arg("--root")
        .arg(&tmp.0)
        .arg("--output")
        .arg(&out)
        .output()
        .unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("one root per scan"));
    assert!(!out.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn frontier_reports_cross_device_mount_without_blocking_same_filesystem_sample() {
    use std::os::unix::fs::MetadataExt;
    let dev = PathBuf::from("/dev");
    let shm = dev.join("shm");
    let (Ok(root), Ok(child)) = (fs::metadata(&dev), fs::metadata(&shm)) else {
        return;
    };
    if root.dev() == child.dev() {
        return;
    }
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(["frontier", "--root", "/dev"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["mode"], "complete");
    assert!(report["excluded_mounts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|path| path == "/dev/shm"));
    assert!(!report["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|gap| { gap["kind"] == "cross_device" && gap["path"] == "/dev/shm" }));
    assert!(history::qualifying_sample(&report, "fixture", 7).is_some());
}

#[test]
fn multilevel_parallel_frontier_completes_nested_tree_accurately() {
    let tmp = TempDir::new("multilevel");
    let fixture = tmp.0.join("fixture");
    // Mimic /System/Volumes/Data/Users/<user>/{a,b,c} nesting (single top-level dir with multiple nested subdirs).
    write_mb_file(&fixture.join("users/alice/docs/f1.bin"), 2);
    write_mb_file(&fixture.join("users/alice/cache/f2.bin"), 3);
    write_mb_file(&fixture.join("users/bob/work/f3.bin"), 2);

    let (ledger, complete) = frontier::run(&frontier::Options {
        root: Some(fixture.clone()),
        min_mb: 1,
        deadline: Duration::from_secs(10),
        output: None,
        state_dir: None,
    })
    .unwrap();

    assert!(complete);
    assert_eq!(ledger["mode"], "complete");
    assert!(ledger["gaps"].as_array().unwrap().is_empty());
    let measured_kb = ledger["measured_total_kb"].as_u64().unwrap();
    assert!(measured_kb >= 7 * 1024, "measured_kb={measured_kb}");
    assert!(history::qualifying_sample(&ledger, "c1", 7).is_some());
}

#[test]
fn orphan_git_temp_packs_are_reported_as_read_only_allocated_bytes() {
    let tmp = TempDir::new("tmp-pack");
    let repo = tmp.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "init"]);

    let pack = repo.join(".git/objects/pack");
    fs::create_dir_all(&pack).unwrap();
    let temps = [
        ("tmp_pack_AbC123", 2),
        ("tmp_idx_DeF456", 2),
        ("tmp_rev_GhI789", 2),
    ];
    for (name, mib) in temps {
        write_mb_file(&pack.join(name), mib);
    }
    let regular = [
        ("pack-0123456789abcdef.pack", 2),
        ("pack-0123456789abcdef.idx", 2),
    ];
    for (name, mib) in regular {
        write_mb_file(&pack.join(name), mib);
    }

    let (ledger, complete) = frontier::run(&frontier::Options {
        root: Some(repo.clone()),
        min_mb: 1,
        deadline: Duration::from_secs(30),
        output: None,
        state_dir: None,
    })
    .unwrap();
    assert!(complete);
    assert_eq!(ledger["mode"], "complete");

    let reported = ledger["orphan_git_temp_packs"]
        .as_array()
        .expect("frontier ledger must report orphan_git_temp_packs");
    assert_eq!(reported.len(), temps.len(), "ledger={ledger}");
    let mut reported_paths = Vec::new();
    for entry in reported {
        let path = PathBuf::from(entry["path"].as_str().unwrap());
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            temps.iter().any(|(expected, _)| *expected == name),
            "unexpected orphan temp pack {name}"
        );
        assert_eq!(entry["read_only"], true, "entry={entry}");
        let allocated = fs::metadata(&path).unwrap().blocks() * 512;
        assert_eq!(entry["allocated_bytes"], allocated, "entry={entry}");
        assert_eq!(entry["apparent_bytes"], 2 * 1024 * 1024, "entry={entry}");
        reported_paths.push(name);
    }
    reported_paths.sort();
    let mut expected: Vec<String> = temps.iter().map(|(n, _)| (*n).to_owned()).collect();
    expected.sort();
    assert_eq!(reported_paths, expected);
    for (name, _) in regular {
        assert!(
            !reported_paths.iter().any(|p| p == name),
            "normal pack file {name} must not be classified as an orphan temp pack"
        );
    }

    let temp_bytes: u64 = reported
        .iter()
        .map(|e| e["allocated_bytes"].as_u64().unwrap())
        .sum();
    assert_eq!(
        ledger["orphan_git_temp_pack_bytes"], temp_bytes,
        "temp pack bytes must be summarized"
    );
    let measured_kb = ledger["measured_total_kb"].as_u64().unwrap();
    assert!(
        measured_kb >= 10 * 1024,
        "temp pack allocated bytes must stay in measured total: {measured_kb}"
    );
    assert!(history::qualifying_sample(&ledger, "c1", 7).is_some());
}
#[test]
fn stale_frontier_refuses_floor() {
    let tmp = TempDir::new("stale-floor");
    let root = tmp.0.join("root");
    let state = tmp.0.join("state");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&state).unwrap();
    git(&state, &["init", "-q", "-b", "main"]);
    let now = SystemTime::now();
    let capture =
        |ago: u64| diskm_shadow::job_receipt::timestamp(now - Duration::from_secs(ago)).unwrap();
    let commit = |path: &str, value: &Value| {
        let file = state.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, value.to_string()).unwrap();
        git(&state, &["add", path]);
        git(&state, &["commit", "-qm", "sample"]);
    };
    write_mb_file(&root.join("users/alice/docs/f1.bin"), 2);
    write_mb_file(&root.join("users/alice/cache/f2.bin"), 3);
    write_mb_file(&root.join("users/bob/work/f3.bin"), 2);
    let mut complete = frontier::run(&frontier::Options {
        root: Some(root.clone()),
        min_mb: 1,
        deadline: Duration::from_secs(20),
        output: None,
        state_dir: None,
    })
    .unwrap()
    .0;
    assert!(
        history::qualifying_sample(&complete, "fixture", 7).is_some(),
        "{complete}"
    );
    let used_kb = complete["disk_used_kb"].as_u64().unwrap();
    complete["captured_at"] = capture(72 * 3600).into();
    assert!(
        history::qualifying_sample(&complete, "fixture", 7).is_some(),
        "{complete}"
    );
    commit("ledger/topdown-5g.json", &complete);
    complete["captured_at"] = capture(49 * 3600).into();
    assert!(
        history::qualifying_sample(&complete, "fixture", 7).is_some(),
        "{complete}"
    );
    commit("ledger/topdown-5g.json", &complete);

    let report = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args(args)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    for days in ["7", "30"] {
        let got = report(&["history", "--days", days]);
        assert_eq!(got["floor"], Value::Null, "STALE_FLOOR");
        assert_eq!(got["reason"], "stale_ledger", "{got}");
    }

    let mut unrelated = complete.clone();
    unrelated["captured_at"] = capture(90 * 3600).into();
    unrelated["hostname"] = "other-host".into();
    unrelated["scope"]["hostname"] = "other-host".into();
    commit("ledger/topdown-5g.json", &unrelated);
    complete["captured_at"] = diskm_shadow::job_receipt::timestamp(now - Duration::from_secs(3600))
        .unwrap()
        .into();
    commit("ledger/topdown-5g.json", &complete);
    assert_eq!(
        report(&["history", "--days", "7"])["floor"]["disk_used_kb"],
        used_kb
    );

    let mut capacity = serde_json::json!({"timestamp":capture(72*3600),"disk_used_gb":1.0,
        "snapshot_metadata":{"scope":"capacity_only","hostname":"ubuntu","filesystem":"/dev/test",
        "mounted_at":"/","used_kib":1_000_000}});
    commit("snapshots/disk_snapshot.json", &capacity);
    capacity["timestamp"] = capture(49 * 3600).into();
    commit("snapshots/disk_snapshot.json", &capacity);
    let still_available = report(&["history", "--capacity", "--days", "7"]);
    assert_eq!(still_available["availability"], "available");
    assert_eq!(still_available["floor"]["disk_used_kb"], 1_000_000);
}
