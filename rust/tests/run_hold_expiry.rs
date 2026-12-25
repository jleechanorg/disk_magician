//! A `diskm run` evidence hold ends once its run is archived and verified.

use diskm_shadow::run_handoff;
use diskm_shadow::run_hold::{self, Expiry};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Both the state directory and PATH are process-wide.
static ENV: Mutex<()> = Mutex::new(());

struct Fixture {
    base: PathBuf,
    scratch: PathBuf,
    state: PathBuf,
    _env: MutexGuard<'static, ()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn fixture(name: &str) -> Fixture {
    let env = ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let base = std::env::temp_dir().join(format!("diskm-hold-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("scratch/runs")).unwrap();
    fs::create_dir_all(base.join("state/scratch-runs")).unwrap();
    let base = base.canonicalize().unwrap();
    let state = base.join("state");
    for dir in [&state, &state.join("scratch-runs")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &state);
    Fixture {
        scratch: base.join("scratch"),
        state,
        base,
        _env: env,
    }
}

fn exited_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

impl Fixture {
    /// A leased evidence run holding one file.
    fn run(&self, id: &str, owner: u32) -> PathBuf {
        let run = self.scratch.join("runs/20261222/repo").join(id);
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("server.log"), "evidence\n").unwrap();
        let info = fs::metadata(&run).unwrap();
        let lease = json!({
            "schema_version": 1, "bundle_id": id, "kind": "evidence",
            "filepath": run, "root": self.scratch, "repository": "/repo",
            "owner": {"pid": owner, "uid": info.uid(), "host_boot_id": null,
                "started": "then", "command": "diskm"},
            "created_epoch_nanos": 1, "device": info.dev(), "inode": info.ino(),
            "filesystem_created_epoch_nanos": null,
            "filesystem_modified_epoch_nanos": null,
            "filesystem_times_observed_epoch_nanos": 1,
        });
        let digest = Sha256::digest(run.as_os_str().as_bytes());
        let record = self.state.join(format!("scratch-runs/{digest:x}.json"));
        fs::write(record, lease.to_string()).unwrap();
        run
    }

    fn hold(&self, entries: &[(&Path, &str)]) {
        let holds: serde_json::Map<String, Value> = entries
            .iter()
            .map(|(path, value)| (path.to_str().unwrap().into(), json!(value)))
            .collect();
        fs::write(
            self.state.join("evidence-holds.json"),
            Value::Object(holds).to_string(),
        )
        .unwrap();
    }

    fn held(&self, path: &Path) -> bool {
        let text = fs::read(self.state.join("evidence-holds.json")).unwrap();
        let holds: Value = serde_json::from_slice(&text).unwrap();
        holds.get(path.to_str().unwrap()).is_some()
    }

    fn expire(&self, cutoff: i64, active: &[&Path], archive: run_hold::Archiver) -> Value {
        run_hold::expire(&Expiry {
            scratch: &self.scratch,
            active: &active
                .iter()
                .map(|p| p.to_path_buf())
                .collect::<BTreeSet<_>>(),
            cutoff,
            deadline: Instant::now() + Duration::from_secs(60),
            archive,
        })
        .unwrap()
    }
}

fn stored(_: &Path, relative: &Path) -> io::Result<Value> {
    Ok(json!(relative))
}

fn never(path: &Path, _: &Path) -> io::Result<Value> {
    panic!("must not archive {}", path.display())
}

#[test]
fn an_idle_run_with_an_exited_owner_is_archived_then_released() {
    let f = fixture("idle");
    let run = f.run("critic-1", exited_pid());
    let manual = f.run("owner-hold", exited_pid());
    f.hold(&[(&run, "diskm-run:run-1"), (&manual, "manual:owner")]);
    let report = f.expire(i64::MAX, &[], &stored);
    assert_eq!(
        report["released"][0]["archive"], "runs/20261222/repo/critic-1",
        "{report}"
    );
    assert!(!f.held(&run));
    assert!(f.held(&manual), "manual holds never expire");
    assert!(run.is_dir(), "expiry releases the hold and deletes nothing");
}

#[test]
fn a_failed_archive_or_a_changed_run_keeps_the_hold() {
    let f = fixture("failed");
    let run = f.run("critic-2", exited_pid());
    f.hold(&[(&run, "diskm-run:run-2")]);
    let report = f.expire(i64::MAX, &[], &|_, _| Err(io::Error::other("offline")));
    assert_eq!(report["kept"][0]["reason"], "archive_failed", "{report}");
    assert!(f.held(&run));
    let report = f.expire(i64::MAX, &[], &|path, _| {
        fs::write(path.join("late.log"), "late")?;
        Ok(json!("stored"))
    });
    assert_eq!(report["kept"][0]["reason"], "changed_during_archive");
    assert!(f.held(&run));
}

#[test]
fn fresh_live_and_pull_request_runs_stay_held() {
    let f = fixture("protected");
    let run = f.run("critic-3", exited_pid());
    f.hold(&[(&run, "diskm-run:run-3")]);
    assert_eq!(f.expire(0, &[], &never)["kept"][0]["reason"], "fresh");
    let report = f.expire(i64::MAX, &[&run], &never);
    assert_eq!(report["kept"][0]["reason"], "active_pr");
    assert!(f.held(&run));
    fs::remove_dir_all(&run).unwrap();
    f.expire(i64::MAX, &[], &never);
    assert!(!f.held(&run), "a hold on a missing run is dropped");
}

/// A `gcloud` stand-in that stores the upload and describes what it stored.
fn fake_gcloud(f: &Fixture, access: &str) {
    let bin = f.base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let store = f.base.join("object").display().to_string();
    let script = format!(
        r#"#!/bin/sh
case "$2" in
  buckets) echo '{{"public_access_prevention":"{access}"}}' ;;
  cp) cat > '{store}' ;;
  objects) printf '{{"size":%s,"md5_hash":"%s","generation":"7"}}' \
    "$(wc -c < '{store}' | tr -d ' ')" "$(openssl dgst -md5 -binary '{store}' | openssl base64)" ;;
esac
"#
    );
    fs::write(bin.join("gcloud"), script).unwrap();
    fs::set_permissions(bin.join("gcloud"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));
}

#[test]
fn archive_stores_the_whole_run_and_refuses_a_public_bucket() {
    let f = fixture("archive");
    let run = f.run("critic-4", exited_pid());
    let relative = Path::new("runs/20261222/repo/critic-4");
    fake_gcloud(&f, "inherited");
    let error = run_handoff::archive(&run, relative, "gs://public/x").unwrap_err();
    assert!(error.to_string().contains("public access"), "{error}");
    assert!(!f.base.join("object").exists(), "nothing was uploaded");
    fake_gcloud(&f, "enforced");
    let receipt = run_handoff::archive(&run, relative, "gs://private/x/").unwrap();
    assert_eq!(
        receipt["uri"],
        "gs://private/x/runs/20261222/repo/critic-4.tar.gz"
    );
    let restored = f.base.join("restored");
    fs::create_dir(&restored).unwrap();
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(f.base.join("object"))
        .arg("-C")
        .arg(&restored)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(restored.join("critic-4/server.log")).unwrap(),
        "evidence\n"
    );
}
