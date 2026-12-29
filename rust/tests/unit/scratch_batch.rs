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

#[test]
fn registered_media_passes_only_for_independent_supported_files() {
    let _env = TEST_ENV_LOCK.lock().unwrap();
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
    let _env = TEST_ENV_LOCK.lock().unwrap();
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
    let _env = TEST_ENV_LOCK.lock().unwrap();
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
    fs::write(&staged, b"image bytes").unwrap();
    assert_eq!(check(&f, &path, &staged), Ok(()));
}
