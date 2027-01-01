use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct Fx {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    scratch: PathBuf,
    log: PathBuf,
}
impl Fx {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("OUTPUT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("diskm-test"));
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!("rec-{name}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("scratch/unit")).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        let scratch = root.join("scratch");
        let log = root.join("deletions.log");
        fs::create_dir_all(state.join("volumes")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(state.join("volumes"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("config.json"),
            serde_json::json!({"volumes":{"classes":{"scratch":{
            "name":"diskm-scratch","mountpoint":scratch,"quota_gb":1}}}})
            .to_string(),
        )
        .unwrap();
        fs::write(
            state.join("volumes/registry.json"),
            serde_json::json!({
            "schema_version":1,"volumes":{"scratch":{"state":"active","mountpoint":scratch,
            "quota_bytes":1073741824,"class":"scratch","name":"diskm-scratch"}}})
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(
            state.join("volumes/registry.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        Self {
            root,
            home,
            state,
            scratch,
            log,
        }
    }
    fn cmd(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args(args)
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_CONFIG", self.root.join("config.json"))
            .env("DISK_MAGICIAN_DELETION_LOG", &self.log)
            .output()
            .unwrap()
    }
    fn cleanup(&self, extra: &[&str]) -> std::process::Output {
        let mut a = vec!["cleanup", "--root", self.scratch.to_str().unwrap()];
        a.extend_from_slice(extra);
        self.cmd(&a)
    }
}
impl Drop for Fx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn report(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "bad report {e}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}
fn age(path: &Path, secs: u64) {
    let t = SystemTime::now() - std::time::Duration::from_secs(secs);
    let st = std::fs::FileTimes::new().set_accessed(t).set_modified(t);
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(st)
        .unwrap();
}
#[test]
fn fresh_unit_is_held_without_deletion_or_log() {
    let fx = Fx::new("fresh");
    fs::write(fx.scratch.join("unit/data"), "young").unwrap();
    let out = fx.cleanup(&[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = report(&out);
    assert_eq!(r["retired"].as_array().unwrap().len(), 0);
    assert!(fx.scratch.join("unit/data").exists());
    assert!(!fx.log.exists());
    assert_eq!(r["credited_bytes"], 0);
}

#[test]
fn old_build_is_staged_removed_and_logged_once() {
    let fx = Fx::new("old");
    let unit = fx.scratch.join("unit");
    fs::write(unit.join("data"), "old build").unwrap();
    age(&unit.join("data"), 49 * 3600);
    let out = fx.cleanup(&[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = report(&out);
    assert_eq!(r["retired"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["credited_bytes"], 0);
    assert!(!unit.exists(), "unit moved out of live path");
    assert!(fx.scratch.join(".diskm-retired").exists());
    let logged = fs::read_to_string(&fx.log).unwrap();
    assert_eq!(logged.lines().count(), 1);
    assert!(logged.contains(unit.to_str().unwrap()));
    let second = fx.cleanup(&[]);
    assert_eq!(second.status.code(), Some(0));
    assert_eq!(report(&second)["retired"].as_array().unwrap().len(), 0);
    assert_eq!(fs::read_to_string(&fx.log).unwrap().lines().count(), 1);
}

#[test]
fn two_to_48_hours_requires_matching_backup_manifest() {
    let fx = Fx::new("backup");
    let unit = fx.scratch.join("unit");
    fs::write(unit.join("data"), "backup me").unwrap();
    age(&unit.join("data"), 10 * 3600);
    let out = fx.cleanup(&[]);
    assert_eq!(report(&out)["retired"].as_array().unwrap().len(), 0);
    assert!(unit.exists());
    let manifest = fx.root.join("backup.json");
    fs::write(
        &manifest,
        serde_json::json!({"schema_version":1,"entries":{}}).to_string(),
    )
    .unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    let out = fx.cleanup(&["--manifest", manifest.to_str().unwrap()]);
    assert_eq!(report(&out)["retired"].as_array().unwrap().len(), 0);
    assert!(unit.exists());
}

#[test]
fn protected_and_mixed_units_are_held() {
    let fx = Fx::new("mixed");
    let unit = fx.scratch.join("unit");
    fs::write(unit.join("data"), "git data").unwrap();
    fs::create_dir_all(unit.join(".git")).unwrap();
    age(&unit.join("data"), 9 * 3600);
    let out = fx.cleanup(&[]);
    assert_eq!(report(&out)["retired"].as_array().unwrap().len(), 0);
    assert!(unit.exists());
}

#[test]
fn old_unknown_units_and_protected_descendants_remain_live() {
    let fx = Fx::new("unknown");
    for name in [
        "unknown",
        "nested/data.db",
        "nested/.git/config",
        "nested/KEEP",
    ] {
        let file = fx.scratch.join("unit").join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "do not move").unwrap();
        age(&file, 50 * 3600);
        let out = fx.cleanup(&[]);
        assert!(file.exists(), "{file:?}: {out:?}");
        assert!(report(&out)["retired"].as_array().unwrap().is_empty());
        assert!(!fx.log.exists());
    }
}

#[test]
fn slices_cover_all_units_once_and_a_new_cycle_observes_changes() {
    let fx = Fx::new("slices");
    for i in 1..300 {
        fs::create_dir(fx.scratch.join(format!("item-{i}"))).unwrap();
    }
    let mut seen = std::collections::HashSet::new();
    for expected in [128, 128, 44] {
        let out = fx.cleanup(&["--max-entries", "128"]);
        let r = report(&out);
        assert_eq!(r["entries_this_slice"], expected);
        assert_eq!(out.status.code(), Some(if expected == 44 { 0 } else { 75 }));
        for path in r["held"].as_array().unwrap() {
            assert!(seen.insert(path.clone()), "{path} repeated");
        }
    }
    assert_eq!(seen.len(), 300);
    fs::create_dir(fx.scratch.join("another")).unwrap();
    assert_eq!(report(&fx.cleanup(&[]))["entries_total"], 301);
}
