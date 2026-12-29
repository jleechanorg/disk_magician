//! Managed evidence holds expire only after a complete refresh proves the
//! matching producer journal and all evidence are older than 48 hours.
use diskm_shadow::{
    evidence_holds,
    scratch_expired::{self, Run},
    scratch_lease::{BundleKind, BundleLease, ProcessOwner},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static ENV: Mutex<()> = Mutex::new(());
const OLD_NS: i64 = 1_700_000_000_000_000_000;

struct Fixture {
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::var_os("OUTPUT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "diskm-managed-expiry-{name}-{}-{}",
                std::process::id(),
                now_ns()
            ));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, state }
    }

    fn bundle(&self, name: &str, owner: ProcessOwner, age_ns: i64) -> (PathBuf, String) {
        let id = format!("run-{}-{}", owner.pid, now_ns());
        let bundle_id = format!("evidence-{}", name);
        let path = self.root.join("runs/20260101/repo").join(&id);
        fs::create_dir_all(&path).unwrap();
        let payload = path.join("payload.bin");
        fs::write(&payload, b"private evidence").unwrap();
        set_old(&payload, age_ns);
        set_old(&path, age_ns);
        let metadata = fs::symlink_metadata(&path).unwrap();
        let lease = BundleLease {
            schema_version: 1,
            bundle_id,
            kind: BundleKind::Evidence,
            filepath: path.clone(),
            root: self.root.clone(),
            repository: self.root.clone(),
            owner,
            created_epoch_nanos: age_ns,
            device: metadata.dev(),
            inode: metadata.ino(),
            filesystem_created_epoch_nanos: Some(age_ns),
            filesystem_modified_epoch_nanos: Some(age_ns),
            filesystem_times_observed_epoch_nanos: age_ns,
            creator: None,
        };
        let lease_path = self.state.join("scratch-runs").join(format!(
            "{:x}.json",
            Sha256::digest(path.as_os_str().as_bytes())
        ));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(lease_path.parent().unwrap())
            .unwrap();
        fs::write(&lease_path, serde_json::to_vec(&lease).unwrap()).unwrap();
        set_old(&lease_path, age_ns);
        (path, id)
    }

    fn hold_journal(&self, path: &Path, id: &str, reason: &str, age_ns: i64) {
        let journal = self.state.join("managed-runs").join(format!(
            "{}-{}.jsonl",
            id.split('-').nth(1).unwrap(),
            id.split('-').nth(2).unwrap()
        ));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(journal.parent().unwrap())
            .unwrap();
        let rows = [
            json!({"event":"admitted","id":id,"run_key":id,"root":path,"kind":"evidence","budget":1,"purpose":"fixture"}),
            json!({"event":"held","id":id,"root":path,"reason":reason,"peak":0,"child_status":if reason == "producer_failed" { 1 } else { 0 }}),
        ];
        let data = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&journal, data).unwrap();
        set_old(&journal, age_ns);
        let holds_path = self.state.join("evidence-holds.json");
        let mut holds: serde_json::Map<String, Value> = fs::read(&holds_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        holds.insert(
            path.to_string_lossy().into_owned(),
            json!(format!("diskm-run:{id}")),
        );
        fs::write(
            holds_path,
            serde_json::to_vec(&Value::Object(holds)).unwrap(),
        )
        .unwrap();
    }

    fn refresh_and_sweep(&self, path: &Path) -> scratch_expired::Report {
        let roots = vec![(
            self.root.to_string_lossy().into_owned(),
            self.root.to_string_lossy().into_owned(),
        )];
        let (result, code) = evidence_holds::refresh(
            Some(&self.state),
            evidence_holds::DEFAULT_QUERY,
            &roots,
            complete_refresh,
        )
        .unwrap();
        assert_eq!(code, 0, "refresh failed: {result}");
        assert!(
            result["result"]["released_run_holds"][path.to_str().unwrap()].is_string(),
            "{result}"
        );
        let mut run = Run::new(
            &self.root,
            fs::metadata(&self.root).unwrap().dev(),
            now_ns() + 86_400_000_000_000,
        );
        run.clean = true;
        run.paths = vec![path.to_path_buf()];
        run.holds = self.state.join("evidence-holds.json");
        run.log = self.state.join("deletions.log");
        run.deadline = Instant::now() + Duration::from_secs(30);
        scratch_expired::sweep(&run).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn complete_refresh(_: &str) -> std::io::Result<evidence_holds::Fetched> {
    Ok(evidence_holds::Fetched {
        requests: Vec::new(),
        partitions: vec![json!({"reported":0,"fetched":0})],
    })
}

fn now_ns() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap()
}

fn recovery_env(f: &Fixture, content: &[u8]) -> Vec<(String, std::ffi::OsString)> {
    assert_eq!(content, b"private evidence");
    let policy_bucket = "gs://private";
    let parents = json!([{"type":"project","id":"test"}]);
    let policies = [json!({"bindings":[]}), json!({"bindings":[]})];
    let audience = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(policy_bucket, &parents, &policies)).unwrap())
    );
    let config = f.state.join("config.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({"scratch_private_media_offload": {
            "bucket":"private", "prefix":"unsure-archive-20261228/linux/test",
            "durable":true, "retention_days":60, "audience_sha256":audience,
            "reviewed":{}
        }}))
        .unwrap(),
    )
    .unwrap();
    let bin = f.state.join("bin");
    fs::create_dir(&bin).unwrap();
    let gcloud = bin.join("gcloud");
    fs::write(
        &gcloud,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *projectNumber*) echo '{{\"projectNumber\":\"123\"}}' ;;\n  *get-ancestors*) echo '[{{\"type\":\"project\",\"id\":\"test\"}}]' ;;\n  *managed-folders*) echo '[]' ;;\n  *get-iam-policy*) echo '{{\"bindings\":[]}}' ;;\n  *lifecycle_config*) echo '{{\"public_access_prevention\":\"enforced\",\"uniform_bucket_level_access\":true,\"lifecycle_config\":{{\"rule\":[{{\"action\":{{\"type\":\"Delete\"}},\"condition\":{{\"matchesPrefix\":[\"unrelated/\"] ,\"age\":7}}}}]}}}}' ;;\n  *storage\\ cat*) printf 'private evidence' ;;\n  *) exit 1 ;;\nesac\n",
        ),
    ).unwrap();
    fs::set_permissions(&gcloud, fs::Permissions::from_mode(0o700)).unwrap();
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    vec![
        ("DISK_MAGICIAN_CONFIG".into(), config.into_os_string()),
        ("PATH".into(), path),
    ]
}

fn owner_manifest(f: &Fixture, path: &Path, id: &str, recovery: &str) -> PathBuf {
    let data = fs::read(path.join("payload.bin")).unwrap();
    let manifest = f
        .state
        .join(format!("{}-handoff.json", id.replace('-', "_")));
    fs::write(
        &manifest,
        serde_json::to_vec(&json!({
            "run":path, "run_key":id, "owner_clearance":"fixture-owner-ack",
            "files":{"payload.bin":{
                "sha256":format!("{:x}",Sha256::digest(data)),
                "recovery":recovery
            }}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    manifest
}

fn handoff_run(f: &Fixture, path: &Path) -> Run {
    let mut run = Run::new(
        &f.root,
        fs::metadata(&f.root).unwrap().dev(),
        now_ns() - 4 * 3_600_000_000_000,
    );
    run.clean = true;
    run.paths = vec![path.to_path_buf()];
    run.holds = f.state.join("evidence-holds.json");
    run.log = f.state.join("deletions.log");
    run.deadline = Instant::now() + Duration::from_secs(30);
    run
}

#[test]
fn owner_cleared_verified_run_is_removed_whole() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("owner-handoff");
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &f.state);
    let (path, id) = f.bundle("owner-handoff", exited_owner(), OLD_NS);
    f.hold_journal(&path, &id, "handoff_required", OLD_NS);
    let content = fs::read(path.join("payload.bin")).unwrap();
    for (k, v) in recovery_env(&f, &content) {
        std::env::set_var(k, v);
    }
    let manifest = owner_manifest(
        &f,
        &path,
        &id,
        "gs://private/unsure-archive-20261228/linux/test/payload.bin#42",
    );
    let mut run = handoff_run(&f, &path);
    run.load_handoff(&manifest).unwrap();
    let report = scratch_expired::sweep(&run).unwrap();
    assert_eq!(report.removed.len(), 1, "{:?}", report.kept);
    assert!(!path.exists());
    for k in ["DISKM_MAGICIAN_CONFIG", "DISK_MAGICIAN_STATE_DIR"] {
        std::env::remove_var(k);
    }
}

#[test]
fn owner_handoff_rejects_mismatched_run_and_manual_hold() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("owner-handoff-mismatch");
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &f.state);
    let (path, id) = f.bundle("owner-handoff-mismatch", exited_owner(), OLD_NS);
    f.hold_journal(&path, &id, "handoff_required", OLD_NS);
    let manifest = owner_manifest(&f, &path, "run-999-888", "discard");
    let mut run = handoff_run(&f, &path);
    assert!(run.load_handoff(&manifest).is_err());

    let (manual, manual_id) = f.bundle("owner-handoff-manual", exited_owner(), OLD_NS);
    f.hold_journal(&manual, &manual_id, "handoff_required", OLD_NS);
    let manifest = owner_manifest(&f, &manual, &manual_id, "discard");
    let holds_path = f.state.join("evidence-holds.json");
    let mut holds: serde_json::Map<String, Value> =
        serde_json::from_slice(&fs::read(&holds_path).unwrap()).unwrap();
    holds.insert(manual.to_string_lossy().into_owned(), json!("manual:keep"));
    fs::write(
        &holds_path,
        serde_json::to_vec(&Value::Object(holds)).unwrap(),
    )
    .unwrap();
    let mut run = handoff_run(&f, &manual);
    assert!(run.load_handoff(&manifest).is_err());

    for k in ["DISKM_MAGICIAN_CONFIG", "DISK_MAGICIAN_STATE_DIR"] {
        std::env::remove_var(k);
    }
}

#[test]
fn owner_handoff_rejects_content_inside_four_hour_floor() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("owner-handoff-fresh");
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &f.state);
    let (path, id) = f.bundle("owner-handoff-fresh", exited_owner(), now_ns());
    f.hold_journal(&path, &id, "handoff_required", OLD_NS);
    let content = fs::read(path.join("payload.bin")).unwrap();
    for (k, v) in recovery_env(&f, &content) {
        std::env::set_var(k, v);
    }
    let manifest = owner_manifest(
        &f,
        &path,
        &id,
        "gs://private/unsure-archive-20261228/linux/test/payload.bin#42",
    );
    let mut run = handoff_run(&f, &path);
    assert!(run.load_handoff(&manifest).is_err());
    for k in ["DISKM_MAGICIAN_CONFIG", "DISK_MAGICIAN_STATE_DIR"] {
        std::env::remove_var(k);
    }
}

#[test]
fn owner_handoff_restores_run_changed_after_staging() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("owner-handoff-stage-mutation");
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &f.state);
    let (path, id) = f.bundle("owner-handoff-stage-mutation", exited_owner(), OLD_NS);
    f.hold_journal(&path, &id, "handoff_required", OLD_NS);
    let content = fs::read(path.join("payload.bin")).unwrap();
    for (k, v) in recovery_env(&f, &content) {
        std::env::set_var(k, v);
    }
    let manifest = owner_manifest(
        &f,
        &path,
        &id,
        "gs://private/unsure-archive-20261228/linux/test/payload.bin#42",
    );
    let mut run = handoff_run(&f, &path);
    run.load_handoff(&manifest).unwrap();
    run.hooks.after_stage = Box::new(|_, item| {
        fs::write(
            item.join("payload.bin"),
            b"changed after owner verification",
        )
        .unwrap();
    });
    let report = scratch_expired::sweep(&run).unwrap();
    assert!(report.removed.is_empty());
    assert!(path.exists(), "changed content must be restored");
    assert_eq!(
        fs::read(path.join("payload.bin")).unwrap(),
        b"changed after owner verification"
    );
    for k in ["DISKM_MAGICIAN_CONFIG", "DISK_MAGICIAN_STATE_DIR"] {
        std::env::remove_var(k);
    }
}

fn set_old(path: &Path, ns: i64) {
    let time = UNIX_EPOCH + Duration::from_nanos(ns as u64);
    fs::File::open(path).unwrap().set_modified(time).unwrap();
}

fn owner(pid: u32) -> ProcessOwner {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let fields: Vec<_> = stat[stat.rfind(')').unwrap() + 1..]
            .split_whitespace()
            .collect();
        return ProcessOwner {
            pid,
            uid: fs::metadata(format!("/proc/{pid}")).unwrap().uid(),
            host_boot_id: Some(format!(
                "linux:{}",
                fs::read_to_string("/proc/sys/kernel/random/boot_id")
                    .unwrap()
                    .trim()
            )),
            started: format!("linux:{}", fields[19]),
            command: fs::read_to_string(format!("/proc/{pid}/comm"))
                .unwrap()
                .trim()
                .into(),
        };
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "uid=,lstart=,comm="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let mut f = text.split_whitespace();
        let uid = f.next().unwrap().parse().unwrap();
        let started = f.by_ref().take(5).collect::<Vec<_>>().join(" ");
        return ProcessOwner {
            pid,
            uid,
            host_boot_id: None,
            started: format!("macos:{started}"),
            command: f.collect::<Vec<_>>().join(" "),
        };
    }
}

fn exited_owner() -> ProcessOwner {
    let child = Command::new("sleep").arg("30").spawn().unwrap();
    let owner = owner(child.id());
    kill_child(child);
    owner
}

fn kill_child(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn old_failed_and_handoff_held_evidence_expires_after_complete_refresh() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    for (label, reason) in [
        ("failed", "producer_failed"),
        ("handoff", "handoff_required"),
    ] {
        let f = Fixture::new(label);
        std::env::set_var("DISK_MAGICIAN_STATE_DIR", &f.state);
        let (path, id) = f.bundle(label, exited_owner(), OLD_NS);
        f.hold_journal(&path, &id, reason, OLD_NS);
        let report = f.refresh_and_sweep(&path);
        assert_eq!(report.removed.len(), 1, "{reason}: {:?}", report.kept);
        assert!(!path.exists());
    }
    std::env::remove_var("DISK_MAGICIAN_STATE_DIR");
}

#[test]
fn fresh_live_unjournaled_and_manual_holds_remain() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("boundaries");
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &f.state);
    let (fresh, fresh_id) = f.bundle("fresh", exited_owner(), now_ns());
    f.hold_journal(&fresh, &fresh_id, "producer_failed", now_ns());
    let (review, id) = f.bundle("review", exited_owner(), OLD_NS);
    f.hold_journal(&review, &id, "handoff_required", OLD_NS);
    std::env::set_var("REVIEW_PATH", &review);
    let (changed, id) = f.bundle("changed", exited_owner(), OLD_NS);
    f.hold_journal(&changed, &id, "producer_failed", OLD_NS);
    fs::write(changed.join("payload.bin"), b"new content").unwrap();
    let (open, id) = f.bundle("open", exited_owner(), OLD_NS);
    f.hold_journal(&open, &id, "producer_failed", OLD_NS);
    let _reader = fs::File::open(open.join("payload.bin")).unwrap();
    let live = Command::new("sleep").arg("30").spawn().unwrap();
    let (live_path, live_id) = f.bundle("live", owner(live.id()), OLD_NS);
    f.hold_journal(&live_path, &live_id, "producer_failed", OLD_NS);
    let (unlogged, unlogged_id) = f.bundle("unlogged", exited_owner(), OLD_NS);
    let holds_path = f.state.join("evidence-holds.json");
    let mut holds: serde_json::Map<String, Value> =
        serde_json::from_slice(&fs::read(&holds_path).unwrap()).unwrap();
    holds.insert(
        unlogged.to_string_lossy().into_owned(),
        json!(format!("diskm-run:{unlogged_id}")),
    );
    let (manual, _) = f.bundle("manual", exited_owner(), OLD_NS);
    holds.insert(manual.to_string_lossy().into_owned(), json!("manual:keep"));
    fs::write(
        &holds_path,
        serde_json::to_vec(&Value::Object(holds)).unwrap(),
    )
    .unwrap();
    let roots = vec![(
        f.root.to_string_lossy().into_owned(),
        f.root.to_string_lossy().into_owned(),
    )];
    let (_, code) = evidence_holds::refresh(
        Some(&f.state),
        evidence_holds::DEFAULT_QUERY,
        &roots,
        |_| {
            Ok(evidence_holds::Fetched {
                requests: vec![evidence_holds::PullRequest {
                    url: "https://example.test/review".into(),
                    texts: vec![std::env::var("REVIEW_PATH").unwrap()],
                    updated_at: None,
                }],
                partitions: vec![json!({"reported":1,"fetched":1})],
            })
        },
    )
    .unwrap();
    assert_eq!(code, 0);
    std::env::remove_var("REVIEW_PATH");
    let after: evidence_holds::Holds =
        serde_json::from_slice(&fs::read(&holds_path).unwrap()).unwrap();
    for path in [
        &fresh, &live_path, &unlogged, &manual, &open, &changed, &review,
    ] {
        assert!(after.contains_key(path), "lost {}", path.display());
    }
    let mut run = Run::new(
        &f.root,
        fs::metadata(&f.root).unwrap().dev(),
        now_ns() + 86_400_000_000_000,
    );
    run.clean = true;
    run.paths = vec![
        fresh.clone(),
        live_path.clone(),
        unlogged.clone(),
        manual.clone(),
    ];
    run.holds = holds_path;
    run.log = f.state.join("deletions.log");
    run.deadline = Instant::now() + Duration::from_secs(30);
    let report = scratch_expired::sweep(&run).unwrap();
    for path in [&fresh, &live_path, &unlogged, &manual] {
        assert!(path.exists(), "{} was deleted", path.display());
    }
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    kill_child(live);
    std::env::remove_var("DISK_MAGICIAN_STATE_DIR");
}
