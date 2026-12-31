use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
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
        let root = base.join(format!("maint-{}-{name}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("home")).unwrap();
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
fn old(path: &Path, hours: u64) {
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
fn bounded_slices_resume_positions_for_1_129_and_300_entries_without_fake_counts() {
    for count in [1usize, 129, 300] {
        let fx = Fixture::new(&format!("count{count}"));
        let root = fx.root.join("root");
        fs::create_dir_all(&root).unwrap();
        for i in 0..count {
            fs::write(root.join(format!("e{i:04}")), "x").unwrap();
        }
        let mut last = 0u64;
        let slices = count.div_ceil(128);
        for s in 0..slices {
            let out = fx.run(&[
                "maintenance",
                "--roots",
                root.to_str().unwrap(),
                "--slice",
                &s.to_string(),
            ]);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let v = json(&out);
            let seen = v["frontier"]["entries_scanned"].as_u64().unwrap();
            assert!(
                seen <= ((s as u64 + 1) * 128).min(count as u64),
                "count={count} slice={s} seen={seen}"
            );
            last = seen;
            assert_eq!(v["workers"], 1);
            assert_eq!(v["provider_calls"], 0);
            if s + 1 < slices {
                assert_eq!(v["result"], "partial", "{v}");
            }
        }
        assert_eq!(last, count as u64, "must count exact real entries only");
    }
}

#[test]
fn real_bytes_read_and_digest_offset_resume_across_restart() {
    let fx = Fixture::new("bytes");
    let root = fx.root.join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("large.bin"), vec![b'z'; 20 * 1024 * 1024]).unwrap();
    let out = fx.run(&[
        "maintenance",
        "--roots",
        root.to_str().unwrap(),
        "--slice",
        "0",
    ]);
    let v = json(&out);
    let read = v["bytes_read"].as_u64().unwrap();
    let offset = v["frontier"]["file_offset"].as_u64().unwrap();
    assert!(read > 0 && read <= 16 * 1024 * 1024, "{v}");
    assert_eq!(read, offset, "offset must track actual bytes read: {v}");
    assert_eq!(v["frontier"]["digest_prefix"].as_str().unwrap().len(), 64);
    let out = fx.run(&[
        "maintenance",
        "--roots",
        root.to_str().unwrap(),
        "--slice",
        "1",
    ]);
    let v2 = json(&out);
    assert!(
        v2["frontier"]["file_offset"].as_u64().unwrap() >= offset,
        "{v} -> {v2}"
    );
}

#[test]
fn known_old_disposable_build_is_retired_only_with_zero_credit_without_barrier_and_young_kept() {
    let fx = Fixture::new("units");
    let root = fx.root.join("root");
    fs::create_dir_all(&root).unwrap();
    let old_build = root.join("build-old");
    fs::create_dir_all(&old_build).unwrap();
    fs::write(old_build.join("artifact"), vec![b'a'; 8192]).unwrap();
    old(&old_build, 49);
    let young = root.join("build-young");
    fs::create_dir_all(&young).unwrap();
    fs::write(young.join("artifact"), "x").unwrap();
    let out = fx.run(&[
        "maintenance",
        "--roots",
        root.to_str().unwrap(),
        "--slice",
        "0",
    ]);
    let v = json(&out);
    // Without a verified platform commit barrier the old unit must remain with
    // explicit pending record and zero credited removal; fresh unit untouched.
    assert_eq!(v["removed_units"], 0, "{v}");
    assert!(v["retired_pending_units"].as_u64().unwrap() >= 1, "{v}");
    assert!(old_build.exists() && young.exists());
    let journal = fx.state.join("transactions");
    assert!(journal.is_dir(), "durable transaction journal required");
}
