use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp(name: &str) -> Dir {
    let path = std::env::temp_dir().join(format!(
        "diskm-frontier-state-commit-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    Dir(path)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout).unwrap()
}

fn run(args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "diskm {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn init_backup(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    fs::write(path.join("README"), "backup\n").unwrap();
    git(path, &["add", "README"]);
    git(path, &["commit", "-q", "-m", "base"]);
}

fn produce_frontier(state: &Path, scratch: &Path) -> Value {
    fs::create_dir_all(scratch).unwrap();
    fs::write(scratch.join("sample.txt"), "frontier sample\n").unwrap();
    run(&[
        "frontier",
        "--root",
        scratch.to_str().unwrap(),
        "--min-mb",
        "1",
        "--state-dir",
        state.to_str().unwrap(),
    ])
}

#[test]
fn frontier_flows_through_state_commit_into_git_history() {
    let root = temp("roundtrip");
    let state = root.0.join("state");
    let repo = root.0.join("backup");
    init_backup(&repo);
    fs::create_dir_all(state.join("snapshots")).unwrap();
    fs::write(state.join("snapshots/disk_snapshot.json"), "{}\n").unwrap();

    let ledger = produce_frontier(&state, &root.0.join("scratch"));
    assert_eq!(ledger["mode"], "complete");
    assert_eq!(ledger["canonical"], true);
    assert_eq!(ledger["accounting_equation"]["display_ledger_valid"], true);

    run(&[
        "state-commit",
        "--repo",
        repo.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
    ]);

    let committed = git(&repo, &["show", "HEAD:ledger/topdown-5g.json"]);
    let committed: Value = serde_json::from_str(&committed).unwrap();
    assert_eq!(committed["captured_at"], ledger["captured_at"]);

    let history = run(&[
        "history",
        "--state-dir",
        repo.to_str().unwrap(),
        "--days",
        "7",
    ]);
    assert_eq!(history["availability"], "available");
    assert_eq!(history["valid_samples"], 1);
}

#[test]
fn absent_or_partial_frontier_keeps_snapshot_publication_working() {
    let root = temp("optional-frontier");
    let state = root.0.join("state");
    let repo = root.0.join("backup");
    init_backup(&repo);
    fs::create_dir_all(state.join("snapshots")).unwrap();
    fs::write(state.join("snapshots/disk_snapshot.json"), "{}\n").unwrap();

    let ledger = produce_frontier(&state, &root.0.join("scratch"));
    let mut partial = ledger.clone();
    partial["mode"] = "partial".into();
    partial["canonical"] = false.into();
    fs::write(
        state.join("ledger/topdown-5g.json"),
        serde_json::to_vec(&partial).unwrap(),
    )
    .unwrap();

    run(&[
        "state-commit",
        "--repo",
        repo.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
    ]);
    assert!(git(
        &repo,
        &["cat-file", "-e", "HEAD:snapshots/disk_snapshot.json"]
    )
    .is_empty());
    let absent = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["cat-file", "-e", "HEAD:ledger/topdown-5g.json"])
        .status()
        .unwrap();
    assert!(!absent.success());
}

#[test]
fn linked_frontier_source_is_not_followed_or_published() {
    let root = temp("linked-frontier");
    let state = root.0.join("state");
    let repo = root.0.join("backup");
    init_backup(&repo);
    fs::create_dir_all(state.join("snapshots")).unwrap();
    fs::create_dir_all(state.join("ledger")).unwrap();
    fs::write(state.join("snapshots/disk_snapshot.json"), "{}\n").unwrap();
    let outside = root.0.join("outside.json");
    fs::write(&outside, "{}\n").unwrap();
    std::os::unix::fs::symlink(&outside, state.join("ledger/topdown-5g.json")).unwrap();

    run(&[
        "state-commit",
        "--repo",
        repo.to_str().unwrap(),
        "--state-dir",
        state.to_str().unwrap(),
    ]);
    assert!(fs::read_link(state.join("ledger/topdown-5g.json")).is_ok());
    let exists = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["cat-file", "-e", "HEAD:ledger/topdown-5g.json"])
        .status()
        .unwrap();
    assert!(!exists.success());
    assert!(git(
        &repo,
        &["cat-file", "-e", "HEAD:snapshots/disk_snapshot.json"]
    )
    .is_empty());
}
