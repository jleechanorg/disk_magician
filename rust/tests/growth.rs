use serde_json::Value;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");
static FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    base: PathBuf,
    state: PathBuf,
    root: PathBuf,
    run: PathBuf,
    created_dirs: Vec<PathBuf>,
    extras: Vec<PathBuf>,
    pack: PathBuf,
    external: PathBuf,
    home: PathBuf,
    config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let unique = FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let unresolved_base = std::env::temp_dir().join(format!(
            "diskm-growth-test-{}-{nonce}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&unresolved_base).unwrap();
        let base = fs::canonicalize(unresolved_base).unwrap();
        let state = base.join("state");
        fs::create_dir_all(state.join("repo/config")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(state.join("repo/config/config.json"), "{}").unwrap();
        let real_home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let home = base.join("home");
        fs::create_dir_all(home.join(".gemini/antigravity-cli/conversations")).unwrap();
        let registry = std::env::var_os("DISK_MAGICIAN_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| real_home.join(".disk_magician_state"))
            .join("volumes/registry.json");
        if registry.is_file() {
            fs::create_dir_all(state.join("volumes")).unwrap();
            fs::copy(registry, state.join("volumes/registry.json")).unwrap();
        }
        let output = Command::new(DISKM)
            .arg("scratch-dir")
            .env("DISK_MAGICIAN_STATE_DIR", &state)
            .env("DISK_MAGICIAN_STATE_REPO", state.join("repo"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let root = fs::canonicalize(PathBuf::from(
            String::from_utf8(output.stdout).unwrap().trim(),
        ))
        .unwrap();
        let config = real_home.join(".config/disk-magician/config.json");
        let purpose = format!("growth-{}-{nonce}-{unique}", std::process::id());
        let repo_path = base.join(format!("growthrepo-{nonce}"));
        fs::create_dir(&repo_path).unwrap();
        let date = diskm_date();
        let repo_name = repo_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let repo_parent = root.join("runs").join(&date).join(repo_name);
        let date_parent = root.join("runs").join(&date);
        let mut created_dirs = Vec::new();
        if !date_parent.exists() {
            created_dirs.push(date_parent.clone());
        }
        if !repo_parent.exists() {
            created_dirs.push(repo_parent.clone());
        }
        let output = Command::new(DISKM)
            .arg("scratch-new")
            .arg(&repo_path)
            .arg(&purpose)
            .args(["--kind", "build", "--owner-pid"])
            .arg(std::process::id().to_string())
            .env("DISK_MAGICIAN_STATE_DIR", &state)
            .env("DISK_MAGICIAN_STATE_REPO", state.join("repo"))
            .env("DISKM_CREATOR", "diskm-growth-test")
            .env("DISKM_SESSION_ID", "growth-integration")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let run = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        assert!(
            run.starts_with(root.join("runs")),
            "run outside registered Scratch: {}",
            run.display()
        );
        let pack = repo_path.join(".git/objects/pack");
        let external = base.join("outside/build");
        fs::create_dir_all(&pack).unwrap();
        fs::create_dir_all(&external).unwrap();
        Self {
            base,
            state,
            root,
            run,
            created_dirs,
            extras: Vec::new(),
            pack,
            external,
            home,
            config,
        }
    }

    fn command(
        &self,
        run: &std::path::Path,
        output: &std::path::Path,
        pack: &std::path::Path,
    ) -> Output {
        let mut command = Command::new(DISKM);
        command
            .args(["growth", "--run"])
            .arg(run)
            .arg("--output")
            .arg(output)
            .arg("--pack")
            .arg(pack)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_STATE_REPO", self.state.join("repo"));
        command.output().unwrap()
    }

    fn command_with_home(
        &self,
        run: &std::path::Path,
        output: &std::path::Path,
        pack: &std::path::Path,
    ) -> Output {
        let mut command = Command::new(DISKM);
        command
            .args(["growth", "--run"])
            .arg(run)
            .arg("--output")
            .arg(output)
            .arg("--pack")
            .arg(pack)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_STATE_REPO", self.state.join("repo"))
            .env("DISK_MAGICIAN_CONFIG", &self.config)
            .env("HOME", &self.home);
        command.output().unwrap()
    }

    fn complete(&self, output: &std::path::Path) -> Value {
        let result = self.command(&self.run, output, &self.pack);
        assert!(
            result.status.success(),
            "status={} stdout={} stderr={}",
            result.status,
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
        );
        assert!(result.stderr.is_empty());
        assert_eq!(result.stdout.iter().filter(|&&b| b == b'\n').count(), 1);
        serde_json::from_slice(&result.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = Command::new(DISKM)
            .args(["scratch-finish"])
            .arg(&self.run)
            .arg("abandoned")
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_STATE_REPO", self.state.join("repo"))
            .output();
        let _ = fs::remove_dir_all(&self.run);
        for path in &self.extras {
            let _ = fs::remove_file(path);
            let _ = fs::remove_dir(path);
        }
        for path in self.created_dirs.iter().rev() {
            let _ = fs::remove_dir(path);
        }
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl Fixture {
    fn extra(&mut self, path: PathBuf) {
        self.extras.push(path);
    }
}

fn diskm_date() -> String {
    let output = Command::new("date")
        .args(["-u", "+%Y%m%d"])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

// Unconfigured hosts deliberately allocate under the system temp root.
// Exercise that rejection through the binary. Unit tests cover measurement
// independently of host registration on every platform.
fn registered_fixture() -> Option<Fixture> {
    let f = Fixture::new();
    if f.root != fs::canonicalize("/tmp").unwrap() {
        return Some(f);
    }
    let output = f.command(&f.run, &f.run, &f.pack);
    assert_eq!(output.status.code(), Some(75));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["gap"], "run");
    assert!(value["placement"].is_null() && value["allocated_bytes"].is_null());
    None
}

#[test]
fn reports_lease_identity_and_output_location_without_changing_lease() {
    let Some(fixture) = registered_fixture() else {
        return;
    };
    let before = fs::read_dir(fixture.state.join("scratch-runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lease_before = fs::read(&before).unwrap();
    let result = fixture.complete(&fixture.run);
    let run_metadata = fs::metadata(&fixture.run).unwrap();
    assert_eq!(result["v"], 1);
    assert_eq!(
        result["run"],
        serde_json::json!([run_metadata.dev(), run_metadata.ino()])
    );
    assert_eq!(result["placement"], "in_run");
    assert_eq!(
        result["pack"],
        serde_json::json!([
            fs::metadata(&fixture.pack).unwrap().dev(),
            fs::metadata(&fixture.pack).unwrap().ino()
        ])
    );
    assert_eq!(result["temp_files"], 0);
    assert_eq!(result["allocated_bytes"], 0);
    assert!(result["gap"].is_null());
    assert_eq!(fs::read(before).unwrap(), lease_before);
    let result = fixture.complete(&fixture.external);
    assert_eq!(result["placement"], "outside_run");
}

#[test]
fn placement_uses_directory_ancestry_not_prefix_or_symlink_resolution() {
    let Some(mut fixture) = registered_fixture() else {
        return;
    };
    let sibling_prefix = fixture.run.with_file_name(format!(
        "{}-sibling",
        fixture.run.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir(&sibling_prefix).unwrap();
    fixture.extra(sibling_prefix.clone());
    assert_eq!(
        fixture.complete(&sibling_prefix)["placement"],
        "outside_run"
    );
    let alias = fixture.run.with_file_name("growth-alias");
    symlink(&fixture.run, &alias).unwrap();
    fixture.extra(alias.clone());
    let output = fixture.command(&fixture.run, &alias, &fixture.pack);
    assert_eq!(output.status.code(), Some(75));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["placement"], Value::Null);
    assert_eq!(value["gap"], "output");
}

#[test]
fn counts_only_temporary_regular_files_and_deduplicates_hardlinks() {
    let Some(fixture) = registered_fixture() else {
        return;
    };
    let temp = fixture.pack.join("tmp_pack_a");
    fs::write(&temp, vec![0_u8; 8192]).unwrap();
    let normal = fixture.pack.join("pack-real.pack");
    fs::write(&normal, vec![0_u8; 2048]).unwrap();
    fs::hard_link(&temp, fixture.pack.join("tmp_idx_link")).unwrap();
    let value = fixture.complete(&fixture.run);
    assert_eq!(value["temp_files"], 1);
    assert_eq!(
        value["allocated_bytes"],
        fs::metadata(&temp).unwrap().blocks() * 512
    );
}

#[test]
fn excludes_symlink_pack_entries() {
    let Some(fixture) = registered_fixture() else {
        return;
    };
    let temp = fixture.pack.join("tmp_pack_target");
    fs::write(&temp, b"target").unwrap();
    symlink(&temp, fixture.pack.join("tmp_pack_link")).unwrap();
    let value = fixture.complete(&fixture.run);
    assert_eq!(value["temp_files"], 1);
    assert_eq!(
        value["allocated_bytes"],
        fs::metadata(temp).unwrap().blocks() * 512
    );
}

#[test]
fn missing_pack_returns_a_partial_gap_and_keeps_valid_placement() {
    let Some(fixture) = registered_fixture() else {
        return;
    };
    let result = fixture.command(&fixture.run, &fixture.run, &fixture.pack.join("missing"));
    assert_eq!(result.status.code(), Some(75));
    assert!(result.stderr.is_empty());
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["placement"], "in_run");
    assert!(value["pack"].is_null());
    assert!(value["temp_files"].is_null());
    assert!(value["allocated_bytes"].is_null());
    assert_eq!(value["gap"], "pack");
}

#[test]
fn rejects_more_than_the_bounded_pack_entry_limit() {
    let Some(fixture) = registered_fixture() else {
        return;
    };
    for i in 0..4097 {
        fs::write(fixture.pack.join(format!("tmp_pack_{i:04}")), []).unwrap();
    }
    let result = fixture.command(&fixture.run, &fixture.run, &fixture.pack);
    assert_eq!(result.status.code(), Some(75));
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["placement"], "in_run");
    assert_eq!(value["gap"], "pack");
    assert!(value["temp_files"].is_null());
    assert!(value["allocated_bytes"].is_null());
}

#[test]
fn rejects_protected_conversation_store_as_a_pack_source() {
    let Some(fixture) = registered_fixture() else {
        return;
    };
    if !fixture.config.is_file() {
        return;
    }
    let protected = fixture
        .home
        .join(".gemini/antigravity-cli/conversations/objects/pack");
    fs::create_dir_all(&protected).unwrap();
    assert!(protected.is_dir());
    let result = fixture.command_with_home(&fixture.run, &fixture.run, &protected);
    assert_eq!(result.status.code(), Some(75));
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["gap"], "pack");
    assert!(value["allocated_bytes"].is_null());
}

#[test]
fn invalid_or_finished_lease_and_invalid_arguments_do_not_measure() {
    let fixture = Fixture::new();
    let parent = fixture.run.parent().unwrap().to_path_buf();
    assert_eq!(
        fixture
            .command(&parent, &parent, &fixture.pack)
            .status
            .code(),
        Some(75)
    );
    let parent_path = fixture.command(&fixture.run, &fixture.run.join("../"), &fixture.pack);
    assert_eq!(parent_path.status.code(), Some(2));
    assert!(parent_path.stdout.is_empty());
    assert!(!Command::new(DISKM)
        .args(["growth", "--run"])
        .output()
        .unwrap()
        .status
        .success());
    let duplicate = Command::new(DISKM)
        .args(["growth", "--run"])
        .arg(&fixture.run)
        .arg("--run")
        .arg(&fixture.run)
        .arg("--output")
        .arg(&fixture.run)
        .arg("--pack")
        .arg(&fixture.pack)
        .output()
        .unwrap();
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(duplicate.stdout.is_empty());
    let finish = Command::new(DISKM)
        .args(["scratch-finish"])
        .arg(&fixture.run)
        .arg("abandoned")
        .env("DISK_MAGICIAN_STATE_DIR", &fixture.state)
        .env("DISK_MAGICIAN_STATE_REPO", fixture.state.join("repo"))
        .output()
        .unwrap();
    assert!(finish.status.success());
    let result = fixture.command(&fixture.run, &fixture.run, &fixture.pack);
    assert_eq!(result.status.code(), Some(75));
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["gap"], "run");
}
