use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("OUTPUT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!(
            "diskm-standalone-{}-{name}-{nonce}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        fs::create_dir_all(&state).unwrap();
        Self { root, home, state }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(DISKM)
            .args(args)
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_CONFIG", self.root.join("config.json"))
            .env_remove("DISKM_HOST_OPERATIONS")
            .output()
            .unwrap()
    }

    // Place recording failure stubs at every legacy executable location. Any
    // invocation appends to the log, failing the zero-invocation assertions.
    fn legacy_stub_log(&self) -> PathBuf {
        let log = self.root.join("legacy-invocations.log");
        let native = self.home.join(".local/libexec/diskm-native/legacy");
        fs::create_dir_all(&native).unwrap();
        for path in [native.join("diskm"), self.root.join("legacy-operations")] {
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\necho \"$0 $*\" >> '{}'\nexit 99\n",
                    log.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        log
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn unknown_command_is_a_usage_error_and_never_forwards() {
    let fx = Fixture::new("unknown");
    let log = fx.legacy_stub_log();
    let out = fx.run(&["definitely-not-a-command"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unknown command"), "{stderr}");
    assert!(
        !stderr.contains("no host operations configured"),
        "{stderr}"
    );
    assert!(!log.exists(), "legacy executable was invoked");
}

#[test]
fn help_and_review_work_without_host_operations() {
    let fx = Fixture::new("help");
    let log = fx.legacy_stub_log();
    let out = fx.run(&["--help"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    for command in [
        "run",
        "inventory",
        "scratch-dir",
        "scratch-new",
        "worktree-new",
        "volume",
        "time-windows",
        "scratch-sweep",
        "session-prune",
    ] {
        assert!(text.contains(command), "help omits {command}: {text}");
    }
    let review = fx.run(&["review"]);
    assert!(review.status.success(), "{review:?}");
    assert!(!log.exists(), "legacy executable was invoked");
}

#[test]
fn run_help_exposes_admission_contract() {
    let fx = Fixture::new("runhelp");
    let out = fx.run(&["run", "--help"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    for token in ["--repo", "--purpose", "--kind", "--budget-bytes"] {
        assert!(text.contains(token), "run help omits {token}: {text}");
    }
}

#[test]
fn volume_and_scratch_commands_resolve_locally() {
    let fx = Fixture::new("volume");
    fs::write(fx.root.join("config.json"), "{}").unwrap();
    let log = fx.legacy_stub_log();
    let scratch = fx.run(&["volume", "path", "scratch"]);
    // Unconfigured host: explicit non-success (3) instead of forwarding.
    assert_eq!(scratch.status.code(), Some(3), "{scratch:?}");
    assert!(!String::from_utf8_lossy(&scratch.stderr).contains("host operations"));
    let unknown = fx.run(&["volume", "bogus"]);
    assert_eq!(unknown.status.code(), Some(2), "{unknown:?}");
    assert!(!log.exists(), "legacy executable was invoked");
}

#[test]
fn zero_budget_refusal_spawns_nothing_and_writes_receipt() {
    let fx = Fixture::new("zerobudget");
    fs::write(fx.root.join("config.json"), "{}").unwrap();
    let marker = fx.root.join("marker");
    let out = fx.run(&[
        "run",
        "--repo",
        fx.root.to_str().unwrap(),
        "--purpose",
        "test",
        "--kind",
        "build",
        "--budget-bytes",
        "0",
        "--",
        "/bin/sh",
        "-c",
        &format!("touch '{}'", marker.display()),
    ]);
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert!(!marker.exists(), "refused job must spawn nothing");
    let receipt = String::from_utf8_lossy(&out.stderr);
    assert!(receipt.contains("deferred"), "{receipt}");
}

#[test]
fn missing_scratch_mount_refuses_and_spawns_nothing() {
    let fx = Fixture::new("nomount");
    fs::write(fx.root.join("config.json"), "{}").unwrap();
    let marker = fx.root.join("marker");
    let out = fx.run(&[
        "run",
        "--repo",
        fx.root.to_str().unwrap(),
        "--purpose",
        "test",
        "--kind",
        "build",
        "--budget-bytes",
        "1048576",
        "--",
        "/bin/sh",
        "-c",
        &format!("touch '{}'", marker.display()),
    ]);
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert!(!marker.exists());
    let receipt = String::from_utf8_lossy(&out.stderr);
    assert!(receipt.contains("deferred"), "{receipt}");
    assert!(!receipt.contains("insufficient"), "{receipt}");
}

#[test]
fn source_has_no_legacy_forwarding_wiring() {
    let main =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs")).unwrap();
    assert!(!main.contains("DISKM_HOST_OPERATIONS"));
    assert!(!main.contains("host operations"));
    let deploy = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/deploy_native.sh"),
    )
    .unwrap();
    for forbidden in [
        "DISKM_HOST_OPERATIONS",
        "operations_revision",
        "operations_sha256",
        "diskm-native",
    ] {
        assert!(
            !deploy.contains(forbidden),
            "deploy script retains {forbidden}"
        );
    }
}
