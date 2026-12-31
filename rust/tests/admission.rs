use serde_json::Value;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

struct Fixture {
    root: PathBuf,
    scratch: PathBuf,
    home: PathBuf,
    state: PathBuf,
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
        let root = base.join(format!("diskm-adm-{}-{name}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("scratch")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("repo")).unwrap();
        let root = root.canonicalize().unwrap();
        let scratch = root.join("scratch");
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        fs::create_dir_all(state.join("volumes")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(state.join("volumes"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("config.json"),
            serde_json::json!({
                "volumes": {"classes": {"scratch": {
                    "name": "diskm-scratch",
                    "mountpoint": scratch,
                    "quota_gb": 1
                }}}
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            state.join("volumes/registry.json"),
            serde_json::json!({
                "schema_version": 1,
                "volumes": {"scratch": {
                    "state": "active",
                    "mountpoint": scratch,
                    "quota_bytes": 1u64 << 30,
                    "class": "scratch",
                    "name": "diskm-scratch"
                }}
            })
            .to_string(),
        )
        .unwrap();
        // Keep fixtures out of the real host state and deletion logs.
        Self {
            root,
            scratch,
            home,
            state,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(DISKM);
        cmd.args(args)
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_CONFIG", self.root.join("config.json"))
            .env(
                "DISK_MAGICIAN_DELETION_LOG",
                self.root.join("deletions.log"),
            )
            .env_remove("DISKM_HOST_OPERATIONS")
            .env_remove("DISKM_MANAGED_RUN");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_job(&self, purpose: &str, budget: u64, child: &str) -> Output {
        let budget_s = budget.to_string();
        let repo = self.root.join("repo");
        self.run(&[
            "run",
            "--repo",
            repo.to_str().unwrap(),
            "--purpose",
            purpose,
            "--kind",
            "build",
            "--budget-bytes",
            &budget_s,
            "--",
            "/bin/sh",
            "-c",
            child,
        ])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn parse_lines(out: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

#[test]
fn wrapped_write_receives_output_root_and_room() {
    let fx = Fixture::new("basic");
    let out = fx.run_job(
        "basic",
        50 << 20,
        "printf '%s' \"$OUTPUT_ROOT\" > \"$OUTPUT_ROOT/result\"",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let rows = parse_lines(&out);
    let admitted = rows
        .iter()
        .find(|r| r["event"] == "admitted")
        .expect("admitted receipt");
    let root = PathBuf::from(admitted["root"].as_str().unwrap());
    assert!(root.starts_with(fx.scratch.join("runs")));
    assert_eq!(
        fs::read_to_string(root.join("result")).unwrap(),
        root.to_string_lossy()
    );
    assert!(rows.iter().any(|r| r["event"] == "finished"));
}

#[test]
fn zero_budget_and_missing_mount_refuse_before_spawn() {
    let fx = Fixture::new("refuse");
    let marker = fx.root.join("marker");
    let cmd = format!("touch '{}'", marker.display());
    let out = fx.run_job("zero", 0, &cmd);
    assert_eq!(out.status.code(), Some(75));
    assert!(!marker.exists());
    let rows = parse_lines(&out);
    assert_eq!(rows[0]["reason"], "budget_required");

    // Remove the registered mount identity and expect refusal, not writes.
    let fx2 = Fixture::new("mount");
    fs::remove_file(fx2.state.join("volumes/registry.json")).unwrap();
    let marker2 = fx2.root.join("marker");
    let cmd2 = format!("touch '{}'", marker2.display());
    let out2 = fx2.run_job("nomount", 10 << 20, &cmd2);
    assert_eq!(out2.status.code(), Some(75), "{out2:?}");
    assert!(!marker2.exists());
    let rows2 = parse_lines(&out2);
    assert_eq!(rows2[0]["reason"], "measurement_failed");
}

#[test]
fn two_simultaneous_jobs_race_for_last_capacity() {
    let fx = Fixture::new("race");
    let free = {
        let stats = {
            let c = std::ffi::CString::new(fx.scratch.to_str().unwrap()).unwrap();
            let mut st = unsafe { std::mem::zeroed::<libc::statvfs>() };
            assert_eq!(unsafe { libc::statvfs(c.as_ptr(), &mut st) }, 0);
            st
        };
        stats.f_bavail as u64 * stats.f_frsize as u64
    };
    // Each of two jobs asks for slightly more than half the remaining
    // post-reserve capacity, so exactly one must fit.
    let reserve = 10u64 << 30;
    let avail = free.saturating_sub(reserve);
    if avail < 200 * 1024 * 1024 {
        eprintln!("skipping tight race: fixture free space too small ({avail} bytes)");
        return;
    }
    let each = avail / 2 + (4 << 20);
    let repo = fx.root.join("repo");
    let each_s = each.to_string();
    let spawn = |purpose: &str| {
        fx.command(&[
            "run",
            "--repo",
            repo.to_str().unwrap(),
            "--purpose",
            purpose,
            "--kind",
            "build",
            "--budget-bytes",
            &each_s,
            "--",
            "/bin/sh",
            "-c",
            "sleep 0.6",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
    };
    let a = spawn("race-a");
    let b = spawn("race-b");
    let outcomes: Vec<_> = [a, b]
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect();
    let admitted = outcomes
        .iter()
        .filter(|o| parse_lines(o).iter().any(|r| r["event"] == "admitted"))
        .count();
    let deferred = outcomes
        .iter()
        .filter(|o| o.status.code() == Some(75))
        .count();
    assert_eq!(
        admitted,
        1,
        "exactly one request must fit: {:?}",
        outcomes
            .iter()
            .map(|o| (
                o.status.code(),
                String::from_utf8_lossy(&o.stderr).to_string()
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(deferred, 1);
    let deferred_rows = outcomes
        .iter()
        .find(|o| o.status.code() == Some(75))
        .map(parse_lines)
        .unwrap();
    let receipt = deferred_rows.last().unwrap();
    assert_eq!(receipt["event"], "deferred");
    assert!(receipt["limiting_resource"]
        .as_str()
        .is_some_and(|r| matches!(r, "apfs_container" | "root" | "scratch")));
    if let Some(pool) = receipt["limiting_pool"].as_object() {
        assert!(pool["remaining_bytes"].as_u64().unwrap() < each);
        assert!(receipt["shortfall_bytes"].as_u64().unwrap() > 0);
    }
    // After both finish, no active claims remain.
    let out = fx.run(&["volume", "path", "scratch"]);
    assert!(out.status.success());
    let ledger = fx.state.join("run-admission/ledger.json");
    let value: Value = serde_json::from_slice(&fs::read(ledger).unwrap()).unwrap();
    let active = value["claims"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "active")
        .count();
    assert_eq!(active, 0, "reservations must be released: {value}");
}

#[test]
fn budget_overflow_stops_owned_group_and_keeps_files_for_review() {
    let fx = Fixture::new("overflow");
    let out = fx.run_job(
        "overflow",
        40 * 1024,
        "head -c 1048576 /dev/zero > \"$OUTPUT_ROOT/big\"; sleep 5",
    );
    assert_eq!(
        out.status.code(),
        Some(74),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = parse_lines(&out);
    let finished = rows.iter().find(|r| r["event"] == "finished").unwrap();
    assert_eq!(finished["result"], "abandoned");
    assert_eq!(finished["reason"], "output_budget_exceeded");
    let root = PathBuf::from(finished["root"].as_str().unwrap());
    assert!(root.exists(), "overflow output remains for review");
    assert!(fs::metadata(root.join("big")).unwrap().blocks() * 512 > 40 * 1024);
}

#[test]
fn nested_run_shares_budget_and_never_reserves_again() {
    let fx = Fixture::new("nested");
    let bin = DISKM;
    let script = format!(
        "OUTPUT=$(printf '%s' \"$OUTPUT_ROOT\"); \"{bin}\" run --repo \"$DISKM_REPO\" --purpose nested --kind build --budget-bytes 1048576 -- /bin/sh -c 'printf %s \"$OUTPUT_ROOT\" > \"$OUTPUT_ROOT/nested-result\"' 2>\"$OUTPUT_ROOT/nested-receipt.jsonl\"; echo $? > \"$OUTPUT_ROOT/nested-status\"; printf '%s' \"$OUTPUT_ROOT\" > \"$OUTPUT_ROOT/parent-seen\""
    );
    let out = fx.run_job("outer", 60 << 20, &script);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = parse_lines(&out);
    let admitted = rows.iter().find(|r| r["event"] == "admitted").unwrap();
    let root = PathBuf::from(admitted["root"].as_str().unwrap());
    let status = fs::read_to_string(root.join("nested-status")).unwrap();
    assert_eq!(status.trim(), "0");
    let nested_receipt = fs::read_to_string(root.join("nested-receipt.jsonl")).unwrap();
    let nested: Value = serde_json::from_str(nested_receipt.lines().next().unwrap()).unwrap();
    assert_eq!(nested["event"], "nested");
    assert_eq!(nested["reason"], "nested_run_shared_budget");
    let nested_result_root = fs::read_to_string(root.join("nested-result")).unwrap();
    assert_eq!(
        PathBuf::from(&nested_result_root),
        root,
        "nested child uses parent OUTPUT_ROOT"
    );
    let parent_seen = fs::read_to_string(root.join("parent-seen")).unwrap();
    assert_eq!(parent_seen, root.to_string_lossy());
}

#[test]
fn interrupted_supervisor_marks_claim_and_releases_reservation() {
    let fx = Fixture::new("interrupt");
    let repo = fx.root.join("repo");
    let budget = (30u64 << 20).to_string();
    let mut child = fx
        .command(&[
            "run",
            "--repo",
            repo.to_str().unwrap(),
            "--purpose",
            "interrupt",
            "--kind",
            "build",
            "--budget-bytes",
            &budget,
            "--",
            "/bin/sh",
            "-c",
            "sleep 30",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until admitted claim is published.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut admitted = false;
    while std::time::Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(fx.state.join("run-admission/ledger.json")) {
            if text.contains("\"status\": \"active\"") {
                admitted = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(admitted, "claim never became active");
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let out = child.wait_with_output().unwrap();
    let rows = parse_lines(&out);
    let finished = rows.iter().find(|r| r["event"] == "finished");
    assert!(
        finished.is_some(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(finished.unwrap()["reason"], "interrupted");
    let ledger: Value =
        serde_json::from_slice(&fs::read(fx.state.join("run-admission/ledger.json")).unwrap())
            .unwrap();
    assert!(ledger["claims"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["status"] != "active"));
}

#[test]
fn stale_claim_with_reused_pid_is_reconciled() {
    let fx = Fixture::new("reconcile");
    // First valid job leaves ledger history.
    let out = fx.run_job("first", 20 << 20, "true");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Inject a dead/interrupted active claim that claims the current pid but a
    // wrong start identity (PID reuse), with a large commitment.
    let ledger_path = fx.state.join("run-admission/ledger.json");
    let mut ledger: Value = serde_json::from_slice(&fs::read(&ledger_path).unwrap()).unwrap();
    let fake = serde_json::json!({
        "id": "run-dead-reused",
        "generation": "g",
        "process": {"pid": std::process::id(), "start": "not-the-real-start", "boot_id": null, "uid": unsafe { libc::getuid() }, "pgid": null},
        "scratch_root": fx.scratch,
        "root": fx.scratch.join("runs/never"),
        "build_root": null, "root_dev": 0, "root_ino": 0, "build_dev": null, "build_ino": null,
        "budget_bytes": 1u64 << 40, "consumed_bytes": 0, "kind": "build", "purpose": "stale",
        "repo": fx.root.join("repo"), "heavy": false, "test_suite": false, "memory_bytes": 0,
        "maintenance": false, "parallelism": 1, "started_epoch": 0.0, "status": "active"
    });
    ledger["claims"].as_array_mut().unwrap().push(fake);
    fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    let out = fx.run_job("after", 20 << 20, "true");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let updated: Value = serde_json::from_slice(&fs::read(&ledger_path).unwrap()).unwrap();
    let stale = updated["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "run-dead-reused")
        .unwrap();
    assert_eq!(stale["status"], "interrupted");
}

#[test]
fn surviving_child_stays_accounted_after_supervisor_crash() {
    let fx = Fixture::new("orphan");
    let repo = fx.root.join("repo");
    let budget = (30u64 << 20).to_string();
    // Supervisor spawns a child that keeps writing after we kill the supervisor.
    let mut supervisor = fx
        .command(&[
            "run",
            "--repo",
            repo.to_str().unwrap(),
            "--purpose",
            "orphan",
            "--kind",
            "build",
            "--budget-bytes",
            &budget,
            "--",
            "/bin/sh",
            "-c",
            "sleep 1; head -c 1048576 /dev/zero > \"$OUTPUT_ROOT/orphan-file\"; sleep 8",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut root = None;
    while std::time::Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(fx.state.join("run-admission/ledger.json")) {
            if text.contains("\"status\": \"active\"") {
                if let Some(ledger) = serde_json::from_str::<Value>(&text).ok() {
                    if let Some(active) = ledger["claims"]
                        .as_array()
                        .and_then(|a| a.iter().find(|c| c["status"] == "active"))
                    {
                        if active["child_pgid"].as_u64().is_some() {
                            root = active["root"].as_str().map(PathBuf::from);
                            if root.is_some() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let root = root.expect("active claim and output root");
    // Kill supervisor only (not the process group), leaving the child alive.
    unsafe {
        libc::kill(supervisor.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = supervisor.wait();
    // Wait for child to write.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !root.join("orphan-file").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        root.join("orphan-file").exists(),
        "child should continue writing"
    );
    // A new admission must reconcile: surviving child keeps commitment charged
    // (deferred) rather than retaining a departed writer forever.
    let each = (25u64 << 30).to_string();
    let out = fx.run(&[
        "run",
        "--repo",
        repo.to_str().unwrap(),
        "--purpose",
        "after-orphan",
        "--kind",
        "build",
        "--budget-bytes",
        &each,
        "--",
        "/bin/true",
    ]);
    // With a 30 MiB commitment from the surviving writer, a 25 GiB request can
    // only fit if the host has huge free space; assert either deferred due to
    // commitments, or admitted only when remaining after commitments fits.
    let rows = parse_lines(&out);
    if out.status.code() == Some(75) {
        assert!(rows.last().unwrap()["event"] == "deferred");
    } else {
        let receipt = rows.iter().find(|r| r["event"] == "admitted").unwrap();
        let commitments = receipt["commitments"]["disk"].as_array().unwrap();
        assert!(
            commitments.iter().any(|c| {
                let v = c["commitments_bytes"].as_u64().unwrap();
                v > 0 && v <= 30 << 20
            }),
            "surviving child commitment must stay charged: {commitments:?}"
        );
    }
    // Clean up the fixture's orphan child (owned by the fixture).
    let ledger: Value =
        serde_json::from_slice(&fs::read(fx.state.join("run-admission/ledger.json")).unwrap())
            .unwrap();
    let orphan_claim = ledger["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["purpose"] == "orphan")
        .unwrap()
        .clone();
    if let Some(pid) = orphan_claim["process"]["pid"].as_u64() {
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    // Wait for the surviving writer to exit, then a later admission reconciles it away.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if let Some(pid) = orphan_claim["child_pgid"].as_u64() {
            let alive = unsafe { libc::kill(-(pid as libc::pid_t), 0) } == 0;
            if !alive {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let out = fx.run_job("reconcile", 20 << 20, "true");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let updated: Value =
        serde_json::from_slice(&fs::read(fx.state.join("run-admission/ledger.json")).unwrap())
            .unwrap();
    let reconciled = updated["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["purpose"] == "orphan")
        .unwrap();
    assert_ne!(
        reconciled["status"], "active",
        "departed writer must not stay active forever"
    );
}

#[test]
fn output_root_uses_registered_scratch_and_ledger_is_private() {
    let fx = Fixture::new("private");
    let out = fx.run_job("priv", 20 << 20, "true");
    assert_eq!(out.status.code(), Some(0));
    let ledger_dir = fx.state.join("run-admission");
    let meta = fs::metadata(&ledger_dir).unwrap();
    assert_eq!(meta.mode() & 0o077, 0);
    let ledger = fs::metadata(ledger_dir.join("ledger.json")).unwrap();
    assert_eq!(ledger.mode() & 0o077, 0);
}

#[test]
fn evidence_handoff_without_verified_private_bucket_holds_and_never_publishes() {
    let fx = Fixture::new("evidence");
    let repo = fx.root.join("repo");
    let budget = (20u64 << 20).to_string();
    // A production-visible fake env cannot synthesize publication.
    let out = fx
        .command(&[
            "run",
            "--repo",
            repo.to_str().unwrap(),
            "--purpose",
            "ev",
            "--kind",
            "evidence",
            "--budget-bytes",
            &budget,
            "--publish-sanitized",
            "proof.txt",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ok' > \"$OUTPUT_ROOT/proof.txt\"",
        ])
        .env("DISKM_HANDOFF_STUB", "1")
        .env_remove("DISKM_PRIVATE_RECOVERY_BUCKET")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(74), "{stderr}");
    let rows = parse_lines(&out);
    assert!(rows.iter().all(|r| r["event"] != "published"), "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r["event"] == "held" && r["reason"] == "handoff_failed"),
        "{rows:?}"
    );
    // Public bucket name is rejected even if configured.
    let out = fx
        .command(&[
            "run",
            "--repo",
            repo.to_str().unwrap(),
            "--purpose",
            "ev2",
            "--kind",
            "evidence",
            "--budget-bytes",
            &budget,
            "--publish-sanitized",
            "proof.txt",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ok' > \"$OUTPUT_ROOT/proof.txt\"",
        ])
        .env("DISKM_PRIVATE_RECOVERY_BUCKET", "wa-test-evidence")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(74),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = parse_lines(&out);
    assert!(rows.iter().all(|r| r["event"] != "published"), "{rows:?}");
    // Archive requires every regular file listed; extra file retains run with no
    // premature clearance manifest.
    let out = fx
        .command(&[
            "run",
            "--repo",
            repo.to_str().unwrap(),
            "--purpose",
            "arch",
            "--kind",
            "evidence",
            "--budget-bytes",
            &budget,
            "--archive-and-release-sanitized",
            "listed.txt",
            "--",
            "/bin/sh",
            "-c",
            "printf 'a' > \"$OUTPUT_ROOT/listed.txt\"; printf 'b' > \"$OUTPUT_ROOT/extra.txt\"",
        ])
        .env("DISKM_PRIVATE_RECOVERY_BUCKET", "private-test-bucket")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(74),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = parse_lines(&out);
    assert!(rows
        .iter()
        .any(|r| r["event"] == "held" && r["reason"] == "archive_pending"));
    let clearances = fx.state.join("owner-clearances");
    if clearances.is_dir() {
        for entry in fs::read_dir(clearances).unwrap().flatten() {
            if entry.file_name().to_string_lossy().ends_with(".json") {
                panic!(
                    "clearance manifest was published before verified upload: {:?}",
                    entry.path()
                );
            }
        }
    }
}
