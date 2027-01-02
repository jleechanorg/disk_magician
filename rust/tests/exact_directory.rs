use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, FileTimes};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct ExFx {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    runs: PathBuf,
    log: PathBuf,
}

impl ExFx {
    fn new(name: &str) -> Option<Self> {
        let backing = std::env::var("TEST_BACKING_IMAGE").ok()?;
        let base = PathBuf::from(std::env::var_os("OUTPUT_ROOT")?);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!("exact-{name}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("home")).unwrap();
        let scratch = root.join("scratch");
        let runs = scratch.join("runs-v2");
        fs::create_dir_all(&runs).unwrap();
        fs::set_permissions(&runs, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        let scratch = root.join("scratch");
        let runs = scratch.join("runs-v2");
        let log = root.join("deletions.log");
        fs::create_dir_all(state.join("volumes")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(state.join("volumes"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("config.json"),
            json!({"volumes":{"classes":{"scratch":{"name":"diskm-scratch","mountpoint":scratch,"quota_gb":1}}}}).to_string(),
        )
        .unwrap();
        fs::write(
            state.join("volumes/registry.json"),
            json!({"schema_version":1,"volumes":{"scratch":{"state":"active","mountpoint":scratch,
                "volume_root":base.canonicalize().unwrap(),"image_path":backing,
                "quota_bytes":1073741824,"class":"scratch","name":"diskm-scratch"}}})
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(
            state.join("volumes/registry.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        Some(Self {
            root,
            home,
            state,
            runs,
            log,
        })
    }

    fn write_manifest(&self, val: &Value) -> PathBuf {
        let p = self.root.join("manifest.json");
        fs::write(&p, val.to_string()).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    fn cleanup_root(&self, root: &Path, manifest: &Path) -> (i32, Value, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args([
                "cleanup",
                "--root",
                root.to_str().unwrap(),
                "--manifest",
                manifest.to_str().unwrap(),
            ])
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_CONFIG", self.root.join("config.json"))
            .env("DISK_MAGICIAN_DELETION_LOG", &self.log)
            .env("PATH", format!("{}:/usr/bin:/bin", self.root.display()))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
        (out.status.code().unwrap_or(-1), parsed, stderr)
    }

    fn cleanup(&self, manifest: &Path) -> (i32, Value, String) {
        self.cleanup_root(&self.runs, manifest)
    }
}

impl Drop for ExFx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn sha256_file(p: &Path) -> String {
    sha256_bytes(&fs::read(p).unwrap())
}

fn set_old(p: &Path) {
    let t = SystemTime::now() - Duration::from_secs(48 * 3600);
    File::open(p)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(t).set_modified(t))
        .unwrap();
}

fn set_old_link(p: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(p.as_os_str().as_bytes()).unwrap();
    let secs = (SystemTime::now() - Duration::from_secs(48 * 3600))
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as libc::time_t;
    let ts = [
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
    ];
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            ts.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(rc, 0, "utimensat failed for {p:?}");
}

fn member_entry(p: &Path) -> Value {
    let m = fs::symlink_metadata(p).unwrap();
    let (kind, link, sha) = if m.is_dir() {
        ("dir", Value::Null, Value::Null)
    } else if m.is_symlink() {
        (
            "symlink",
            json!(fs::read_link(p).unwrap().to_str().unwrap()),
            Value::Null,
        )
    } else {
        ("file", Value::Null, json!(sha256_file(p)))
    };
    json!({"type":kind,"mode":m.mode(),"stat":[m.dev(),m.ino(),m.len(),m.mtime() as u64],"link":link,"sha256":sha})
}

fn part_json(source: &Path, uri: &str, members: &[(&str, &Path)]) -> Value {
    let mut map = serde_json::Map::new();
    let mut names = Vec::new();
    let mut size = 0u64;
    for (rel, full) in members {
        let entry = member_entry(full);
        if entry["type"] == "file" {
            size += entry["stat"][2].as_u64().unwrap();
        }
        names.push(json!(rel));
        map.insert((*rel).to_owned(), entry);
    }
    json!({
        "source": source,
        "proof": {
            "uri": uri,
            "size": size,
            "sha256": "a".repeat(64),
            "members": names
        },
        "members": map
    })
}

#[cfg(target_os = "linux")]
fn offline_gcloud(fx: &ExFx, objects: &[(&str, &str, &[u8])]) {
    let dir = fx.home.join("objects");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    for (name, _gen, bytes) in objects {
        fs::write(dir.join(name), bytes).unwrap();
    }
    let client = fx.root.join("gcloud");
    fs::write(
        &client,
        r##"#!/bin/sh
set -eu
bucket=gs://private-backup
object() {
    case "$1" in "$bucket"/diskm/u/*) rel="${1#"$bucket/diskm/u/"}" ;; *) exit 19 ;; esac
    case "$rel" in *..*|/*|'') exit 19 ;; esac
    printf '%s/objects/%s' "$HOME" "$rel"
}
case "$*" in
  "storage buckets describe $bucket --raw --format=json")
    printf '{"iamConfiguration":{"uniformBucketLevelAccess":{"enabled":true},"publicAccessPrevention":"enforced"},"retentionPolicy":{"isLocked":true,"retentionPeriod":"604800"}}' ;;
  "storage objects describe $bucket/diskm/u/"*" --raw --format=json")
    obj=$(object "$4")
    test -f "$obj"
    case "$4" in
      */part0) gen=101 ;;
      */part1) gen=102 ;;
      *) exit 19 ;;
    esac
    sz=$(wc -c < "$obj" | tr -d ' ')
    printf '{"generation":"%s","size":"%s"}' "$gen" "$sz" ;;
  "storage cat $bucket/diskm/u/part0#101")
    cat "$(object "$bucket/diskm/u/part0")" ;;
  "storage cat $bucket/diskm/u/part1#102")
    cat "$(object "$bucket/diskm/u/part1")" ;;
  *) echo "unexpected gcloud args: $*" >&2; exit 19 ;;
esac
"##,
    )
    .unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(target_os = "linux")]
fn enable_verity(p: &Path) -> bool {
    Command::new("fsverity")
        .args(["enable"])
        .arg(p)
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(target_os = "linux"))]
fn enable_verity(_p: &Path) -> bool {
    false
}

fn build_fixture_in(fx: &ExFx, parent: &Path, name: &str, seal: bool) -> (PathBuf, Value) {
    let unit = parent.join(name);
    let sub = unit.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let f1 = unit.join("a.bin");
    let f2 = sub.join("b.bin");
    let lnk = unit.join("link");
    fs::write(&f1, b"hello-part-0").unwrap();
    fs::write(&f2, b"world-part-1").unwrap();
    symlink("a.bin", &lnk).unwrap();
    if seal {
        assert!(
            enable_verity(&f1) && enable_verity(&f2),
            "fsverity required"
        );
    }
    set_old_link(&lnk);
    set_old(&f1);
    set_old(&f2);
    set_old(&sub);
    set_old(&unit);
    let um = fs::symlink_metadata(&unit).unwrap();
    let p0 = part_json(
        &unit,
        "gs://private-backup/diskm/u/part0#101",
        &[("a.bin", &f1), ("link", &lnk)],
    );
    let p1 = part_json(
        &unit,
        "gs://private-backup/diskm/u/part1#102",
        &[("sub", &sub), ("sub/b.bin", &f2)],
    );
    let entry = json!({
        "source": unit,
        "identity": [um.dev(), um.ino()],
        "min_age_secs": 14400,
        "parts": [p0, p1]
    });
    (unit, entry)
}

fn build_fixture(fx: &ExFx, name: &str, seal: bool) -> (PathBuf, Value) {
    build_fixture_in(fx, &fx.runs, name, seal)
}

#[test]
fn rejects_missing_member_and_preserves_unsupported_unit() {
    let Some(fx) = ExFx::new("completeness") else {
        return;
    };
    let (unit, mut entry) = build_fixture(&fx, "u1", false);
    let extra = fx.runs.join("unsupported");
    fs::create_dir_all(&extra).unwrap();
    entry["parts"][1]["members"]
        .as_object_mut()
        .unwrap()
        .remove("sub/b.bin");
    let mf = fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"u1":entry}}));
    let (code, rep, err) = fx.cleanup(&mf);
    assert_eq!(code, 0, "{err}");
    assert!(
        unit.exists() && extra.exists(),
        "units must be preserved: {rep}"
    );
    assert_eq!(rep["physical_deletion"], false);
    assert!(rep["reasons"][extra.to_str().unwrap()]
        .as_str()
        .unwrap()
        .contains("unsupported"));
}

#[test]
fn rejects_bad_proof_uri_and_identity_mismatch() {
    let Some(fx) = ExFx::new("proof-id") else {
        return;
    };
    let (unit, mut entry) = build_fixture(&fx, "u1", false);
    entry["parts"][0]["proof"]["uri"] = json!("gs://wa-test-evidence/diskm/u/part0#101");
    let mf = fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"u1":entry}}));
    let (code, rep, _) = fx.cleanup(&mf);
    assert_eq!(code, 0);
    assert!(unit.exists() && rep["physical_deletion"] == false);

    entry["parts"][0]["proof"]["uri"] = json!("gs://private-backup/diskm/u/part0#101");
    entry["identity"] = json!([999999, 999999]);
    let mf = fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"u1":entry}}));
    let (code, rep, _) = fx.cleanup(&mf);
    assert_eq!(code, 0);
    assert!(unit.exists() && rep["physical_deletion"] == false);
}

#[test]
fn rejects_hold_open_writer_git_marker_and_unsealed_files() {
    let Some(fx) = ExFx::new("guards") else {
        return;
    };
    let (unit, entry) = build_fixture(&fx, "u1", false);
    let mf = fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"u1":entry}}));

    // Unsealed regular file must fail closed.
    let (code, rep, _) = fx.cleanup(&mf);
    assert_eq!(code, 0);
    assert!(unit.exists(), "unsealed must be preserved: {rep}");

    // Hold check.
    fs::write(
        fx.state.join("evidence-holds.json"),
        json!({unit.to_str().unwrap(): "KEEP"}).to_string(),
    )
    .unwrap();
    fs::set_permissions(
        fx.state.join("evidence-holds.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (code, rep, _) = fx.cleanup(&mf);
    assert_eq!(code, 0);
    assert!(unit.exists() && rep["reasons"][unit.to_str().unwrap()] == "KEEP");
    fs::remove_file(fx.state.join("evidence-holds.json")).unwrap();

    // Open writer check.
    let _open = File::open(unit.join("a.bin")).unwrap();
    let (code, rep, _) = fx.cleanup(&mf);
    assert_eq!(code, 0);
    assert!(unit.exists() && rep["physical_deletion"] == false);
    drop(_open);

    // .git marker dependency check.
    fs::create_dir(unit.join(".git")).unwrap();
    let (code, rep, _) = fx.cleanup(&mf);
    assert_eq!(code, 0);
    assert!(unit.exists() && rep["physical_deletion"] == false);
}

#[test]
fn quarantines_interrupted_pending_intent_without_deletion() {
    let Some(fx) = ExFx::new("interrupted") else {
        return;
    };
    let (unit, entry) = build_fixture(&fx, "u1", false);
    fs::create_dir_all(fx.state.join("cleanup")).unwrap();
    fs::set_permissions(fx.state.join("cleanup"), fs::Permissions::from_mode(0o700)).unwrap();
    let pending = fx.state.join("cleanup/pending.json");
    fs::write(
        &pending,
        json!({"id":"u1","staged":unit,"state":"intent"}).to_string(),
    )
    .unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    let mf = fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"u1":entry}}));
    let (code, _, _) = fx.cleanup(&mf);
    assert_eq!(code, 0);
    assert!(unit.exists());
    let unresolved = fs::read_dir(fx.state.join("cleanup"))
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().starts_with("unresolved-"));
    assert!(unresolved, "interrupted pending.json must be quarantined");
}

#[cfg(target_os = "linux")]
#[test]
fn retires_sealed_multipart_directory_and_logs_exactly_once() {
    let Some(fx) = ExFx::new("retire-ok") else {
        return;
    };
    let (unit, mut entry) = build_fixture(&fx, "u1", true);
    let p0_bytes = b"compressed-part-0-archive";
    let p1_bytes = b"compressed-part-1-archive-payload";
    offline_gcloud(
        &fx,
        &[("part0", "101", p0_bytes), ("part1", "102", p1_bytes)],
    );
    // Simulate lossless bc236-1409 compressed object size & SHA-256 on real GCS readback.
    entry["parts"][0]["proof"]["size"] = json!(p0_bytes.len());
    entry["parts"][0]["proof"]["sha256"] = json!(sha256_bytes(p0_bytes));
    entry["parts"][1]["proof"]["size"] = json!(p1_bytes.len());
    entry["parts"][1]["proof"]["sha256"] = json!(sha256_bytes(p1_bytes));
    let mf = fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"u1":entry}}));
    let (code, rep, err) = fx.cleanup(&mf);
    assert_eq!(code, 0, "{err}");
    assert!(!unit.exists(), "sealed verified unit should retire: {rep}");
    assert_eq!(rep["physical_deletion"], true);
    let tx_id = rep["retired"][0]["id"].as_str().unwrap();
    assert!(tx_id.starts_with("u1-"), "{tx_id}");
    assert!(
        fx.state
            .join("cleanup")
            .join(format!("tx-{tx_id}"))
            .is_file(),
        "missing receipt tx-{tx_id}"
    );
    let log = fs::read_to_string(&fx.log).unwrap();
    let lines: Vec<_> = log
        .lines()
        .filter(|l| l.ends_with(&format!("\ttx={tx_id}")))
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "canonical deletion log must record tx={tx_id} exactly once"
    );

    // Re-running cleanup must not double-log.
    let (code2, rep2, _) = fx.cleanup(&mf);
    assert_eq!(code2, 0);
    assert_eq!(rep2["physical_deletion"], false);
    let log2 = fs::read_to_string(&fx.log).unwrap();
    assert_eq!(
        log2.lines()
            .filter(|l| l.ends_with(&format!("\ttx={tx_id}")))
            .count(),
        1
    );
}

#[cfg(target_os = "linux")]
#[test]
fn retires_same_basename_under_distinct_roots_without_tx_collision() {
    let Some(fx) = ExFx::new("tx-unique") else {
        return;
    };
    let scratch = fx.runs.parent().unwrap();
    let repo_a = scratch.join("runs/20270101/repoA");
    let repo_b = scratch.join("runs/20270101/repoB");
    let retired_root = scratch.join(".diskm-retired");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    fs::create_dir_all(&retired_root).unwrap();
    fs::set_permissions(&retired_root, fs::Permissions::from_mode(0o700)).unwrap();

    let (unit_a, mut entry_a) = build_fixture_in(&fx, &repo_a, "build", true);
    let (unit_b, mut entry_b) = build_fixture_in(&fx, &repo_b, "build", true);
    let p0_bytes = b"compressed-part-0-archive";
    let p1_bytes = b"compressed-part-1-archive-payload";
    offline_gcloud(
        &fx,
        &[("part0", "101", p0_bytes), ("part1", "102", p1_bytes)],
    );
    for entry in [&mut entry_a, &mut entry_b] {
        entry["parts"][0]["proof"]["size"] = json!(p0_bytes.len());
        entry["parts"][0]["proof"]["sha256"] = json!(sha256_bytes(p0_bytes));
        entry["parts"][1]["proof"]["size"] = json!(p1_bytes.len());
        entry["parts"][1]["proof"]["sha256"] = json!(sha256_bytes(p1_bytes));
    }

    let mf_a =
        fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"build":entry_a}}));
    // .diskm-retired must never be accepted as an exact-directory root.
    let (bad_code, _, _) = fx.cleanup_root(&retired_root, &mf_a);
    assert_ne!(bad_code, 0, ".diskm-retired root must be rejected");

    let (code_a, rep_a, err_a) = fx.cleanup_root(&repo_a, &mf_a);
    assert_eq!(code_a, 0, "{err_a}");
    assert!(
        !unit_a.exists() && rep_a["physical_deletion"] == true,
        "{rep_a}"
    );
    let id_a = rep_a["retired"][0]["id"].as_str().unwrap().to_owned();

    let mf_b =
        fx.write_manifest(&json!({"schema":"exact-directory-v1","entries":{"build":entry_b}}));
    let (code_b, rep_b, err_b) = fx.cleanup_root(&repo_b, &mf_b);
    assert_eq!(code_b, 0, "{err_b}");
    assert!(
        !unit_b.exists() && rep_b["physical_deletion"] == true,
        "{rep_b}"
    );
    let id_b = rep_b["retired"][0]["id"].as_str().unwrap().to_owned();

    assert_ne!(
        id_a, id_b,
        "same basename across roots must have distinct tx IDs"
    );
    let rec_a: Value = serde_json::from_slice(
        &fs::read(fx.state.join("cleanup").join(format!("tx-{id_a}"))).unwrap(),
    )
    .unwrap();
    let rec_b: Value = serde_json::from_slice(
        &fs::read(fx.state.join("cleanup").join(format!("tx-{id_b}"))).unwrap(),
    )
    .unwrap();
    assert_eq!(rec_a["unit"], json!(unit_a));
    assert_eq!(rec_b["unit"], json!(unit_b));

    let log = fs::read_to_string(&fx.log).unwrap();
    assert_eq!(
        log.lines().count(),
        2,
        "expected 2 distinct log lines: {log}"
    );
    assert_eq!(
        log.lines()
            .filter(|l| l.ends_with(&format!("\ttx={id_a}")))
            .count(),
        1
    );
    assert_eq!(
        log.lines()
            .filter(|l| l.ends_with(&format!("\ttx={id_b}")))
            .count(),
        1
    );
}
