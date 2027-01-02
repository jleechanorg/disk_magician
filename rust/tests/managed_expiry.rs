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
            "bucket":"private", "prefix":"diskm/reviewed-media-7d/linux",
            "durable":false, "retention_days":7, "audience_sha256":audience,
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
        "#!/bin/sh\ncase \"$*\" in\n  *projectNumber*) echo '{\"projectNumber\":\"123\"}' ;;\n  *get-ancestors*) echo '[{\"type\":\"project\",\"id\":\"test\"}]' ;;\n  *managed-folders*) echo '[]' ;;\n  *get-iam-policy*) echo '{\"bindings\":[]}' ;;\n  *lifecycle_config*) echo '{\"public_access_prevention\":\"enforced\",\"uniform_bucket_level_access\":true,\"lifecycle_config\":{\"rule\":[{\"action\":{\"type\":\"Delete\"},\"condition\":{\"matchesPrefix\":[\"unrelated/\"] ,\"age\":7}}]}}' ;;\n  *storage\\ cat*) printf 'private evidence' ;;\n  *) exit 1 ;;\nesac\n",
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
            "run":path, "run_key":id,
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
fn owner_handoff_binds_approval_to_the_exact_staged_run() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new("owner-handoff");
    // Model a private receipt outside the registered Scratch mount.
    f.root = f.state.parent().unwrap().join("scratch");
    fs::create_dir(&f.root).unwrap();
    let mut settings = recovery_env(&f, b"private evidence");
    settings.push((
        "DISK_MAGICIAN_STATE_DIR".into(),
        f.state.clone().into_os_string(),
    ));
    let previous: Vec<_> = settings
        .iter()
        .map(|(k, _)| (k, std::env::var_os(k)))
        .collect();
    for (k, v) in &settings {
        std::env::set_var(k, v)
    }
    let uri = "gs://private/unsure-archive-20261228/linux/test/payload.bin#42";
    for scenario in [
        "success",
        "wrong-run",
        "manual",
        "fresh",
        "mutated",
        "new-hold",
        "no-recovery",
        "no-approval",
        "discard-no-approval",
        "lost-backup",
        "revoked",
        "wrong-hash",
    ] {
        let age = if scenario == "fresh" {
            now_ns()
        } else {
            OLD_NS
        };
        let (path, id) = f.bundle(scenario, exited_owner(), age);
        f.hold_journal(&path, &id, "handoff_required", OLD_NS);
        let held = f.state.join("evidence-holds.json");
        if scenario == "manual" {
            fs::write(
                &held,
                serde_json::to_vec(&json!({(path.to_str().unwrap()):"manual:keep"})).unwrap(),
            )
            .unwrap();
        }
        if scenario == "wrong-hash" {
            fs::write(path.join("payload.bin"), b"wrong evidence").unwrap();
            set_old(&path.join("payload.bin"), OLD_NS);
        }
        let manifest = owner_manifest(
            &f,
            &path,
            if scenario == "wrong-run" {
                "run-999-888"
            } else {
                &id
            },
            if matches!(scenario, "no-recovery" | "discard-no-approval") {
                "discard"
            } else {
                uri
            },
        );
        let ack = f
            .state
            .join("owner-clearances")
            .join(format!("{id}.sha256"));
        fs::create_dir_all(ack.parent().unwrap()).unwrap();
        if !matches!(scenario, "no-approval" | "discard-no-approval") {
            fs::write(
                &ack,
                format!(
                    "APPROVED {:x}\n",
                    Sha256::digest(fs::read(&manifest).unwrap())
                ),
            )
            .unwrap();
            fs::set_permissions(&ack, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut run = handoff_run(&f, &path);
        let loaded = run.load_handoff(&manifest);
        if !matches!(
            scenario,
            "success" | "no-approval" | "mutated" | "new-hold" | "lost-backup" | "revoked"
        ) {
            assert!(loaded.is_err(), "{scenario}");
            assert!(path.exists());
            continue;
        }
        loaded.unwrap();
        if scenario == "mutated" {
            run.hooks.after_stage =
                Box::new(|_, item| fs::write(item.join("payload.bin"), b"changed").unwrap());
        }
        if scenario == "new-hold" {
            let target = path.join("payload.bin");
            run.hooks.before_finish = Box::new(move |_| {
                fs::write(
                    &held,
                    serde_json::to_vec(&json!({(target.to_str().unwrap()):"manual:keep"})).unwrap(),
                )
                .unwrap()
            });
        }
        if scenario == "revoked" {
            run.hooks.before_finish = Box::new(move |_| fs::write(&ack, "revoked").unwrap());
        }
        let gcloud = f.state.join("bin/gcloud");
        let script = fs::read(&gcloud).unwrap();
        if scenario == "lost-backup" {
            let cmd = gcloud.clone();
            run.hooks.before_finish =
                Box::new(move |_| fs::write(&cmd, "#!/bin/sh\nexit 1\n").unwrap());
        }
        let report = scratch_expired::sweep(&run).unwrap();
        fs::write(&gcloud, script).unwrap();
        let success = matches!(scenario, "success" | "no-approval");
        assert_eq!(
            report.removed.len(),
            usize::from(success),
            "{scenario} {:?} {:?}",
            report.kept,
            report.deferred
        );
        assert_eq!(path.exists(), !success);
    }
    for (k, v) in previous {
        if let Some(v) = v {
            std::env::set_var(k, v)
        } else {
            std::env::remove_var(k)
        }
    }
    f.root = f.state.parent().unwrap().to_owned();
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
            pgid: None,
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
            pgid: None,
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
fn complete_refresh_releases_old_run_hold_but_not_unbacked_evidence() {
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
        assert!(report.removed.is_empty(), "{reason}: {:?}", report.removed);
        assert!(report
            .kept
            .keys()
            .any(|k| k.contains("private-backup-required")));
        assert!(path.exists());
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

#[test]
fn scheduled_recovery_upload_and_failure_controls() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = Fixture::new("scheduled-auto");
    let original = f.root.clone();
    f.root = original.join("scratch");
    fs::create_dir(&f.root).unwrap();
    let mut settings = recovery_env(&f, b"private evidence");
    settings.push((
        "DISK_MAGICIAN_STATE_DIR".into(),
        f.state.clone().into_os_string(),
    ));
    settings.push((
        "DISK_MAGICIAN_TRIGGER".into(),
        "scratch-expired-timer".into(),
    ));
    settings.push((
        "DISK_MAGICIAN_DELETION_LOG".into(),
        f.state.join("deletions.log").into_os_string(),
    ));
    let previous: Vec<_> = settings
        .iter()
        .map(|(k, _)| (k, std::env::var_os(k)))
        .collect();
    for (k, v) in &settings {
        std::env::set_var(k, v);
    }
    let cloud = f.state.join("bin/gcloud");
    let stub = fs::read_to_string(&cloud)
        .unwrap()
        .replace("unrelated/", "diskm/reviewed-media-7d/")
        .replace(
            "case \"$*\" in",
            r#"dir=$(dirname "$0")
case "$*" in
 "storage objects describe"*) test -f "$dir/object" || exit 1; printf '{"generation":42,"size":%s}' "$(wc -c < "$dir/object")"  ;;
 "storage cp"*) cat > "$dir/object" ;;
 "storage cat"*) if test -f "$dir/fail"; then printf 'tampered';else cat "$dir/object";fi ;;
"#,
        );
    fs::write(&cloud, stub).unwrap();
    let config = f.state.join("config.json");
    for scenario in [
        "fresh",
        "manual",
        "failed",
        "unreviewed",
        "success",
        "build",
        "mixed",
        "private-object",
    ] {
        let age = if scenario == "fresh" {
            now_ns()
        } else {
            now_ns() - 6 * 3600_000_000_000
        };
        let (path, id) = f.bundle(scenario, exited_owner(), age);
        if matches!(scenario, "build" | "private-object" | "mixed") {
            let lp = f.state.join("scratch-runs").join(format!(
                "{:x}.json",
                Sha256::digest(path.as_os_str().as_bytes())
            ));
            let mut lease: Value = serde_json::from_slice(&fs::read(&lp).unwrap()).unwrap();
            lease["kind"] = json!("build");
            fs::write(lp, serde_json::to_vec(&lease).unwrap()).unwrap();
        } else {
            f.hold_journal(&path, &id, "handoff_required", OLD_NS);
        }
        if scenario == "manual" {
            fs::write(
                f.state.join("evidence-holds.json"),
                json!({(path.to_str().unwrap()):"manual:keep"}).to_string(),
            )
            .unwrap();
        }
        let payload = path.strip_prefix(&f.root).unwrap().join("payload.bin");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        cfg["scratch_private_media_offload"]["reviewed"] = json!({(payload.to_str().unwrap()):format!("{:x}",Sha256::digest(b"private evidence"))});
        if matches!(scenario, "private-object" | "mixed") {
            cfg["scratch_private_media_offload"]["reviewed"] = json!({});
            let file = path.join("compiled.o");
            let source = f.state.join("private.c");
            fs::write(
                &source,
                r#"const char private_record[] = "Example patient, private medical notes";"#,
            )
            .unwrap();
            assert!(Command::new("cc")
                .arg("-c")
                .arg(&source)
                .arg("-o")
                .arg(&file)
                .status()
                .unwrap()
                .success());
            if scenario == "private-object" {
                fs::remove_file(path.join("payload.bin")).unwrap();
            }
            set_old(&file, age);
            set_old(&path, age);
        }
        fs::write(&config, cfg.to_string()).unwrap();
        let obj = f.state.join("bin/object");
        let fail = f.state.join("bin/fail");
        if scenario == "failed" {
            fs::write(&fail, []).unwrap();
        }
        if scenario == "unreviewed" {
            let p = path.join("another");
            fs::write(&p, b"private").unwrap();
            set_old(&p, age);
            set_old(&path, age);
        }
        let mut run = handoff_run(&f, &path);
        run.backup_cutoff = Some(now_ns() - 48 * 3600_000_000_000);
        run.build_cutoff = Some(run.cutoff);
        run.paths.clear();
        let report = run.scheduled_sweep().unwrap();
        let success = matches!(scenario, "success" | "build");
        assert_eq!(!path.exists(), success, "{scenario}: {:?}", report.kept);
        assert_eq!(obj.exists(), success || scenario == "failed", "{scenario}");
        if obj.exists() {
            fs::remove_file(obj).unwrap();
        }
        if fail.exists() {
            fs::remove_file(fail).unwrap();
        }
    }
    for (k, v) in previous {
        if let Some(v) = v {
            std::env::set_var(k, v)
        } else {
            std::env::remove_var(k)
        }
    }
    f.root = original;
}

#[test]
fn exact_private_cache_handoff_is_not_a_general_cache_sweep() {
    let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new("exact-cache");
    let env = recovery_env(&f, b"private evidence");
    let root = f.root.join(".cache");
    let path = root.join("review");
    fs::create_dir_all(&path).unwrap();
    let file = path.join("payload.bin");
    let sibling = root.join("untouched");
    fs::write(&sibling, b"sibling").unwrap();
    fs::write(&file, b"private evidence").unwrap();
    let manifest = owner_manifest(
        &f,
        &path,
        "cache-review",
        "gs://private/unsure-archive-20261228/linux/test/payload.bin#42",
    );
    let invoke = |p: &Path, clean: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskm"));
        cmd.envs(env.clone())
            .env("HOME", &f.root)
            .env("DISK_MAGICIAN_STATE_DIR", &f.state)
            .env("DISK_MAGICIAN_DELETION_LOG", f.state.join("ledger"))
            .args(["scratch-sweep", "--expired", "--verified-handoff"])
            .arg(&manifest)
            .arg("--path")
            .arg(p);
        if clean {
            cmd.arg("--clean");
        }
        cmd.output().unwrap()
    };
    let fresh = invoke(&path, true);
    assert!(
        fresh.status.success(),
        "{}",
        String::from_utf8_lossy(&fresh.stderr)
    );
    assert!(file.exists());
    set_old(&file, OLD_NS);
    assert!(!invoke(&root, true).status.success());
    assert!(!invoke(&sibling, true).status.success());
    let preview = invoke(&path, false);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(file.exists());
    fs::write(
        f.state.join("evidence-holds.json"),
        json!({(path.to_str().unwrap()):"manual:KEEP"}).to_string(),
    )
    .unwrap();
    assert!(!invoke(&path, true).status.success());
    fs::write(f.state.join("evidence-holds.json"), "{}").unwrap();
    fs::write(path.join("extra"), b"no backup").unwrap();
    assert!(!invoke(&path, true).status.success());
    assert!(file.exists());
    fs::remove_file(path.join("extra")).unwrap();
    let stages = root.join(".diskm-expired");
    fs::DirBuilder::new().mode(0o700).create(&stages).unwrap();
    let digest = format!("{:x}", Sha256::digest(fs::read(&manifest).unwrap()));
    for (i, phase) in ["staged", "deleting", "removed"].iter().enumerate() {
        let id = format!("2147483647-test-{i}");
        let stage = stages.join(&id);
        fs::create_dir(&stage).unwrap();
        let m = fs::metadata(&path).unwrap();
        let intent = stages.join(format!("{id}.intent"));
        let row = format!(
            "2026-12-31T00:00:00Z\tdiskm-expired\tremove\t1\t{}\t{id}\n",
            path.display()
        );
        let record = json!({"state":if i == 0 {"staged"} else {"deleting"},
            "original":"review","backup_digest":digest,"device":m.dev(),"inode":m.ino(),
            "newest":OLD_NS,"bytes":0,"row":row});
        fs::write(&intent, record.to_string()).unwrap();
        fs::rename(&path, stage.join("item")).unwrap();
        if *phase == "removed" {
            fs::remove_dir_all(stage.join("item")).unwrap();
        }
        let _ = invoke(&path, false);
        assert!(intent.exists() && !path.exists());
        let result = invoke(&path, true);
        assert!(!intent.exists(), "{result:?}");
        let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(receipt["report"]["removed"], json!([]));
        assert_eq!(receipt["report"]["interrupted"], json!([id]));
        if *phase == "removed" {
            assert!(fs::read_to_string(f.state.join("ledger"))
                .unwrap()
                .contains(&id));
            fs::create_dir(&path).unwrap();
            fs::write(&file, b"private evidence").unwrap();
            set_old(&file, OLD_NS);
        } else {
            assert_eq!(fs::read(&file).unwrap(), b"private evidence");
        }
    }
    let clean = invoke(&path, true);
    assert!(!path.exists(), "{clean:?}");
    assert!(sibling.exists());
    assert!(fs::read_to_string(f.state.join("ledger"))
        .unwrap()
        .contains(path.to_str().unwrap()));
}
