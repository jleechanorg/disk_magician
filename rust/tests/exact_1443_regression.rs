//! DISK-EXACT-1443: real CLI on the hosted mounted disposable fixture only.
#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    scratch: PathBuf,
    log: PathBuf,
}

fn private_dir(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn private_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn identity(path: &Path) -> Value {
    let m = fs::symlink_metadata(path).unwrap();
    json!([m.dev(), m.ino()])
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn member(path: &Path) -> Value {
    let m = fs::symlink_metadata(path).unwrap();
    assert!(m.is_file());
    json!({
        "type": "file", "mode": m.mode(),
        "stat": [m.dev(), m.ino(), m.len(), m.mtime() as u64],
        "link": null, "sha256": digest(&fs::read(path).unwrap())
    })
}

fn age(path: &Path, hours: u64) {
    let t = SystemTime::now() - Duration::from_secs(hours * 3600);
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(t).set_modified(t))
        .unwrap();
}

#[cfg(target_os = "linux")]
fn seal(path: &Path) {
    assert!(
        Command::new("fsverity")
            .arg("enable")
            .arg(path)
            .status()
            .unwrap()
            .success(),
        "fs-verity fixture failed"
    );
}

impl Fixture {
    fn new(name: &str) -> Self {
        // Refuse an ordinary local checkout or live Scratch. The hosted workflow
        // supplies a fresh ext4 loop/APFS image and a separate mount boundary.
        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        let runner = PathBuf::from(std::env::var_os("RUNNER_TEMP").expect("hosted fixture only"))
            .canonicalize()
            .unwrap();
        let volume = PathBuf::from(std::env::var_os("OUTPUT_ROOT").expect("mounted fixture only"))
            .canonicalize()
            .unwrap();
        let image = PathBuf::from(
            std::env::var_os("TEST_BACKING_IMAGE").expect("disposable image required"),
        )
        .canonicalize()
        .unwrap();
        assert!(volume.starts_with(&runner) && image.starts_with(&runner));
        assert!(volume != runner && image.is_file());
        assert_ne!(
            volume.metadata().unwrap().dev(),
            volume.parent().unwrap().metadata().unwrap().dev(),
            "fixture needs a real mount boundary"
        );
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = volume.join(format!("exact-{name}-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        let scratch_mount = root.join("scratch");
        let scratch = scratch_mount.join("runs-v2");
        let log = root.join("deletions.log");
        for dir in [
            &home,
            &state,
            &state.join("volumes"),
            &state.join("builds"),
            &scratch,
        ] {
            private_dir(dir);
        }
        private_json(
            &root.join("config.json"),
            &json!({"volumes":{"classes":{"scratch":{
                "name":"diskm-scratch","mountpoint":scratch_mount,"quota_gb":1
            }}}}),
        );
        private_json(
            &state.join("volumes/registry.json"),
            &json!({"schema_version":1,"volumes":{"scratch":{
                "state":"active","mountpoint":scratch_mount,
                "volume_root":volume,"image_path":image,"quota_bytes":1073741824,
                "class":"scratch","name":"diskm-scratch"
            }}}),
        );
        let client = root.join("gcloud");
        fs::write(
            &client,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$HOME/requests"
exit 19
"#,
        )
        .unwrap();
        fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            home,
            state,
            scratch,
            log,
        }
    }

    fn unit(&self, id: &str) -> PathBuf {
        let path = self.scratch.join(id);
        private_dir(&path);
        path
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskm"));
        cmd.args(["cleanup", "--root"])
            .arg(&self.scratch)
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_CONFIG", self.root.join("config.json"))
            .env("DISK_MAGICIAN_DELETION_LOG", &self.log)
            .env("PATH", format!("{}:/usr/bin:/bin", self.root.display()));
        cmd
    }

    fn sweep(&self, extra: &[&str]) -> (Output, Value) {
        let out = self.command().args(extra).output().unwrap();
        let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "bad report {e}: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out, report)
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn manifest(&self, entries: Value) -> PathBuf {
        let path = self.root.join("manifest.json");
        private_json(
            &path,
            &json!({"schema":"exact-directory-v1","entries":entries}),
        );
        path
    }

    fn pending(&self) -> PathBuf {
        self.state.join("cleanup/pending.json")
    }
}

fn put(unit: &Path, name: &str, bytes: &[u8], hours: u64) -> PathBuf {
    let file = unit.join(name);
    fs::write(&file, bytes).unwrap();
    age(&file, hours);
    file
}

fn assert_held(report: &Value, unit: &Path) {
    let retired = report["retired"].as_array().unwrap();
    assert!(
        !retired.iter().any(|row| row["unit"] == json!(unit)),
        "unexpected retirement: {report}"
    );
    assert!(
        report["held"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| *path == json!(unit)),
        "missing refusal: {report}"
    );
    assert!(
        report["reasons"][unit.to_str().unwrap()].is_string(),
        "missing refusal reason: {report}"
    );
}

fn assert_retired(report: &Value, unit: &Path) {
    let rows = report["retired"].as_array().unwrap();
    assert_eq!(
        rows.iter().filter(|row| row["unit"] == json!(unit)).count(),
        1,
        "{report}"
    );
    assert!(!unit.exists());
}

#[cfg(target_os = "linux")]
fn offline_storage(fx: &Fixture) {
    private_dir(&fx.home.join("objects"));
    let client = fx.root.join("gcloud");
    fs::write(
        &client,
        r##"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$HOME/requests"
bucket=gs://private-ci-fixture
object() {
    case "$1" in "$bucket"/diskm/*) rel="${1#"$bucket/diskm/"}" ;; *) exit 19 ;; esac
    case "$rel" in *..*|/*|'') exit 19 ;; esac
    printf '%s/objects/%s' "$HOME" "$rel"
}
case "$*" in
  "storage buckets describe $bucket --raw --format=json")
    printf '{"iamConfiguration":{"uniformBucketLevelAccess":{"enabled":true},"publicAccessPrevention":"enforced"},"retentionPolicy":{"isLocked":true,"retentionPeriod":"604800"}}' ;;
  "storage objects describe $bucket/diskm/"*" --raw --format=json")
    obj=$(object "$4")
    test -f "$obj"
    printf '{"generation":"1234","size":"%s"}' "$(wc -c < "$obj")" ;;
  "storage cat $bucket/diskm/"*"#1234")
    obj=$(object "${3%#1234}")
    if test -f "$HOME/late-target" && test ! -f "$HOME/late-done"; then
      target=$(cat "$HOME/late-target")
      root=$(dirname "$HOME")
      case "$target" in "$root"/scratch/runs-v2/*) ;; *) exit 19 ;; esac
      printf late > "$target/late-member"
      printf done > "$HOME/late-done"
    fi
    cat "$obj" ;;
  *) echo "unexpected or unpinned fixture request" >&2; exit 19 ;;
esac
"##,
    )
    .unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
}

fn exact_fixture(fx: &Fixture, id: &str, hours: u64, sealed: bool) -> (PathBuf, Value) {
    let unit = fx.unit(id);
    let remote = fx.home.join("objects").join(id);
    private_dir(&remote);
    let mut parts = Vec::new();

    for (index, (name, byte)) in [("artifact", 11), ("second", 27)].into_iter().enumerate() {
        let bytes = vec![byte; 2 << 20];
        let path = put(&unit, name, &bytes, hours);
        #[cfg(target_os = "linux")]
        if sealed {
            seal(&path);
            age(&path, hours);
        }
        #[cfg(not(target_os = "linux"))]
        assert!(!sealed);
        let object = format!("part-{index}");
        fs::write(remote.join(&object), &bytes).unwrap();
        let mut members = serde_json::Map::new();
        members.insert(name.to_string(), member(&path));
        parts.push(json!({
            "source": unit,
            "proof": {
                "uri": format!("gs://private-ci-fixture/diskm/{id}/{object}#1234"),
                "size": bytes.len(),
                "sha256": digest(&bytes),
                "members": [name]
            },
            "members": members
        }));
    }
    age(&unit, hours);
    let entry = json!({
        "source": unit,
        "identity": identity(&unit),
        "min_age_secs": 14400,
        "parts": parts
    });
    (unit, entry)
}

#[cfg(target_os = "linux")]
fn run_manifest(fx: &Fixture, entries: Value) -> (Output, Value) {
    let manifest = fx.manifest(entries);
    fx.sweep(&["--manifest", manifest.to_str().unwrap()])
}

#[cfg(target_os = "linux")]
#[test]
fn exact_multipart_verified_fixture_retires_only_its_unit() {
    let fx = Fixture::new("positive");
    offline_storage(&fx);
    let (unit, entry) = exact_fixture(&fx, "exact", 10, true);
    let kept = fx.unit("unclaimed");
    let keep_file = put(&kept, "artifact", b"keep", 49);
    let (out, report) = run_manifest(&fx, json!({"exact":entry}));
    assert!(out.status.success(), "{out:?}");
    assert_retired(&report, &unit);
    assert_eq!(report["physical_deletion"], true);
    assert_eq!(fs::read(&keep_file).unwrap(), b"keep");
    assert_eq!(
        fs::read(fx.home.join("objects/exact/part-0")).unwrap(),
        vec![11; 2 << 20]
    );
    assert_eq!(
        fs::read(fx.home.join("objects/exact/part-1")).unwrap(),
        vec![27; 2 << 20]
    );
    assert_eq!(fx.log().lines().count(), 1);
    assert!(fx.log().contains(unit.to_str().unwrap()));
    let row = &report["retired"][0];
    assert_eq!(
        row["recovery"],
        json!([entry["parts"][0]["proof"], entry["parts"][1]["proof"]])
    );
    assert!(row["after"].as_u64().unwrap() > row["before"].as_u64().unwrap());
    let log = fx.log();
    let (out, second) = run_manifest(&fx, json!({"exact":entry}));
    assert!(out.status.success());
    assert_eq!(second["physical_deletion"], false);
    assert_eq!(fx.log(), log);
    assert_eq!(fs::read(keep_file).unwrap(), b"keep");
    let requests = fs::read_to_string(fx.home.join("requests")).unwrap_or_default();
    assert!(
        requests.contains("storage cat gs://private-ci-fixture/diskm/exact/part-0#1234")
            && requests.contains("storage cat gs://private-ci-fixture/diskm/exact/part-1#1234"),
        "retirement must check each pinned generation's bytes, not just receipt shape: {requests}"
    );
}

#[cfg(target_os = "linux")]
fn membership_refusal(change: &str) {
    let fx = Fixture::new(change);
    offline_storage(&fx);
    let (bad, bad_entry) = exact_fixture(&fx, "changed", 49, true);
    let (good, good_entry) = exact_fixture(&fx, "control", 49, true);
    let artifact = bad.join("artifact");
    let second = bad.join("second");
    let original = fs::read(&artifact).unwrap();
    let second_bytes = fs::read(&second).unwrap();
    let mut detached = None;

    match change {
        "missing" => fs::remove_file(&second).unwrap(),
        "extra" => {
            let p = put(&bad, "extra", b"unexpected", 49);
            seal(&p);
            age(&p, 49);
        }
        "changed" => {
            let p = fx.root.join("original-member");
            fs::rename(&second, &p).unwrap();
            detached = Some(p);
            let p = put(&bad, "second", b"replacement", 49);
            seal(&p);
            age(&p, 49);
        }
        _ => unreachable!(),
    }
    age(&bad, 49);

    let (out, report) = run_manifest(&fx, json!({"changed":bad_entry,"control":good_entry}));
    assert!(out.status.success(), "{out:?}");
    // The exact valid sibling prevents global refusal from passing.
    assert_retired(&report, &good);
    assert_held(&report, &bad);
    assert_eq!(fs::read(&artifact).unwrap(), original);
    match change {
        "missing" => assert!(!second.exists()),
        "extra" => {
            assert_eq!(fs::read(&second).unwrap(), second_bytes);
            assert_eq!(fs::read(bad.join("extra")).unwrap(), b"unexpected");
        }
        "changed" => {
            assert_eq!(fs::read(&second).unwrap(), b"replacement");
            assert_eq!(fs::read(detached.unwrap()).unwrap(), second_bytes);
        }
        _ => unreachable!(),
    }
    let log = fx.log();
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains(good.to_str().unwrap()));
    assert!(!log.contains(bad.to_str().unwrap()));
}

#[cfg(target_os = "linux")]
#[test]
fn missing_live_member_is_not_partial_deletion() {
    membership_refusal("missing");
}

#[cfg(target_os = "linux")]
#[test]
fn extra_live_member_is_not_partial_deletion() {
    membership_refusal("extra");
}

#[cfg(target_os = "linux")]
#[test]
fn changed_live_member_is_not_partial_deletion() {
    membership_refusal("changed");
}

#[cfg(target_os = "linux")]
#[test]
fn late_member_during_generation_readback_is_not_deleted() {
    let fx = Fixture::new("late-member");
    offline_storage(&fx);
    let (unit, entry) = exact_fixture(&fx, "exact", 49, true);
    fs::write(fx.home.join("late-target"), unit.to_str().unwrap()).unwrap();
    let (out, report) = run_manifest(&fx, json!({"exact":entry}));
    assert!(out.status.success(), "{out:?}");
    assert!(
        fx.home.join("late-done").exists(),
        "the injected writer never ran"
    );
    assert_held(&report, &unit);
    assert_eq!(fs::read(unit.join("late-member")).unwrap(), b"late");
    assert_eq!(fs::read(unit.join("artifact")).unwrap(), vec![11; 2 << 20]);
    assert_eq!(fs::read(unit.join("second")).unwrap(), vec![27; 2 << 20]);
    assert!(!fx.log.exists());
}

#[test]
fn open_writer_or_unsealed_member_cannot_lose_unbacked_bytes() {
    let fx = Fixture::new("open-writer");
    let (unit, entry) = exact_fixture(&fx, "mutable", 49, false);
    let b = unit.join("second");
    let mut writer = OpenOptions::new().append(true).open(&b).unwrap();
    let manifest = fx.manifest(json!({"mutable":entry}));
    let (out, report) = fx.sweep(&["--manifest", manifest.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    assert_held(&report, &unit);
    writer.write_all(b" late").unwrap();
    writer.sync_all().unwrap();
    assert_eq!(fs::read(unit.join("artifact")).unwrap(), vec![11; 2 << 20]);
    assert!(fs::read(&b).unwrap().ends_with(b" late"));
    assert!(!fx.log.exists());
    assert_eq!(report["credited_bytes"], 0);
}

#[cfg(target_os = "linux")]
fn proof_refusal(change: &str) {
    let fx = Fixture::new(change);
    offline_storage(&fx);
    let (bad, mut bad_entry) = exact_fixture(&fx, "bad", 10, true);
    let (good, good_entry) = exact_fixture(&fx, "control", 10, true);
    match change {
        "stale" => {
            bad_entry["parts"][0]["proof"]["uri"] =
                json!("gs://private-ci-fixture/diskm/bad/part-0#9999")
        }
        "wrong" => bad_entry["parts"][0]["proof"]["sha256"] = json!("0".repeat(64)),
        "size" => bad_entry["parts"][0]["proof"]["size"] = json!(1),
        "members" => bad_entry["parts"][0]["proof"]["members"] = json!(["second"]),
        _ => unreachable!(),
    }
    let (out, report) = run_manifest(&fx, json!({"bad":bad_entry,"control":good_entry}));
    assert!(out.status.success(), "{out:?}");
    assert_retired(&report, &good);
    assert_held(&report, &bad);
    assert_eq!(fs::read(bad.join("artifact")).unwrap(), vec![11; 2 << 20]);
    assert_eq!(fs::read(bad.join("second")).unwrap(), vec![27; 2 << 20]);
    assert_eq!(fx.log().lines().count(), 1);
    assert!(!fx.log().contains(bad.to_str().unwrap()));
}

#[cfg(target_os = "linux")]
#[test]
fn stale_but_well_formed_generation_is_refused() {
    proof_refusal("stale");
}

#[cfg(target_os = "linux")]
#[test]
fn wrong_but_well_formed_backup_digest_is_refused() {
    proof_refusal("wrong");
}

#[cfg(target_os = "linux")]
#[test]
fn receipt_with_wrong_size_or_membership_is_refused() {
    proof_refusal("size");
    proof_refusal("members");
}

#[cfg(target_os = "linux")]
#[test]
fn pending_commit_restarts_once_and_does_not_remove_replacement() {
    let fx = Fixture::new("restart");
    offline_storage(&fx);
    let (unit, entry) = exact_fixture(&fx, "exact", 49, true);
    // An isolated fixture directory in place of the log induces a real
    // interruption after removal but before the log is written.
    fs::create_dir(&fx.log).unwrap();
    let (out, interrupted) = run_manifest(&fx, json!({"exact":entry}));
    assert_eq!(out.status.code(), Some(75), "{interrupted}");
    assert_eq!(interrupted["pending_recovery"]["unit"], json!(unit));
    assert_eq!(interrupted["pending_recovery"]["state"], "committing");
    assert_eq!(interrupted["physical_deletion"], false);
    assert_eq!(interrupted["credited_bytes"], 0);
    let pending = read_json(&fx.pending());
    assert_eq!(pending, interrupted["pending_recovery"]);
    assert!(!unit.exists(), "original unit should already be removed");
    fs::remove_dir(&fx.log).unwrap();

    // A replacement at the same pathname has no disposal claim from the old
    // manifest, even though a transaction for the original unit is pending.
    private_dir(&unit);
    let replacement = put(&unit, "artifact", b"replacement", 49);
    seal(&replacement);
    age(&replacement, 49);
    age(&unit, 49);
    let (out, _) = run_manifest(&fx, json!({"exact":entry}));
    assert!(out.status.success(), "{out:?}");
    let log = fx.log();
    assert_eq!(log.lines().count(), 1);
    assert_eq!(fs::read(&replacement).unwrap(), b"replacement");

    // Crash after log sync but before journal acknowledgement, with later
    // canonical log records. The old record is not in the 16 KiB tail.
    let mut log_file = OpenOptions::new().append(true).open(&fx.log).unwrap();
    for i in 0..128 {
        writeln!(
            log_file,
            "fixture\tdiskm\tremove_unit\t0\t{}\ttx=other-{i}",
            "x".repeat(256)
        )
        .unwrap();
    }
    log_file.sync_all().unwrap();
    drop(log_file);
    let completed_log = fx.log();
    assert!(completed_log.len() > 16384);
    private_json(&fx.pending(), &pending);
    let (out, _) = run_manifest(&fx, json!({"exact":entry}));
    assert!(out.status.success(), "{out:?}");
    let tx_id = pending["id"].as_str().unwrap();
    assert!(tx_id.starts_with("exact-"), "{tx_id}");
    assert_eq!(
        fx.log()
            .lines()
            .filter(|line| line.ends_with(&format!("\ttx={tx_id}")))
            .count(),
        1,
        "replay must not double-log after intervening records"
    );
    assert_eq!(fx.log(), completed_log);
    assert_eq!(fs::read(replacement).unwrap(), b"replacement");
}

#[test]
fn interrupted_intent_preserves_staged_exact_members_and_no_credit() {
    let fx = Fixture::new("intent");
    let (unit, entry) = exact_fixture(&fx, "exact", 49, false);
    let staging = fx.scratch.parent().unwrap().join(".diskm-retired/intent");
    private_dir(&staging);
    // Durable intent followed by the actual reversible rename, before any
    // member removal. The retained original and a different replacement are
    // both synthetic fixtures.
    let staged_unit = staging.join("unit");
    fs::rename(&unit, &staged_unit).unwrap();
    private_dir(&unit);
    let replacement = put(&unit, "artifact", b"replacement", 49);
    private_dir(fx.pending().parent().unwrap());
    let tx = json!({
        "id":"exact", "state":"intent", "unit":unit, "staged":staged_unit,
        "identity":entry["identity"],
        "recovery":[entry["parts"][0]["proof"],entry["parts"][1]["proof"]],
        "before":0
    });
    private_json(&fx.pending(), &tx);
    let manifest = fx.manifest(json!({"exact":entry}));
    let (out, report) = fx.sweep(&["--manifest", manifest.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(report["physical_deletion"], false);
    assert_eq!(report["credited_bytes"], 0);
    assert_eq!(
        fs::read(staged_unit.join("artifact")).unwrap(),
        vec![11; 2 << 20]
    );
    assert_eq!(
        fs::read(staged_unit.join("second")).unwrap(),
        vec![27; 2 << 20]
    );
    assert_eq!(fs::read(replacement).unwrap(), b"replacement");
    assert!(!fx.log.exists());
    assert!(fs::read_dir(fx.pending().parent().unwrap())
        .unwrap()
        .flatten()
        .any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with("unresolved-")
            && read_json(&entry.path()) == tx));
}

#[cfg(not(target_os = "linux"))]
#[test]
fn platform_without_immutable_barrier_preserves_exact_members() {
    let fx = Fixture::new("no-native-barrier");
    let (unit, entry) = exact_fixture(&fx, "exact", 49, false);
    let manifest = fx.manifest(json!({"exact":entry}));
    let (out, report) = fx.sweep(&["--manifest", manifest.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    assert_held(&report, &unit);
    assert_eq!(fs::read(unit.join("artifact")).unwrap(), vec![11; 2 << 20]);
    assert_eq!(fs::read(unit.join("second")).unwrap(), vec![27; 2 << 20]);
    assert!(!fx.log.exists());
}
