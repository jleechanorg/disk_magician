use serde_json::Value;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    scratch: PathBuf,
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
            "diskm-routine-{}-{name}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("scratch")).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        let scratch = root.join("scratch");
        fs::create_dir_all(state.join("volumes")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(state.join("volumes"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("config.json"),
            serde_json::json!({"volumes":{"classes":{"scratch":{
                "name":"diskm-scratch","mountpoint":scratch,"quota_gb":1
            }}}})
            .to_string(),
        )
        .unwrap();
        fs::write(
            state.join("volumes/registry.json"),
            serde_json::json!({"schema_version":1,"volumes":{"scratch":{
                "state":"active","mountpoint":scratch,"quota_bytes":1073741824,
                "class":"scratch","name":"diskm-scratch"
            }}})
            .to_string(),
        )
        .unwrap();
        Self {
            root,
            home,
            state,
            scratch,
        }
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(DISKM);
        c.args(args)
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_CONFIG", self.root.join("config.json"))
            .env(
                "DISK_MAGICIAN_DELETION_LOG",
                self.root.join("deletions.log"),
            )
            .env("DISKM_MAINTENANCE_OFFLINE", "1")
            .env("DISKM_MAINTENANCE_NO_AGENT", "1")
            .env_remove("DISKM_HOST_OPERATIONS");
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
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
            "bad json {e}: out={} err={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn age_tree(dir: &Path, secs_old: u64) {
    let when = SystemTime::now() - Duration::from_secs(secs_old);
    let mut stack = vec![dir.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(p) = stack.pop() {
        paths.push(p.clone());
        if let Ok(entries) = fs::read_dir(&p) {
            for e in entries.flatten() {
                stack.push(e.path());
            }
        }
    }
    for p in paths.into_iter().rev() {
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            fs::File::open(&p).unwrap().set_modified(when).unwrap();
        } else if let Ok(f) = fs::File::open(&p) {
            let _ = f.set_modified(when);
        }
    }
}

#[test]
fn maintenance_slice_is_bounded_to_128_entries_and_checkpoints_rotation() {
    let fx = Fixture::new("slice");
    let root = fx.scratch.join("mroot");
    fs::create_dir_all(&root).unwrap();
    for i in 0..257 {
        fs::write(root.join(format!("s{i:04}")), b"x").unwrap();
    }
    let unit = root.join("zz-old-build");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("artifact.bin"), vec![b'a'; 32 * 1024]).unwrap();
    age_tree(&unit, 49 * 3600);
    // Three triggers across fresh process restarts. Each slice is bounded to
    // 128 top-level entries, so the 258 top-level entries require at least
    // three triggers.
    let mut positions = Vec::new();
    for trigger in 0..2 {
        let out = fx.run(&[
            "maintenance",
            "--trigger",
            &format!("t{trigger}"),
            "--max-idle-percent",
            "5",
            "--roots",
            root.to_str().unwrap(),
        ]);
        let v = json(&out);
        assert_eq!(v["workers"], 1, "{v}");
        assert_eq!(v["provider_calls"], 0, "{v}");
        assert_eq!(v["low_priority"], true, "{v}");
        positions.push(v["frontier"]["entries_scanned"].as_u64().unwrap());
        assert_eq!(v["ephemeral_deferred"], true, "{v}");
    }
    assert_eq!(
        positions,
        vec![128, 256],
        "bounded slices must persist exact positions"
    );
    let final_out = fx.run(&[
        "maintenance",
        "--trigger",
        "t2",
        "--max-idle-percent",
        "5",
        "--roots",
        root.to_str().unwrap(),
    ]);
    let v = json(&final_out);
    assert_eq!(v["result"], "completed", "{v}");
    assert_eq!(v["frontier"]["entries_scanned"], 258, "{v}");
    // Without a verified platform write barrier the old unit is journaled
    // retired_pending; zero removal credit, no deletion log, unit intact.
    assert_eq!(v["removed_units"], 0, "{v}");
    assert_eq!(v["retired_pending_units"], 1, "{v}");
    assert!(v["capability_gap"].as_str().is_some(), "{v}");
    assert!(
        unit.exists(),
        "no physical purge without demonstrable protection"
    );
    let log = fs::read_to_string(fx.root.join("deletions.log")).unwrap_or_default();
    assert!(
        !log.contains("maintenance_remove"),
        "no removal log without commit: {log}"
    );
    let checkpoint = fx.state.join("maintenance/checkpoint.json");
    assert!(checkpoint.is_file(), "checkpoint must persist");
    let c: Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
    assert_eq!(c["generation"], 1);
}
