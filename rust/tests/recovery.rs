use serde_json::Value;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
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
        fs::create_dir_all(root.join("scratch/runs-v2/unit")).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        let scratch = root.join("scratch");
        fs::set_permissions(scratch.join("runs-v2"), fs::Permissions::from_mode(0o700)).unwrap();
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
            "volume_root":base.canonicalize().unwrap(),"image_path":std::env::var("TEST_BACKING_IMAGE").unwrap(),"quota_bytes":1073741824,"class":"scratch","name":"diskm-scratch"}}})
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
            scratch: scratch.join("runs-v2"),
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
    fs::File::open(path).unwrap().set_times(st).unwrap();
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

fn declare(fx: &Fx, unit: &Path) {
    use std::os::unix::fs::MetadataExt;
    let dir = fx.state.join("builds");
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join(unit.file_name().unwrap());
    let m = unit.metadata().unwrap();
    let f = unit.join("artifact").metadata().unwrap();
    let claim = serde_json::json!({"disposable":true,"kind":"build","root":unit,
        "identity":[m.dev(),m.ino()],"artifact":[f.dev(),f.ino(),f.created().unwrap()]});
    fs::write(&p, claim.to_string()).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o600)).unwrap();
}
#[test]
fn mutable_build_is_preserved_even_with_a_declaration_and_open_writer() {
    use std::io::Write;
    let fx = Fx::new("late");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    fs::write(&path, "old").unwrap();
    age(&path, 49 * 3600);
    declare(&fx, &unit);
    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let r = report(&fx.cleanup(&[]));
    assert_eq!(
        r["reasons"][unit.to_str().unwrap()],
        "no immutable write barrier"
    );
    writer.write_all(b" and new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"old and new");
    assert!(!fx.log.exists());
}
#[cfg(target_os = "linux")]
fn seal(file: &Path) {
    assert!(Command::new("fsverity")
        .arg("enable")
        .arg(file)
        .status()
        .unwrap()
        .success());
}
#[test]
#[cfg(target_os = "linux")]
fn old_build_is_staged_physically_removed_and_logged_once() {
    let fx = Fx::new("sealed");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    fs::write(&path, vec![42; 4 << 20]).unwrap();
    seal(&path);
    age(&path, 49 * 3600);
    declare(&fx, &unit);
    assert!(fs::OpenOptions::new().append(true).open(&path).is_err());
    let r = report(&fx.cleanup(&[]));
    assert_eq!(r["retired"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["physical_deletion"], true);
    assert!(!unit.exists());
    let tx = &r["retired"][0];
    let staged = Path::new(tx["staged"].as_str().unwrap());
    assert!(!staged.exists());
    assert!(
        !staged.parent().unwrap().exists(),
        "leaked staging directory"
    );
    assert!(tx["after"].as_u64().unwrap() > tx["before"].as_u64().unwrap());
    let logged = fs::read_to_string(&fx.log).unwrap();
    assert_eq!(logged.lines().count(), 1);
    assert!(logged.contains(unit.to_str().unwrap()));
    assert_eq!(
        report(&fx.cleanup(&[]))["retired"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(fs::read_to_string(&fx.log).unwrap(), logged);
}
#[test]
fn four_to_48_hours_requires_matching_backup_manifest() {
    let fx = Fx::new("backup");
    let unit = fx.scratch.join("unit");
    fs::write(unit.join("artifact"), "backup me").unwrap();
    declare(&fx, &unit);
    age(&unit.join("artifact"), 10 * 3600);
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
    fs::write(unit.join("artifact"), "git data").unwrap();
    fs::create_dir_all(unit.join(".git")).unwrap();
    declare(&fx, &unit);
    age(&unit.join("artifact"), 49 * 3600);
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

#[test]
fn vanished_frontier_restarts_and_protected_siblings_stay_visible() {
    let fx = Fx::new("changed");
    for i in 0..5 {
        fs::create_dir(fx.scratch.join(i.to_string())).unwrap();
    }
    assert_eq!(fx.cleanup(&["--max-entries", "2"]).status.code(), Some(75));
    let cp: Value =
        serde_json::from_slice(&fs::read(fx.state.join("cleanup/cursor.json")).unwrap()).unwrap();
    let path = Path::new(cp["next"].as_str().unwrap());
    assert_eq!(path.parent().unwrap(), fx.scratch);
    fs::rename(path, fx.scratch.join("renamed")).unwrap();
    let r = report(&fx.cleanup(&[]));
    assert_eq!(r["entries_total"], 6, "{r}");
}

#[test]
fn hardlinks_symlinks_and_manual_holds_are_preserved() {
    let fx = Fx::new("holds");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    let outside = fx.root.join("separate");
    fs::write(&outside, b"keep").unwrap();
    age(&outside, 49 * 3600);
    fs::hard_link(&outside, &path).unwrap();
    declare(&fx, &unit);
    let why = |r: Value| r["reasons"][unit.to_str().unwrap()].clone();
    assert_eq!(why(report(&fx.cleanup(&[]))), "invalid artifact");
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    assert_eq!(report(&fx.cleanup(&[]))["physical_deletion"], false);
    assert!(path.is_symlink());
    let holds = fx.state.join("evidence-holds.json");
    fs::write(
        &holds,
        serde_json::json!({path.to_str().unwrap():"manual: keep"}).to_string(),
    )
    .unwrap();
    fs::set_permissions(holds, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(why(report(&fx.cleanup(&[]))), "KEEP");
    assert_eq!(fs::read(outside).unwrap(), b"keep");
}

#[cfg(target_os = "linux")]
#[test]
fn recovery_requires_private_retention_generation_and_matching_bytes() {
    let fx = Fx::new("proof");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    fs::write(&path, b"private bytes").unwrap();
    seal(&path);
    age(&path, 10 * 3600);
    declare(&fx, &unit);
    let cfg = fx.state.join("recovery.json");
    fs::write(&cfg, r#"{"bucket":"private-ci-fixture"}"#).unwrap();
    fs::set_permissions(cfg, fs::Permissions::from_mode(0o600)).unwrap();
    // This external storage fixture checks the actual CLI arguments, upload stream and readback.
    let client = fx.root.join("gcloud");
    fs::write(&client,r##"#!/bin/sh
set -eu
test "$(readlink "/proc/$PPID/exe")" = /usr/bin/timeout
uri=gs://private-ci-fixture/diskm/unit
case "$*" in
  "storage buckets describe gs://private-ci-fixture --raw --format=json")
    uniform=true
    if [ "$CORRUPT" = acl ]; then uniform=false; fi
    printf '{"iamConfiguration":{"uniformBucketLevelAccess":{"enabled":%s},"publicAccessPrevention":"%s"},"retentionPolicy":{"isLocked":true,"retentionPeriod":"%s"}}' "$uniform" "$PAP" "$AGE" ;;
  "storage cp --if-generation-match=0 - $uri")
    test ! -e "$HOME/remote" || exit 1
    cat > "$HOME/remote" ;;
  "storage cp --no-clobber - $uri")
    test -e "$HOME/remote" || cat > "$HOME/remote" ;;
  "storage objects describe $uri --raw --format=json") echo '{"generation":"1234"}' ;;
  "storage cat $uri#1234") if [ "$CORRUPT" = yes ]; then echo wrong; else cat "$HOME/remote"; fi ;;
  *) echo "unexpected request: $*" >&2; exit 19 ;;
esac
"##).unwrap();
    fs::set_permissions(client, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |pap: &str, age: &str, corrupt: &str, extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args(["cleanup", "--root"])
            .arg(&fx.scratch)
            .args(extra)
            .env("HOME", &fx.home)
            .env("DISK_MAGICIAN_STATE_DIR", &fx.state)
            .env("DISK_MAGICIAN_CONFIG", fx.root.join("config.json"))
            .env("DISK_MAGICIAN_DELETION_LOG", &fx.log)
            .env("PATH", format!("{}:/usr/bin:/bin", fx.root.display()))
            .env("PAP", pap)
            .env("AGE", age)
            .env("CORRUPT", corrupt)
            .output()
            .unwrap();
        report(&out)
    };
    for (pap, days, corrupt) in [
        ("inherited", "604800", "no"),
        ("enforced", "604799", "no"),
        ("enforced", "604800", "acl"),
        ("enforced", "604800", "yes"),
    ] {
        let r = run(pap, days, corrupt, &[]);
        assert_eq!(r["physical_deletion"], false, "{r}");
        assert!(path.exists());
        assert!(!fx.log.exists());
    }
    // The first upload succeeded, but its readback failed. Reuse that generation.
    assert_eq!(fs::read(fx.home.join("remote")).unwrap(), b"private bytes");
    let other = fx.root.join("unrelated.json");
    fs::write(&other, r#"{"entries":{"unit":{"generation":1235}}}"#).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
    let r = run(
        "enforced",
        "604800",
        "no",
        &["--manifest", other.to_str().unwrap()],
    );
    assert_eq!(r["physical_deletion"], false);
    assert!(path.exists());
    age(&path, 49 * 3600);
    let r = run("enforced", "604800", "no", &["--backup-first"]);
    assert_eq!(
        r["retired"][0]["recovery"]["uri"], "gs://private-ci-fixture/diskm/unit#1234",
        "{r}"
    );
    assert_eq!(fs::read(fx.home.join("remote")).unwrap(), b"private bytes");
    assert!(!path.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restart_repairs_missing_log_once_after_unlink() {
    let fx = Fx::new("log");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    fs::write(&path, b"restart").unwrap();
    seal(&path);
    age(&path, 49 * 3600);
    declare(&fx, &unit);
    fs::create_dir(&fx.log).unwrap();
    let failure = fx.cleanup(&[]);
    let interrupted = report(&failure);
    assert_eq!(failure.status.code(), Some(75), "{interrupted}");
    assert_eq!(interrupted["result"], "partial");
    assert_eq!(
        interrupted["pending_recovery"]["unit"],
        serde_json::json!(unit)
    );
    assert_eq!(interrupted["pending_recovery"]["state"], "committing");
    assert!(interrupted["pending_recovery"]["staged"].is_string());
    assert!(interrupted["held"].as_array().unwrap().is_empty());
    assert_eq!(interrupted["credited_bytes"], 0);
    assert!(!unit.exists());
    let pending = fx.state.join("cleanup/pending.json");
    let before = fs::read(&pending).unwrap();
    fs::remove_dir(&fx.log).unwrap();
    assert!(fx.cleanup(&[]).status.success());
    assert_eq!(fs::read_to_string(&fx.log).unwrap().lines().count(), 1);
    // Crash after log sync but before acknowledging the journal.
    fs::write(pending, before).unwrap();
    assert!(fx.cleanup(&[]).status.success());
    assert_eq!(fs::read_to_string(&fx.log).unwrap().lines().count(), 1);
}

#[test]
fn replacing_a_declared_artifact_does_not_transfer_disposal_rights() {
    let fx = Fx::new("replacement");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    fs::write(&path, "original").unwrap();
    declare(&fx, &unit);
    fs::rename(&path, fx.root.join("original")).unwrap();
    fs::write(&path, "replacement").unwrap();
    age(&path, 50 * 3600);
    let r = report(&fx.cleanup(&[]));
    assert_eq!(
        r["reasons"][unit.to_str().unwrap()],
        "artifact replaced",
        "{r}"
    );
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
}

#[test]
#[cfg(target_os = "linux")]
fn launcher_declaration_drives_an_offline_cleanup_cycle() {
    let fx = Fx::new("offline");
    let out = fx.cmd(&[
        "run",
        "--repo",
        fx.root.to_str().unwrap(),
        "--budget-bytes",
        "1048576",
        "--purpose",
        "offline",
        "--kind",
        "build",
        "--disposable",
        "--",
        "/bin/sh",
        "-c",
        r#"printf generated > "$OUTPUT_ROOT/artifact" && fsverity enable "$OUTPUT_ROOT/artifact""#,
    ]);
    assert!(out.status.success(), "{out:?}");
    let claim: Value =
        serde_json::from_slice(out.stderr.split(|b| *b == b'\n').next().unwrap()).unwrap();
    let unit = Path::new(claim["root"].as_str().unwrap());
    let path = unit.join("artifact");
    assert!(path.exists());
    let early = report(&fx.cleanup(&[]));
    assert_eq!(
        early["reasons"][unit.to_str().unwrap()],
        "under four hours",
        "{early}"
    );
    age(&path, 49 * 3600);
    let r = report(&fx.cleanup(&[]));
    assert_eq!(r["retired"][0]["unit"], claim["root"], "{r}");
    assert!(!unit.exists());
    assert!(fx.scratch.join("unit").exists());
}

#[test]
fn staged_recovery_preserves_the_original_and_does_not_block_siblings() {
    let fx = Fx::new("interrupted-stage");
    let stage = fx
        .scratch
        .parent()
        .unwrap()
        .join(".diskm-retired/previous-1");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&stage)
        .unwrap();
    let retained = stage.join("artifact");
    fs::write(&retained, "recover me").unwrap();
    let live = fx.scratch.join("previous");
    fs::create_dir(&live).unwrap();
    fs::write(live.join("artifact"), "replacement").unwrap();
    let pending = fx.state.join("cleanup/pending.json");
    fs::create_dir(pending.parent().unwrap()).unwrap();
    fs::set_permissions(pending.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    let tx = serde_json::json!({"state":"committing","id":"previous","staged":retained,"unit":live,"recovery":{"uri":"generation-pinned"}});
    fs::write(&pending, tx.to_string()).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    let sibling = fx.scratch.join("unit");
    let path = sibling.join("artifact");
    fs::write(&path, b"sibling").unwrap();
    #[cfg(target_os = "linux")]
    seal(&path);
    age(&path, 49 * 3600);
    declare(&fx, &sibling);
    let first = fx.cleanup(&[]);
    assert!(first.status.success(), "{first:?}");
    let r = report(&first);
    assert_eq!(r["pending_recovery"], tx);
    assert_eq!(fs::read(&retained).unwrap(), b"recover me");
    assert_eq!(fs::read(live.join("artifact")).unwrap(), b"replacement");
    assert_eq!(r["entries_total"], 2);
    assert_eq!(sibling.exists(), !cfg!(target_os = "linux"), "{r}");
    let second = report(&fx.cleanup(&[]));
    assert_eq!(second["physical_deletion"], false);
    let log = fs::read_to_string(&fx.log).unwrap_or_default();
    assert!(!log.contains("tx=previous"));
    assert_eq!(log.lines().count(), usize::from(cfg!(target_os = "linux")));
    assert!(fs::read_dir(fx.state.join("cleanup"))
        .unwrap()
        .flatten()
        .any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with("unresolved-")
            && serde_json::from_slice::<Value>(&fs::read(entry.path()).unwrap()).unwrap() == tx));
}

#[cfg(target_os = "linux")]
#[test]
fn requested_recovery_is_required_even_past_the_backup_window() {
    let fx = Fx::new("backup-first");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    fs::write(&path, "preserve").unwrap();
    seal(&path);
    age(&path, 51 * 3600);
    declare(&fx, &unit);
    let out = fx.cleanup(&["--backup-first"]);
    let r = report(&out);
    assert_eq!(r["physical_deletion"], false, "{r}");
    assert!(path.exists());
    assert!(!fx.log.exists());
    for contents in ["null", r#"{"entries":{}}"#] {
        let manifest = fx.root.join("backup.json");
        fs::write(&manifest, contents).unwrap();
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
        let out = fx.cleanup(&["--manifest", manifest.to_str().unwrap()]);
        assert_eq!(fs::read(&path).unwrap(), b"preserve", "{out:?}");
        assert!(!fx.log.exists());
    }
}

#[test]
fn restart_never_credits_an_intent_before_artifact_staging() {
    let fx = Fx::new("intent");
    let unit = fx.scratch.join("unit");
    let staging = fx
        .scratch
        .parent()
        .unwrap()
        .join(".diskm-retired/interrupted");
    fs::create_dir_all(&staging).unwrap();
    fs::write(unit.join("artifact"), "original").unwrap();
    fs::rename(&unit, staging.join("unit")).unwrap();
    let dir = fx.state.join("cleanup");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let pending = dir.join("pending.json");
    let tx = serde_json::json!({"state":"intent","id":"unit","staged":staging.join("artifact"),"unit":unit});
    fs::write(&pending, tx.to_string()).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    let r = report(&fx.cleanup(&[]));
    assert_eq!(r["pending_recovery"], tx);
    assert_eq!(
        fs::read(staging.join("unit/artifact")).unwrap(),
        b"original"
    );
    assert!(!fx.log.exists());
}

#[test]
#[cfg(target_os = "linux")]
fn log_tail_starting_inside_a_multibyte_path_does_not_break_commit() {
    let fx = Fx::new("log-unicode");
    let unit = fx.scratch.join("unit");
    let path = unit.join("artifact");
    fs::write(&path, "generated").unwrap();
    seal(&path);
    age(&path, 49 * 3600);
    declare(&fx, &unit);
    let prefix = format!("é{}\n", "x".repeat(16382));
    fs::write(&fx.log, &prefix).unwrap();
    let r = report(&fx.cleanup(&[]));
    assert_eq!(r["physical_deletion"], true, "{r}");
    let log = fs::read_to_string(&fx.log).unwrap();
    assert!(log.starts_with(&prefix));
    assert_eq!(log.lines().count(), 2);
}

#[test]
fn churn_before_the_frontier_does_not_starve_later_names() {
    let fx = Fx::new("churn");
    for name in ["z", "d", "c", "b", "a"] {
        fs::create_dir(fx.scratch.join(name)).unwrap();
    }
    let first = report(&fx.cleanup(&["--max-entries", "2"]));
    assert_eq!(first["entries_total"], 6);
    assert_eq!(
        first["held"],
        serde_json::json!([fx.scratch.join("a"), fx.scratch.join("b")])
    );
    fs::rename(fx.scratch.join("c"), fx.scratch.join("aa")).unwrap();
    let second = report(&fx.cleanup(&["--max-entries", "2"]));
    assert_eq!(
        second["held"],
        serde_json::json!([fx.scratch.join("d"), fx.scratch.join("unit")])
    );
    assert_eq!(
        report(&fx.cleanup(&[]))["held"],
        serde_json::json!([fx.scratch.join("z")])
    );
    let fresh = report(&fx.cleanup(&[]));
    assert_eq!(fresh["held"].as_array().unwrap().len(), 6);
}

#[test]
fn inherited_low_priority_does_not_abort_the_worker() {
    let fx = Fx::new("nice");
    let out = Command::new("nice")
        .args(["-n", "19", env!("CARGO_BIN_EXE_diskm"), "cleanup", "--root"])
        .arg(&fx.scratch)
        .env("HOME", &fx.home)
        .env("DISK_MAGICIAN_STATE_DIR", &fx.state)
        .env("DISK_MAGICIAN_CONFIG", fx.root.join("config.json"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(report(&out)["entries_total"], 1);
}
