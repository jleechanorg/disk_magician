use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

fn unique(label: &str) -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("diskm-creator-{label}-{}-{nonce}", std::process::id())
}

struct Fixture {
    state: PathBuf,
    root: PathBuf,
    created: Vec<PathBuf>,
}

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let state =
            std::env::temp_dir().join(format!("diskm-creator-test-{}-{nonce}", std::process::id()));
        fs::create_dir_all(state.join("repo/config")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(state.join("repo/config/config.json"), "{}").unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let registry = std::env::var_os("DISK_MAGICIAN_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".disk_magician_state"))
            .join("volumes/registry.json");
        if registry.is_file() {
            fs::create_dir_all(state.join("volumes")).unwrap();
            fs::copy(registry, state.join("volumes/registry.json")).unwrap();
        }
        let mut fixture = Self {
            state,
            root: PathBuf::new(),
            created: Vec::new(),
        };
        // Discovery must use the same private config and registry as allocation.
        let output = fixture.command(&["scratch-dir"]);
        assert!(
            output.status.success(),
            "scratch-dir root lookup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        fixture.root = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        fixture
    }

    fn command(&self, args: &[&str]) -> Output {
        self.command_as(args, "diskm-creator-test", "shared-session")
    }

    fn command_as(&self, args: &[&str], label: &str, session: &str) -> Output {
        Command::new(DISKM)
            .args(args)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_STATE_REPO", self.state.join("repo"))
            .env("DISKM_CREATOR", label)
            .env("DISKM_SESSION_ID", session)
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for path in &self.created {
            let _ = fs::remove_dir_all(path);
        }
        let _ = fs::remove_dir_all(&self.state);
    }
}

#[test]
fn scratch_run_owns_each_command_and_records_success_or_failure() {
    let mut fx = Fixture::new();
    let repo = fx.state.join("repo");
    let output = fx.command(&[
        "scratch-run",
        repo.to_str().unwrap(),
        "producer-test",
        "--kind",
        "render",
        "--",
        "/bin/sh",
        "-c",
        "printf '%s\\n' \"$DISKM_OUTPUT_DIR\"; test \"$PWD\" = \"$DISKM_OUTPUT_DIR\" && printf ok > result",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = PathBuf::from(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    );
    assert!(first.starts_with(fx.root.join("runs")));
    assert_eq!(fs::read(first.join("result")).unwrap(), b"ok");
    let lease = fx.command(&["scratch-lease", first.to_str().unwrap()]);
    assert!(lease.status.success());
    let lease: serde_json::Value = serde_json::from_slice(&lease.stdout).unwrap();
    assert_eq!(lease["lease"]["kind"], "build");
    assert_eq!(lease["finish"]["outcome"], "completed");
    fx.created.push(first);

    let failed = fx.command(&[
        "scratch-run",
        repo.to_str().unwrap(),
        "producer-test",
        "--kind",
        "build",
        "--",
        "/bin/sh",
        "-c",
        "printf '%s\\n' \"$DISKM_OUTPUT_DIR\"; printf failed > result; exit 7",
    ]);
    assert_eq!(failed.status.code(), Some(7));
    let second = PathBuf::from(
        String::from_utf8(failed.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    );
    assert_ne!(second, fx.created[0]);
    assert_eq!(fs::read(second.join("result")).unwrap(), b"failed");
    let lease = fx.command(&["scratch-lease", second.to_str().unwrap()]);
    let lease: serde_json::Value = serde_json::from_slice(&lease.stdout).unwrap();
    assert_eq!(lease["finish"]["outcome"], "abandoned");
    fx.created.push(second);
}

#[test]
fn scratch_dir_creator_can_be_looked_up_without_a_lease() {
    let mut fixture = Fixture::new();
    let unique = unique("test");
    let relative = format!("{unique}/nested");
    let allocated = fixture.command(&["scratch-dir", &relative]);
    assert!(
        allocated.status.success(),
        "scratch-dir failed: {}",
        String::from_utf8_lossy(&allocated.stderr)
    );
    let path = PathBuf::from(String::from_utf8(allocated.stdout).unwrap().trim());
    fixture.created.push(fixture.root.join(unique));

    if fixture.root == PathBuf::from("/tmp") {
        let inspected = fixture.command(&["scratch-lease", path.to_str().unwrap()]);
        assert!(!inspected.status.success());
        return;
    }

    let inspected = fixture.command(&["scratch-lease", path.to_str().unwrap()]);
    assert!(
        inspected.status.success(),
        "scratch-lease failed: {}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let record: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert!(record["lease"].is_null(), "{record}");
    assert_eq!(record["creator"]["label"], "diskm-creator-test");
    assert_eq!(
        record["creator"]["hints"]["DISKM_SESSION_ID"],
        "shared-session"
    );
    assert!(!fixture
        .command(&["scratch-finish", path.to_str().unwrap(), "completed"])
        .status
        .success());

    let alias = path.with_file_name("link");
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    assert!(!fixture
        .command(&["scratch-lease", alias.to_str().unwrap()])
        .status
        .success());

    // A real creator record must never mask an invalid lease at the same path.
    let digest = Sha256::digest(path.canonicalize().unwrap().as_os_str().as_bytes());
    let lease = fixture.state.join(format!("scratch-runs/{digest:x}.json"));
    fs::write(&lease, b"{").unwrap();
    assert!(!fixture
        .command(&["scratch-lease", path.to_str().unwrap()])
        .status
        .success());
    fs::remove_file(&lease).unwrap();
    assert!(fixture
        .command(&["scratch-lease", path.to_str().unwrap()])
        .status
        .success());

    let state_dir = fs::metadata(fixture.state.join("scratch-creators")).unwrap();
    assert_eq!(state_dir.permissions().mode() & 0o077, 0);
    let record = fs::read_dir(fixture.state.join("scratch-creators"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|record| record.extension().is_some_and(|ext| ext == "json"))
        .expect("private creator metadata record");
    assert_eq!(
        fs::metadata(record).unwrap().permissions().mode() & 0o077,
        0
    );
}

#[test]
fn scratch_dir_reuse_preserves_the_first_creator() {
    let mut fixture = Fixture::new();
    if fixture.root == PathBuf::from("/tmp") {
        return;
    }
    let unique = unique("reuse");
    let relative = format!("{unique}/nested");
    let first = fixture.command_as(
        &["scratch-dir", &relative],
        "first-creator",
        "first-session",
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let path = PathBuf::from(String::from_utf8(first.stdout).unwrap().trim());
    fixture.created.push(fixture.root.join(unique));
    let second = fixture.command_as(
        &["scratch-dir", &relative],
        "second-creator",
        "second-session",
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );

    let inspected = fixture.command(&["scratch-lease", path.to_str().unwrap()]);
    assert!(
        inspected.status.success(),
        "{}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let record: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(record["creator"]["label"], "first-creator");
    assert_eq!(
        record["creator"]["hints"]["DISKM_SESSION_ID"],
        "first-session"
    );
}

#[test]
fn plain_directory_is_not_given_scratch_creator_metadata() {
    let mut fixture = Fixture::new();
    if fixture.root == PathBuf::from("/tmp") {
        return;
    }
    let unique = unique("manual");
    let parent = fixture.root.join(&unique);
    fs::create_dir(&parent).unwrap();
    fixture.created.push(parent.clone());
    let path = parent.join("nested");
    fs::create_dir(&path).unwrap();

    let inspected = fixture.command(&["scratch-lease", path.to_str().unwrap()]);
    assert!(!inspected.status.success());
}

#[test]
fn replacing_a_created_directory_does_not_reuse_its_creator_record() {
    let mut fixture = Fixture::new();
    if fixture.root == PathBuf::from("/tmp") {
        return;
    }
    let unique = unique("replace");
    let relative = format!("{unique}/nested");
    let allocated = fixture.command(&["scratch-dir", &relative]);
    assert!(
        allocated.status.success(),
        "{}",
        String::from_utf8_lossy(&allocated.stderr)
    );
    let path = PathBuf::from(String::from_utf8(allocated.stdout).unwrap().trim());
    let parent = fixture.root.join(unique);
    fixture.created.push(parent);

    assert_eq!(path, fixture.root.join(&relative));
    fs::rename(&path, path.with_file_name("previous")).unwrap();
    fs::create_dir(&path).unwrap();
    let inspected = fixture.command(&["scratch-lease", path.to_str().unwrap()]);
    assert!(!inspected.status.success());
}

#[test]
fn concurrent_scratch_dir_allocators_leave_one_consistent_creator() {
    let mut fixture = Fixture::new();
    if fixture.root == PathBuf::from("/tmp") {
        return;
    }
    let unique = unique("race");
    let relative = format!("{unique}/nested");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let fixture_ref = &fixture;
    let relative_ref = &relative;
    let (first, second) = std::thread::scope(|scope| {
        let barrier_a = barrier.clone();
        let barrier_b = barrier.clone();
        let first = scope.spawn(move || {
            barrier_a.wait();
            fixture_ref.command_as(&["scratch-dir", relative_ref], "race-a", "session-a")
        });
        let fixture_ref = &fixture;
        let relative_ref = &relative;
        let second = scope.spawn(move || {
            barrier_b.wait();
            fixture_ref.command_as(&["scratch-dir", relative_ref], "race-b", "session-b")
        });
        barrier.wait();
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let path = PathBuf::from(String::from_utf8(first.stdout).unwrap().trim());
    let second_path = PathBuf::from(String::from_utf8(second.stdout).unwrap().trim());
    assert_eq!(path, second_path);
    fixture.created.push(fixture.root.join(unique));

    let inspected = fixture.command(&["scratch-lease", path.to_str().unwrap()]);
    assert!(
        inspected.status.success(),
        "{}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let record: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    let (label, session) = match record["creator"]["label"].as_str().unwrap() {
        "race-a" => ("race-a", "session-a"),
        "race-b" => ("race-b", "session-b"),
        other => panic!("unexpected creator {other}"),
    };
    assert_eq!(record["creator"]["label"], label);
    assert_eq!(record["creator"]["hints"]["DISKM_SESSION_ID"], session);
}
