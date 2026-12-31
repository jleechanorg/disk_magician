use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
            .unwrap_or_else(|| std::env::temp_dir().join("diskm-test"));
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!("rec-{}-{name}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("home")).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        fs::create_dir_all(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, home, state }
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(DISKM)
            .args(args)
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env(
                "DISK_MAGICIAN_DELETION_LOG",
                self.root.join("deletions.log"),
            )
            .env_remove("DISKM_HOST_OPERATIONS")
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "bad json {e}: {}/{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}
fn age(path: &std::path::Path, hours: u64) {
    let when = SystemTime::now() - Duration::from_secs(hours * 3600);
    let mut stack = vec![path.to_path_buf()];
    let mut all = Vec::new();
    while let Some(p) = stack.pop() {
        if let Ok(rd) = fs::read_dir(&p) {
            for e in rd.flatten() {
                stack.push(e.path());
            }
        }
        all.push(p);
    }
    for p in all.into_iter().rev() {
        if let Ok(f) = fs::File::open(&p) {
            let _ = f.set_modified(when);
        }
    }
}

#[test]
fn four_hour_floor_whole_unit_and_verified_backup_required_through_48h() {
    let fx = Fixture::new("age");
    let young = fx.root.join("young");
    fs::create_dir_all(&young).unwrap();
    fs::write(young.join("f"), "x").unwrap();
    age(&young, 3);
    let mid = fx.root.join("mid");
    fs::create_dir_all(&mid).unwrap();
    fs::write(mid.join("f"), "x").unwrap();
    age(&mid, 5);
    let old = fx.root.join("old");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("f"), "x").unwrap();
    age(&old, 49);
    let out = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--path",
        young.to_str().unwrap(),
        "--path",
        mid.to_str().unwrap(),
        "--path",
        old.to_str().unwrap(),
    ]);
    let v = json(&out);
    let units = v["units"].as_array().unwrap();
    let find = |p: &std::path::Path| {
        units
            .iter()
            .find(|u| u["path"] == p.to_string_lossy().as_ref())
            .unwrap()
    };
    assert_eq!(find(&young)["verdict"], "too_young");
    assert_eq!(find(&mid)["verdict"], "backup_required");
    // Old eligible unit still preserved when platform write barrier unavailable; zero credit.
    let old_u = find(&old);
    assert_eq!(old_u["verdict"], "held", "{old_u}");
    assert!(old_u["reason"]
        .as_str()
        .unwrap()
        .contains("protected_commit_interval_unavailable"));
    assert!(old.exists() && mid.exists() && young.exists());
    assert!(!fx.root.join("deletions.log").exists());
}

#[test]
fn forged_env_and_fake_recovery_manifest_cannot_authorize_removal() {
    let fx = Fixture::new("forged");
    let unit = fx.root.join("unit");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("data.bin"), "abc").unwrap();
    age(&unit, 5);
    // Nonexistent manifest path is rejected as invalid proof, never eligible.
    let out = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--clean",
        "--verified-handoff",
        "/nonexistent/manifest.json",
        "--path",
        unit.to_str().unwrap(),
    ]);
    let v = json(&out);
    assert_eq!(v["units"][0]["verdict"], "backup_required", "{v}");
    let out = Command::new(DISKM)
        .args([
            "scratch-sweep",
            "--expired",
            "--clean",
            "--path",
            unit.to_str().unwrap(),
        ])
        .env("HOME", &fx.home)
        .env("DISK_MAGICIAN_STATE_DIR", &fx.state)
        .env("DISKM_DELETION_APPROVED", "DELETION APPROVED")
        .env("DISKM_SESSION_ARCHIVE_VERIFIED", "1")
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(
        v["units"][0]["verdict"], "backup_required",
        "env cannot authorize: {v}"
    );
    assert!(unit.exists());
    assert!(!fx.root.join("deletions.log").exists());
}

#[test]
fn protected_paths_and_repos_stay_held_and_incomplete_units_are_not_removed() {
    let fx = Fixture::new("protect");
    let db = fx.root.join("state.sqlite");
    fs::write(&db, "db").unwrap();
    age(&db, 50);
    let repo = fx.root.join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join("src"), "code").unwrap();
    age(&repo, 50);
    let out = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--path",
        db.to_str().unwrap(),
        "--path",
        repo.to_str().unwrap(),
    ]);
    let v = json(&out);
    let units = v["units"].as_array().unwrap();
    assert_eq!(
        units
            .iter()
            .find(|u| u["path"] == db.to_string_lossy().as_ref())
            .unwrap()["verdict"],
        "held"
    );
    assert_eq!(
        units
            .iter()
            .find(|u| u["path"] == repo.to_string_lossy().as_ref())
            .unwrap()["verdict"],
        "held"
    );
    assert!(db.exists() && repo.exists());
}
