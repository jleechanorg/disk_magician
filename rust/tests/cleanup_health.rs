use serde_json::Value;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "diskm-health-cli-{name}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[&str]) -> (Option<i32>, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code(),
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
    )
}

#[test]
fn cleanup_health_cli_reports_degraded_empty_state() {
    let f = Fixture::new("empty");
    let (status, value) = run(&["cleanup-health", "--state-dir", f.0.to_str().unwrap()]);
    assert_eq!(status, Some(0), "{value}");
    assert_eq!(value["status"], "degraded");
    assert_eq!(value["receipts_observation"], "absent");
}

#[test]
fn rotate_logs_preview_then_truncate_only_matching_files_over_threshold() {
    let f = Fixture::new("rotate");
    let logs = f.0.join("logs");
    fs::create_dir_all(&logs).unwrap();
    let big = logs.join("disk-magician-pressure.log");
    fs::write(&big, vec![b'x'; 2048]).unwrap();
    let equal = logs.join("disk-magician-equal.log");
    fs::write(&equal, vec![b'e'; 1024]).unwrap();
    let unrelated = logs.join("other.log");
    fs::write(&unrelated, vec![b'o'; 2048]).unwrap();
    let hard = logs.join("disk-magician-hard.log");
    fs::write(&hard, vec![b'h'; 2048]).unwrap();
    let hard_alias = logs.join("hard-alias.log");
    fs::hard_link(&hard, &hard_alias).unwrap();
    let link_target = logs.join("target.txt");
    fs::write(&link_target, vec![b't'; 2048]).unwrap();
    let symlink = logs.join("disk-magician-link.log");
    std::os::unix::fs::symlink(&link_target, &symlink).unwrap();
    let audit = logs.join("disk-magician-deletions.log");
    let history = vec![b'a'; 2048];
    fs::write(&audit, &history).unwrap();

    let invoke = |clean: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
        command.args([
            "rotate-logs",
            "--dir",
            logs.to_str().unwrap(),
            "--max-bytes",
            "1024",
        ]);
        if clean {
            command.args(["--clean", "--json"]);
        }
        let output = command.output().unwrap();
        (
            output.status.code(),
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        )
    };
    let (status, preview) = invoke(false);
    assert_eq!(status, Some(0), "{preview}");
    assert_eq!(fs::metadata(&big).unwrap().len(), 2048);
    let (status, result) = invoke(true);
    assert_eq!(status, Some(0), "{result}");
    assert_eq!(
        fs::metadata(&big).unwrap().len(),
        0,
        "eligible file should truncate"
    );
    assert_eq!(
        fs::metadata(&hard).unwrap().len(),
        2048,
        "hardlinked file must be skipped"
    );
    assert_eq!(fs::metadata(&hard_alias).unwrap().len(), 2048);
    assert_eq!(fs::read(&link_target).unwrap().len(), 2048);
    assert!(fs::symlink_metadata(&symlink)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&audit).unwrap(), history);
    let (status, result) = invoke(true);
    assert_eq!(status, Some(0), "{result}");
    assert_eq!(
        fs::metadata(&big).unwrap().len(),
        0,
        "a second rotation must leave the already truncated log alone"
    );
    assert_eq!(fs::metadata(&hard).unwrap().len(), 2048);
    assert_eq!(fs::metadata(&equal).unwrap().len(), 1024);
    assert_eq!(fs::metadata(&unrelated).unwrap().len(), 2048);
    assert_ne!(
        fs::metadata(&big).unwrap().ino(),
        fs::metadata(&hard).unwrap().ino()
    );
    assert_eq!(fs::read(&audit).unwrap(), history);
}

#[test]
fn rotate_logs_preserves_inode_for_open_append_writer() {
    let f = Fixture::new("open-writer");
    let logs = f.0.join("logs");
    fs::create_dir_all(&logs).unwrap();
    let target = logs.join("disk-magician-open.log");
    fs::write(&target, b"start").unwrap();
    let ready = f.0.join("ready");
    let go = f.0.join("go");
    let script = "exec 3>>\"$1\"; : > \"$2\"; while [ ! -e \"$3\" ]; do sleep 0.02; done; printf after >&3; sleep 30";
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(&target)
        .arg(&ready)
        .arg(&go)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(ready.exists(), "child did not open log");
    let inode = fs::metadata(&target).unwrap().ino();
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "rotate-logs",
            "--dir",
            logs.to_str().unwrap(),
            "--max-bytes",
            "1",
            "--clean",
        ])
        .output()
        .unwrap();
    fs::write(&go, b"go").unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while fs::metadata(&target).unwrap().len() < 5 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(fs::metadata(&target).unwrap().ino(), inode);
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(fs::read(&target).unwrap(), b"after");
}
