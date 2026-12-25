use diskm_shadow::scratch_expired::{sweep, Hooks, Run};
use diskm_shadow::scratch_target::check_completed_build;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

/// `check_completed_build` reads the process-wide state-dir variable.
static STATE_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A private state directory plus every run this test allocated.
struct Fixture {
    state: PathBuf,
    runs: Vec<PathBuf>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for run in &self.runs {
            let _ = fs::remove_dir_all(run);
        }
        let _ = fs::remove_dir_all(&self.state);
    }
}

fn fixture(name: &str) -> Fixture {
    let state = std::env::temp_dir().join(format!("diskm-lease-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&state);
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    // A host with a registered Scratch volume keeps its registry in the state
    // directory; carry it over so lookups verify the same volume.
    let registry = PathBuf::from(std::env::var_os("HOME").unwrap())
        .join(".disk_magician_state/volumes/registry.json");
    if registry.is_file() {
        fs::create_dir_all(state.join("volumes")).unwrap();
        fs::copy(&registry, state.join("volumes/registry.json")).unwrap();
    }
    if cfg!(target_os = "linux") {
        fs::create_dir_all(state.join("repo/config")).unwrap();
        fs::write(state.join("repo/config/config.json"), "{}").unwrap();
    }
    Fixture {
        state,
        runs: Vec::new(),
    }
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Environment every diskm call in a fixture uses.
fn env(f: &Fixture) -> Vec<(&'static str, PathBuf)> {
    let mut vars = vec![("DISK_MAGICIAN_STATE_DIR", f.state.clone())];
    if cfg!(target_os = "linux") {
        vars.push(("DISK_MAGICIAN_STATE_REPO", f.state.join("repo")));
    }
    vars
}

fn diskm(f: &Fixture, args: &[&str]) -> Output {
    Command::new(DISKM)
        .args(args)
        .envs(env(f))
        .output()
        .unwrap()
}

/// Runs `check_completed_build` with this fixture's process-wide environment.
fn in_fixture_env<T>(f: &Fixture, action: impl FnOnce() -> T) -> T {
    let _guard = STATE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (name, value) in env(f) {
        std::env::set_var(name, value);
    }
    action()
}

/// Allocates through a short-lived `sh`, as `$(diskm scratch-new ...)` does,
/// so the recorded owner exits as soon as allocation returns.
fn allocate(f: &mut Fixture, kind: &str, extra: &[&str]) -> PathBuf {
    let output = Command::new("sh")
        .arg("-c")
        .arg(r#"exec_out=$("$0" scratch-new "$@") || exit $?; printf '%s' "$exec_out""#)
        .arg(DISKM)
        .arg(repo())
        .arg("lease-lifecycle")
        .arg("--kind")
        .arg(kind)
        .args(extra)
        .envs(env(&*f))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "scratch-new failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    f.runs.push(run.clone());
    run
}

fn lease(f: &Fixture, run: &Path) -> serde_json::Value {
    let output = diskm(f, &["scratch-lease", run.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn verdict(f: &Fixture, run: &Path) -> Result<(), &'static str> {
    let root = PathBuf::from(lease(f, run)["lease"]["root"].as_str().unwrap());
    in_fixture_env(f, || check_completed_build(&root, run))
}

fn finish(f: &Fixture, run: &Path, outcome: &str) -> Output {
    diskm(f, &["scratch-finish", run.to_str().unwrap(), outcome])
}

#[test]
fn finish_from_a_different_process_of_the_same_user_succeeds() {
    let mut f = fixture("finish");
    let run = allocate(&mut f, "build", &[]);
    let output = finish(&f, &run, "completed");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let inspected = lease(&f, &run);
    assert_eq!(inspected["finish"]["outcome"], "completed");
    assert!(
        inspected["finish"]["finished_by"].is_object(),
        "{inspected}"
    );
    assert_eq!(verdict(&f, &run), Ok(()));
}

#[test]
fn finish_twice_with_different_outcomes_fails() {
    let mut f = fixture("refinish");
    let run = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &run, "completed").status.success());
    assert!(finish(&f, &run, "completed").status.success());
    assert!(!finish(&f, &run, "abandoned").status.success());
}

#[test]
fn owner_pid_records_the_given_live_process() {
    let mut f = fixture("ownerpid");
    let pid = std::process::id().to_string();
    let run = allocate(&mut f, "build", &["--owner-pid", &pid]);
    assert_eq!(
        lease(&f, &run)["lease"]["owner"]["pid"].as_u64(),
        Some(u64::from(std::process::id()))
    );
}

#[test]
fn owner_pid_rejects_a_missing_process() {
    let f = fixture("ownerpid-missing");
    let output = diskm(
        &f,
        &[
            "scratch-new",
            repo().to_str().unwrap(),
            "lease-lifecycle",
            "--kind",
            "build",
            "--owner-pid",
            "2147483646",
        ],
    );
    assert!(!output.status.success());
}

#[test]
fn unfinished_build_with_exited_owner_qualifies() {
    let mut f = fixture("abandoned");
    let run = allocate(&mut f, "build", &[]);
    assert_eq!(lease(&f, &run)["owner_process_state"], "exited");
    assert_eq!(verdict(&f, &run), Ok(()));
}

#[test]
fn unfinished_build_with_live_owner_is_kept() {
    let mut f = fixture("live");
    let pid = std::process::id().to_string();
    let run = allocate(&mut f, "build", &["--owner-pid", &pid]);
    assert_eq!(verdict(&f, &run), Err("kept:producer-still-live"));
}

#[test]
fn abandoned_finish_qualifies() {
    let mut f = fixture("abandon-finish");
    let run = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &run, "abandoned").status.success());
    assert_eq!(verdict(&f, &run), Ok(()));
}

#[test]
fn unfinished_evidence_run_is_kept() {
    let mut f = fixture("evidence");
    let run = allocate(&mut f, "evidence", &[]);
    assert_eq!(verdict(&f, &run), Err("kept:protected-bundle-kind"));
}

#[test]
fn lease_records_allocator_creator_hints_separately_from_owner() {
    let mut f = fixture("creator");
    let output = Command::new("sh")
        .arg("-c")
        .arg(r#"exec_out=$("$0" scratch-new "$@") || exit $?; printf '%s' "$exec_out""#)
        .arg(DISKM)
        .arg(repo())
        .arg("creator")
        .arg("--kind")
        .arg("build")
        .arg("--owner-pid")
        .arg(std::process::id().to_string())
        .envs(env(&f))
        .env("DISKM_CREATOR", "creator-test")
        .env("DISKM_SESSION_ID", "session-inner")
        .env("CODEX_THREAD_ID", "thread-outer")
        .env("CLAUDE_CODE_SESSION_ID", "claude-session")
        .env("CMUX_WORKSPACE_ID", "workspace-7")
        .env("CMUX_SURFACE_ID", "surface-9")
        .env("UNLISTED_CREATOR_TEST", "must-not-be-captured")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "scratch-new failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    f.runs.push(run.clone());

    let inspected = lease(&f, &run);
    assert_eq!(inspected["lease"]["owner"]["pid"], std::process::id());
    assert_eq!(inspected["lease"]["creator"]["label"], "creator-test");
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["DISKM_SESSION_ID"],
        "session-inner"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CODEX_THREAD_ID"],
        "thread-outer"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CLAUDE_CODE_SESSION_ID"],
        "claude-session"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CMUX_WORKSPACE_ID"],
        "workspace-7"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CMUX_SURFACE_ID"],
        "surface-9"
    );
    assert_eq!(
        inspected["lease"]["creator"]["cwd"],
        std::env::current_dir().unwrap().to_string_lossy().as_ref()
    );
    assert!(!inspected.to_string().contains("must-not-be-captured"));
}

#[test]
fn completed_build_still_qualifies() {
    let mut f = fixture("completed");
    let run = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &run, "completed").status.success());
    assert_eq!(verdict(&f, &run), Ok(()));
}

#[test]
fn released_attempts_preserve_real_build_and_evidence_bundles() {
    let mut f = fixture("registered-attempts");
    for kind in ["build", "evidence"] {
        let parent = allocate(&mut f, kind, &[]);
        let adjacent_evidence = allocate(&mut f, "evidence", &[]);
        let old = parent.join("old-attempt");
        let latest = parent.join("latest-attempt");
        for path in [&old, &latest, &adjacent_evidence] {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join("output"), b"attempt output").unwrap();
        }
        if kind == "build" {
            assert!(finish(&f, &parent, "completed").status.success());
        }

        let attempt = |path: &Path, outcome: &str| {
            let metadata = fs::symlink_metadata(path).unwrap();
            serde_json::json!({
                "path": path,
                "dev": metadata.dev(),
                "ino": metadata.ino(),
                "outcome": outcome
            })
        };
        let registry = f.state.join("build-attempts.json");
        fs::write(
            &registry,
            serde_json::to_vec(&serde_json::json!([[
                attempt(&old, "success"),
                attempt(&latest, "success")
            ]]))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&registry, fs::Permissions::from_mode(0o600)).unwrap();

        let root = PathBuf::from(lease(&f, &parent)["lease"]["root"].as_str().unwrap());
        assert_eq!(verdict(&f, &parent), Err("kept:build-attempts"));
        let mut run = Run::new(
            &root,
            fs::symlink_metadata(&root).unwrap().dev(),
            future_cutoff_ns(),
        );
        run.holds = f.state.join("evidence-holds.json");
        run.log = f.state.join("deletions.log");
        run.paths = vec![old.clone()];
        run.hooks.open = Box::new(|_, _timeout| Ok(false));

        let preview = in_fixture_env(&f, || sweep(&run).unwrap());
        assert_eq!(preview.would_remove, vec![old.clone()]);
        run.clean = true;
        let report = in_fixture_env(&f, || sweep(&run).unwrap());
        assert_eq!(report.removed.len(), 1);
        assert!(!old.exists());
        assert!(latest.exists());
        assert!(adjacent_evidence.exists());

        fs::remove_file(registry).unwrap();
        if kind == "build" {
            assert_eq!(verdict(&f, &parent), Ok(()));
        } else {
            assert_eq!(verdict(&f, &parent), Err("kept:protected-bundle-kind"));
        }
    }
}

#[test]
fn unfinished_temp_file_is_kept() {
    let f = fixture("tempfile");
    let output = Command::new("sh")
        .arg("-c")
        .arg(r#"out=$("$0" scratch-temp-file "$@") || exit $?; printf '%s' "$out""#)
        .arg(DISKM)
        .arg(repo())
        .arg("lease-lifecycle")
        .envs(env(&f))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let file = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    let root = PathBuf::from(lease(&f, &file)["lease"]["root"].as_str().unwrap());
    let verdict = in_fixture_env(&f, || check_completed_build(&root, &file));
    let _ = fs::remove_file(&file);
    assert_eq!(verdict, Err("kept:build-not-completed"));
}

fn mutate_lease_record(f: &Fixture, field: &str, delta: u64) {
    let dir = f.state.join("scratch-runs");
    let record = fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|e| e == "json")
                && !p.to_string_lossy().ends_with(".finished.json")
        })
        .expect("saved scratch-runs lease json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let old = json[field].as_u64().unwrap();
    json[field] = serde_json::json!(old + delta);
    fs::write(&record, serde_json::to_vec(&json).unwrap()).unwrap();
}

#[test]
fn old_lease_without_creator_still_finishes() {
    let mut f = fixture("legacy-creator");
    let path = allocate(&mut f, "build", &[]);
    let digest = Sha256::digest(path.as_os_str().as_bytes());
    let file = f.state.join(format!("scratch-runs/{digest:x}.json"));
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("creator").unwrap();
    fs::write(file, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(lease(&f, &path)["lease"].get("creator").is_none());
    assert!(finish(&f, &path, "completed").status.success());
}

fn future_cutoff_ns() -> i64 {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        + std::time::Duration::from_secs(3600);
    i64::try_from(dur.as_nanos()).unwrap()
}

#[test]
fn reboot_dev_shift_allows_lease_finish_and_expired_sweep() {
    let mut f = fixture("dev-shift-exited");
    let run = allocate(&mut f, "build", &[]);
    let root = PathBuf::from(lease(&f, &run)["lease"]["root"].as_str().unwrap());
    mutate_lease_record(&f, "device", 1);

    // scratch-lease and scratch-finish must succeed despite st_dev shift.
    let inspected = lease(&f, &run);
    assert_eq!(inspected["owner_process_state"], "exited");
    let finished = finish(&f, &run, "completed");
    assert!(
        finished.status.success(),
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );

    // scratch-sweep --expired marks the stale run eligible (not deferred:lease-unavailable).
    let dev = fs::symlink_metadata(&root).unwrap().dev();
    let mut sweep_run = Run::new(&root, dev, future_cutoff_ns());
    sweep_run.paths = vec![run.clone()];
    sweep_run.hooks = Hooks {
        open: Box::new(|_, _timeout| Ok(false)),
        ..Hooks::default()
    };
    let report = in_fixture_env(&f, || sweep(&sweep_run).unwrap());
    assert_eq!(
        report.would_remove,
        vec![run.clone()],
        "kept={:?} deferred={:?}",
        report.kept,
        report.deferred
    );
    assert!(report.deferred.is_empty(), "{:?}", report.deferred);
    assert!(report.kept.is_empty(), "{:?}", report.kept);
}

#[test]
fn reboot_dev_shift_protects_live_owner_and_inode_mismatch_still_rejects() {
    let mut f = fixture("dev-shift-live-and-ino");
    let pid = std::process::id().to_string();
    let run = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let root = PathBuf::from(lease(&f, &run)["lease"]["root"].as_str().unwrap());
    mutate_lease_record(&f, "device", 1);

    let dev = fs::symlink_metadata(&root).unwrap().dev();
    let mut sweep_run = Run::new(&root, dev, future_cutoff_ns());
    sweep_run.paths = vec![run.clone()];
    sweep_run.hooks = Hooks {
        open: Box::new(|_, _timeout| Ok(false)),
        ..Hooks::default()
    };
    let report = in_fixture_env(&f, || sweep(&sweep_run).unwrap());
    assert!(report.removed.is_empty());
    assert_eq!(
        report
            .kept
            .get("kept:protected-subtree:kept:live-or-unknown-owner"),
        Some(&1),
        "kept={:?} deferred={:?}",
        report.kept,
        report.deferred
    );

    // Mutating inode must still fail lease verification.
    mutate_lease_record(&f, "inode", 1);
    let err = diskm(&f, &["scratch-lease", run.to_str().unwrap()]);
    assert!(!err.status.success());
    let stderr = String::from_utf8_lossy(&err.stderr);
    assert!(
        stderr.contains("lease does not match the current bundle identity"),
        "{stderr}"
    );
    let report = in_fixture_env(&f, || sweep(&sweep_run).unwrap());
    assert!(report.removed.is_empty());
    assert_eq!(
        report
            .kept
            .get("kept:protected-subtree:deferred:lease-unavailable"),
        Some(&1),
        "deferred={:?} kept={:?}",
        report.deferred,
        report.kept
    );
    assert!(!report.complete());
}
