use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn git(root: &Path, args: &[&str]) {
    assert!(Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
        .status
        .success());
}

fn history(root: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .arg("history")
        .arg("--state-dir")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn mac_timer_targets_data() {
    let template =
        include_str!("../../launchd/com.jleechanorg.disk-magician-snapshot.plist.template");
    assert!(template.contains("<string>/System/Volumes/Data</string>"));
}

#[test]
fn reclaim_ledger_resolves_configured_state_paths() {
    let root = std::env::temp_dir().join(format!("diskm-state-paths-{}", std::process::id()));
    let home = root.join("home");
    let config = root.join("xdg/disk-magician/config.json");
    let absolute = root.join("absolute-state");
    let cases = [
        ("~".to_owned(), home.clone()),
        (
            "~/state/disk-magician".to_owned(),
            home.join("state/disk-magician"),
        ),
        (
            "state/disk-magician".to_owned(),
            home.join("state/disk-magician"),
        ),
        (absolute.to_string_lossy().into_owned(), absolute),
    ];

    for (index, (configured, state)) in cases.iter().enumerate() {
        let ledger = state.join("reclaim/known-reclaim-dirs.md");
        fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        let marker = format!("resolved-state-case-{index}");
        fs::write(&ledger, &marker).unwrap();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            serde_json::json!({"state_repo_path": configured}).to_string(),
        )
        .unwrap();

        let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args(["reclaim-ledger", "--read-existing"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .env_remove("DISK_MAGICIAN_CONFIG")
            .env_remove("DISK_MAGICIAN_STATE_REPO")
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&ledger.display().to_string()), "{stdout}");
        assert!(stdout.contains(&marker), "{stdout}");
    }
}

#[test]
fn capacity_history_compares_a_month_and_reports_its_scope() {
    let root = std::env::temp_dir().join(format!("diskm-capacity-history-{}", std::process::id()));
    fs::create_dir_all(root.join("snapshots")).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "fixture"]);
    git(&root, &["config", "user.email", "fixture@example.test"]);
    let now = std::time::SystemTime::now();
    let capture = |ago, used, host, source, mounted_at| {
        let timestamp =
            diskm_shadow::job_receipt::timestamp(now - std::time::Duration::from_secs(ago))
                .unwrap();
        let sample = json!({"timestamp": timestamp, "disk_used_gb":0.0,
            "snapshot_metadata":{"scope":"capacity_only","hostname":host,"filesystem":source,"mounted_at":mounted_at,"used_kib":used}});
        fs::write(
            root.join("snapshots/disk_snapshot.json"),
            sample.to_string(),
        )
        .unwrap();
        git(&root, &["add", "snapshots"]);
        git(&root, &["commit", "-qm", "capture"]);
    };
    for idx in (0..180).rev() {
        capture(
            5 + idx * 14_400,
            700_000_000 + idx,
            "mac",
            "/dev/disk3s5",
            "/System/Volumes/Data",
        );
    }
    capture(4, 2, "other", "/dev/test", "/");
    capture(3, 12_000_000, "mac", "/dev/disk3s1", "/");
    let newer = history(&root, &["--capacity", "--days", "30"]);
    assert_eq!(newer["floor"]["disk_used_kb"], 12_000_000);
    assert_eq!(newer["scope"]["mounted_at"], "/");
    capture(
        2,
        710_000_000,
        "mac",
        "/dev/disk3s5",
        "/System/Volumes/Data",
    );
    capture(
        1,
        710_000_001,
        "mac",
        "/dev/disk3s5",
        "/System/Volumes/Data",
    );
    let report = history(&root, &["--capacity", "--days", "30"]);
    assert_eq!(report["availability"], "available");
    assert_eq!(report["coverage_status"], "observed_samples_only");
    assert_eq!(report["valid_samples"], 182);
    assert_eq!(report["incompatible_samples"], 2);
    assert_eq!(report["scope"]["mounted_at"], "/System/Volumes/Data");
    assert_eq!(report["floor"]["disk_used_kb"], 700_000_000);
    assert_eq!(history(&root, &[])["availability"], "no_valid_floor");
    for idx in 0..75 {
        capture(0, idx, "mac", "/dev/disk3s5", "/System/Volumes/Data");
    }
    let over = history(&root, &["--capacity", "--days", "30"]);
    assert_eq!(over["availability"], "incomplete_history");
    assert!(over["floor"].is_null());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn actual_snapshot_reaches_git_capacity_history() {
    let parent = std::env::temp_dir().join(format!("diskm-native-snapshot-{}", std::process::id()));
    let state = parent.join("state");
    let repo = parent.join("backup");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-qb", "main"]);
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args(args)
            .env_remove("DISK_MAGICIAN_TRIGGER")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let state_str = state.to_str().unwrap();
    let sample = run(&["snapshot", "--path", "/", "--state-dir", state_str]);
    assert_eq!(sample["snapshot"]["measurement_status"], "partial");
    assert_eq!(sample["frontier"]["status"], "not_requested");
    let metadata = &sample["snapshot"]["snapshot_metadata"];
    assert!(metadata["used_kib"].is_u64());
    assert!(metadata["hostname"].as_str().is_some_and(|s| !s.is_empty()));
    run(&[
        "state-commit",
        "--repo",
        repo.to_str().unwrap(),
        "--state-dir",
        state_str,
    ]);
    let report = history(&repo, &["--capacity"]);
    assert_eq!(report["floor"]["disk_used_kb"], metadata["used_kib"]);
    for k in ["hostname", "filesystem", "mounted_at"] {
        assert_eq!(metadata[k], report["scope"][k]);
    }
    assert_eq!(history(&repo, &[])["availability"], "no_valid_floor");
    fs::remove_dir_all(parent).unwrap();
}

#[test]
fn timer_snapshot_pairs_capacity_and_frontier_on_the_requested_fixture() {
    let parent = std::env::temp_dir().join(format!(
        "diskm-native-timer-snapshot-{}",
        std::process::id()
    ));
    let state = parent.join("state");
    let fixture = parent.join("fixture");
    fs::create_dir_all(&fixture).unwrap();
    fs::write(fixture.join("sample.txt"), "fixture data\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "snapshot",
            "--path",
            fixture.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ])
        .env("DISK_MAGICIAN_TRIGGER", "timer")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["frontier"]["trigger"], "timer");
    assert_eq!(result["frontier"]["status"], "complete");
    assert_eq!(result["frontier"]["report"]["min_mb"], 5120);
    assert_eq!(
        result["frontier"]["report"]["root"],
        fixture.to_str().unwrap()
    );
    assert!(state.join("snapshots/disk_snapshot.json").is_file());
    let ledger: Value =
        serde_json::from_slice(&fs::read(state.join("ledger/topdown-5g.json")).unwrap()).unwrap();
    assert_eq!(ledger["root"], fixture.to_str().unwrap());
    assert_eq!(
        ledger["disk_used_kb"],
        result["snapshot"]["snapshot_metadata"]["used_kib"]
    );
    fs::remove_dir_all(parent).unwrap();
}
