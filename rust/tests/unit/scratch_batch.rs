use super::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard(&'static str, Option<std::ffi::OsString>);

impl EnvGuard {
    fn set(key: &'static str, value: &Path) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self(key, previous)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        if let Some(value) = &self.1 {
            std::env::set_var(self.0, value);
        } else {
            std::env::remove_var(self.0);
        }
    }
}

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    state: PathBuf,
    _config: EnvGuard,
    _state: EnvGuard,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let base = std::env::var_os("OUTPUT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .canonicalize()
            .unwrap()
            .join(format!(
                "diskm-media-{label}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let root = base.join("scratch");
        let state = base.join("state");
        fs::create_dir_all(root.join("media/review")).unwrap();
        fs::create_dir_all(state.join("worktree_leases")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let config = base.join("config.json");
        fs::write(&config, br#"{"scratch_independent_media_roots":["media"]}"#).unwrap();
        let _config = EnvGuard::set("DISK_MAGICIAN_CONFIG", &config);
        let _state = EnvGuard::set("DISK_MAGICIAN_STATE_DIR", &state);
        Self {
            base,
            root,
            state,
            _config,
            _state,
        }
    }

    fn capture(&self, name: &str) -> PathBuf {
        let path = self.root.join("media/review").join(name);
        fs::write(&path, b"image bytes").unwrap();
        path
    }

    fn run(&self, clean: bool) -> crate::scratch_expired::Run {
        let mut run = crate::scratch_expired::Run::new(
            &self.root,
            fs::metadata(&self.root).unwrap().dev(),
            epoch_ns(SystemTime::now()) - 4 * 3600 * 1_000_000_000,
        );
        run.outputs = true;
        run.clean = clean;
        run.holds = self.state.join("evidence-holds.json");
        run.deadline = std::time::Instant::now() + Duration::from_secs(15);
        run.log = self.state.join("deletions.log");
        run
    }
}

fn epoch_ns(time: SystemTime) -> i64 {
    i64::try_from(time.duration_since(UNIX_EPOCH).unwrap().as_nanos()).unwrap()
}

fn age(path: &Path, hours: u64) {
    std::fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
        .unwrap();
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn check(f: &Fixture, original: &Path, actual: &Path) -> Result<(), &'static str> {
    super::check_media(
        &f.root,
        original,
        actual,
        std::time::Instant::now() + Duration::from_secs(5),
    )
}

fn configure_verified_offload(f: &Fixture, path: &Path) -> EnvGuard {
    use sha2::{Digest, Sha256};
    std::os::unix::fs::symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/unit/private_gcloud.sh"),
        f.base.join("gcloud"),
    )
    .unwrap();
    fs::write(f.base.join("mode"), "ok").unwrap();
    let bucket = "gs://private";
    let audience = crate::run_handoff::audience_hash(
        bucket,
        &json!([{"type":"project","id":"test"}]),
        &[json!({"bindings": []}), json!({"bindings": []})],
    )
    .unwrap();
    fs::write(path, b"test").unwrap();
    age(path, 49);
    let relative = path.strip_prefix(&f.root).unwrap().to_str().unwrap();
    let digest = format!("{:x}", Sha256::digest(b"test"));
    fs::write(
        f.base.join("config.json"),
        json!({
            "scratch_independent_media_roots": ["media"],
            "scratch_private_media_offload": {
                "bucket": "private",
                "prefix": "proof",
                "durable": false,
                "retention_days": 7,
                "audience_sha256": audience,
                "reviewed": {(relative): digest}
            }
        })
        .to_string(),
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![f.base.clone()];
    paths.extend(std::env::split_paths(&path));
    let path = std::env::join_paths(paths).unwrap();
    EnvGuard::set("PATH", Path::new(&path))
}

#[test]
fn registered_media_passes_only_for_independent_supported_files() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("registered");
    let path = f.capture("capture.png");
    assert_eq!(check(&f, &path, &path), Ok(()));

    let txt = f.capture("notes.txt");
    assert_eq!(check(&f, &txt, &txt), Err("kept:independent-media-type"));
    let outside = f.root.join("other/capture.png");
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, b"image bytes").unwrap();
    assert_eq!(
        check(&f, &outside, &outside),
        Err("kept:independent-media-root")
    );
}

#[test]
fn holds_and_repository_markers_keep_media_local() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("holds-repo");
    let path = f.capture("capture.png");
    fs::write(
        f.state.join("evidence-holds.json"),
        json!({path.to_string_lossy().into_owned(): "manual:hold"}).to_string(),
    )
    .unwrap();
    assert_eq!(check(&f, &path, &path), Err("kept:pr-evidence"));

    fs::remove_file(f.state.join("evidence-holds.json")).unwrap();
    fs::write(path.parent().unwrap().join(".git"), b"repository").unwrap();
    assert_eq!(
        check(&f, &path, &path),
        Err("kept:independent-media-repository")
    );
}

#[test]
fn media_lease_and_staged_identity_checks_remain_active() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("lease-stage");
    let path = f.capture("capture.png");
    let parent = path.parent().unwrap();
    let metadata = fs::metadata(parent).unwrap();
    fs::write(
        f.state.join("worktree_leases/covering.json"),
        json!({
            "path": parent,
            "checkout_dev": metadata.dev(),
            "checkout_ino": metadata.ino(),
            "kind": "worktree",
            "owners": [{"pid": std::process::id()}]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(check(&f, &path, &path), Err("kept:live-or-unknown-owner"));

    fs::remove_file(f.state.join("worktree_leases/covering.json")).unwrap();
    let staged = f.root.join(".diskm-remove-test/item");
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    fs::rename(&path, &staged).unwrap();
    assert_eq!(check(&f, &path, &staged), Ok(()));
}

#[test]
fn expired_sweep_requires_verified_archive_for_49h_media_and_keeps_other_holds() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("expiry-policy");
    let old = f.capture("old-49h.png");
    let unproven = f.capture("unproven-5h.png");
    let fresh = f.capture("fresh-1h.png");
    let held = f.capture("held-49h.png");
    age(&old, 49);
    age(&unproven, 5);
    age(&fresh, 1);
    age(&held, 49);
    fs::write(
        f.state.join("evidence-holds.json"),
        json!({held.to_string_lossy().into_owned(): "manual:keep"}).to_string(),
    )
    .unwrap();

    let build_dir = f.root.join("media/review/build");
    fs::create_dir_all(&build_dir).unwrap();
    let build_media = f.capture("build/report.png");
    age(&build_media, 49);
    let metadata = fs::metadata(&build_dir).unwrap();
    fs::write(
        f.state.join("worktree_leases/build.json"),
        json!({
            "path": build_dir,
            "checkout_dev": metadata.dev(),
            "checkout_ino": metadata.ino(),
            "kind": "build",
            "owners": [{"pid": std::process::id()}]
        })
        .to_string(),
    )
    .unwrap();

    let mut run = f.run(false);
    let plan = crate::scratch_expired::plan(&run).unwrap();
    for (path, reason) in [
        (&old, "private-backup-required"),
        (&unproven, "private-backup-required"),
        (&fresh, "fresh"),
        (&held, "pr-evidence"),
        (&build_media, "live-or-unknown-owner"),
    ] {
        assert!(!plan.removals.contains(path), "{path:?} removed");
        assert!(
            plan.kept
                .iter()
                .any(|(kept, why)| kept == path && why.contains(reason)),
            "{path:?}: {:?}",
            plan.kept
        );
    }

    run = f.run(true);
    let plan = crate::scratch_expired::plan(&run).unwrap();
    assert!(plan.removals.contains(&old), "{:?}", plan.kept);
    let report = crate::scratch_expired::apply(&run, &plan).unwrap();
    assert!(report.removed.is_empty(), "{}", report.summary());
    assert!(report
        .deferred
        .iter()
        .any(|(path, reason)| { path == &old && reason.contains("private-backup") }));
    assert!(
        old.exists()
            && unproven.exists()
            && fresh.exists()
            && held.exists()
            && build_media.exists()
    );
}

#[test]
fn verified_old_media_is_archived_before_removal() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("verified-old-media");
    let old = f.capture("old-49h.png");
    let _path = configure_verified_offload(&f, &old);
    let run = f.run(true);
    let plan = crate::scratch_expired::plan(&run).unwrap();
    assert!(plan.removals.contains(&old), "{:?}", plan.kept);
    let report = crate::scratch_expired::apply(&run, &plan).unwrap();
    assert!(report.deferred.is_empty(), "{}", report.summary());
    assert!(report.removed.iter().any(|(path, _)| path == &old));
    assert!(!old.exists());
    let proof = fs::read_dir(&f.state)
        .unwrap()
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().starts_with("media-"))
        .unwrap();
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(proof.path()).unwrap()).unwrap();
    assert!(receipt["object"].as_str().unwrap().ends_with("#42"));
}

#[test]
fn verified_old_media_changed_after_staging_is_restored() {
    let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("verified-stage-restore");
    let path = f.capture("restore-49h.png");
    let _path = configure_verified_offload(&f, &path);
    let mut run = f.run(true);
    run.hooks.after_stage =
        Box::new(|_, staged| fs::write(staged, b"changed after staging").unwrap());
    let plan = crate::scratch_expired::plan(&run).unwrap();
    assert!(plan.removals.contains(&path));
    let report = crate::scratch_expired::apply(&run, &plan).unwrap();
    assert!(path.is_file());
    assert_eq!(fs::read(&path).unwrap(), b"changed after staging");
    assert!(report.removed.is_empty());
    assert!(report.deferred.iter().any(|(candidate, reason)| {
        candidate == &path
            && (reason.contains("changed")
                || reason.contains("media")
                || reason.contains("fresh-content"))
    }));
}
