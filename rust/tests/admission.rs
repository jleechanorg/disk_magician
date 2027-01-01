use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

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
            .unwrap_or_else(|| std::env::temp_dir().join("diskm-test"));
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!("adm-{}-{name}-{nonce}", std::process::id()));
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
            scratch,
        }
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(DISKM);
        c.args(args)
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env("DISK_MAGICIAN_CONFIG", self.root.join("config.json"))
            .env_remove("DISKM_HOST_OPERATIONS");
        c
    }
    fn run_job(&self, purpose: &str, budget: &str, child: &str) -> Output {
        self.run_job_kind(purpose, budget, "build", child)
    }
    fn run_job_kind(&self, purpose: &str, budget: &str, kind: &str, child: &str) -> Output {
        let mut command = self.cmd(&[
            "run",
            "--repo",
            self.root.join("scratch").to_str().unwrap(),
            "--purpose",
            purpose,
            "--kind",
            kind,
            "--budget-bytes",
            budget,
            "--",
            "/bin/sh",
            "-c",
            child,
        ]);
        // Respect real host contention. Retry only when the supervisor started no child.
        for _ in 0..10 {
            let out = command.output().unwrap();
            let r = rows(&out);
            if out.status.code() != Some(75)
                || r.len() != 1
                || r[0]["event"] != "deferred"
                || r[0]["reason"] != "cpu_pressure"
            {
                return out;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        panic!("runner never had sufficient CPU idle");
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn rows(out: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[test]
fn zero_budget_and_missing_mount_refuse_without_spawn() {
    let fx = Fixture::new("refuse");
    let marker = fx.root.join("marker");
    let out = fx.run_job("zero", "0", &format!("touch '{}'", marker.display()));
    assert_eq!(
        out.status.code(),
        Some(75),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!marker.exists());
    assert_eq!(rows(&out)[0]["event"], "deferred");
    fs::remove_file(fx.state.join("volumes/registry.json")).unwrap();
    let out = fx.run_job("mount", "1048576", &format!("touch '{}'", marker.display()));
    assert_eq!(out.status.code(), Some(75));
    assert!(!marker.exists());
    assert_eq!(rows(&out)[0]["reason"], "measurement_failed");
}

#[test]
fn evidence_roots_are_both_measured_and_build_root_replacement_is_unreconciled() {
    let fx = Fixture::new("evidence-roots");
    let intact = fx.run_job_kind(
        "evidence-intact",
        "20971520",
        "evidence",
        "printf output > \"$OUTPUT_ROOT/file\"; printf build > \"$DISKM_BUILD_ROOT/file\"",
    );
    assert_eq!(
        intact.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&intact.stderr)
    );
    let intact_rows = rows(&intact);
    let intact_claim = intact_rows
        .iter()
        .find(|row| row["event"] == "admitted")
        .unwrap();
    let output_root = PathBuf::from(intact_claim["root"].as_str().unwrap());
    let build_root = PathBuf::from(intact_claim["build_root"].as_str().unwrap());
    assert_ne!(output_root, build_root);
    let identity = |path: &std::path::Path| {
        use std::os::unix::fs::MetadataExt;
        let m = path.symlink_metadata().unwrap();
        serde_json::json!([m.dev(), m.ino()])
    };
    assert_eq!(intact_claim["identity"], identity(&output_root));
    assert_eq!(intact_claim["build_identity"], identity(&build_root));
    let terminal = &intact_rows.last().unwrap()["claim"];
    assert_eq!(terminal["build_identity"], intact_claim["build_identity"]);
    assert_eq!(fs::read(output_root.join("file")).unwrap(), b"output");
    assert_eq!(fs::read(build_root.join("file")).unwrap(), b"build");

    let replaced = fx.run_job_kind(
        "evidence-replaced-build",
        "20971520",
        "evidence",
        "mv \"$DISKM_BUILD_ROOT\" \"$DISKM_BUILD_ROOT.moved\"; mkdir \"$DISKM_BUILD_ROOT\"",
    );
    assert_eq!(
        replaced.status.code(),
        Some(74),
        "{}",
        String::from_utf8_lossy(&replaced.stderr)
    );
    let replaced_rows = rows(&replaced);
    let finished = replaced_rows
        .iter()
        .find(|row| row["event"] == "finished")
        .unwrap();
    assert_eq!(finished["reason"], "measurement_failed");
    assert_eq!(finished["reconciled"], false);
    let claim = &finished["claim"];
    let replaced_root = PathBuf::from(claim["build_root"].as_str().unwrap());
    assert!(replaced_root.is_dir());
    assert_ne!(claim["build_identity"], identity(&replaced_root));
    assert_eq!(
        claim["build_identity"],
        identity(&replaced_root.with_extension("moved"))
    );
    assert!(PathBuf::from(claim["root"].as_str().unwrap()).is_dir());
}

#[test]
fn run_admits_writes_to_scratch_and_supervises_overflow() {
    let fx = Fixture::new("basic");
    let out = fx.run_job("basic", "20971520", "printf '%s' ok > \"$OUTPUT_ROOT/result\"; printf '%s' \"$DISKM_BUDGET_BYTES\" > \"$OUTPUT_ROOT/budget\"");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = rows(&out);
    let admitted = r.iter().find(|x| x["event"] == "admitted").unwrap();
    let root = PathBuf::from(admitted["root"].as_str().unwrap());
    assert_eq!(admitted["build_identity"], admitted["identity"]);
    assert!(root.starts_with(fx.scratch.join("runs-v2")));
    assert_eq!(fs::read_to_string(root.join("result")).unwrap(), "ok");
    assert_eq!(fs::read_to_string(root.join("budget")).unwrap(), "20971520");
    assert!(r
        .iter()
        .any(|x| x["event"] == "finished" && x["child_status"] == 0));
    // Overrun kills only owned group and exits 74.
    let out = fx.run_job(
        "overflow",
        "65536",
        "head -c 1048576 /dev/zero > \"$OUTPUT_ROOT/big\"; sleep 10",
    );
    assert_eq!(
        out.status.code(),
        Some(74),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = rows(&out);
    assert!(r
        .iter()
        .any(|x| x["event"] == "finished" && x["reason"] == "output_budget_exceeded"));
}

#[test]
fn nested_run_requires_live_parent_claim_and_never_expands_budget() {
    let fx = Fixture::new("nested");
    // Forged env with no active parent claim is refused.
    let out = fx
        .cmd(&[
            "run",
            "--repo",
            fx.root.join("scratch").to_str().unwrap(),
            "--purpose",
            "forge",
            "--kind",
            "build",
            "--budget-bytes",
            "1048576",
            "--",
            "/bin/true",
        ])
        .env("DISKM_MANAGED_RUN", "1")
        .env("DISKM_BUDGET_BYTES", "1048576")
        .env("OUTPUT_ROOT", fx.scratch.join("runs/forged"))
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = rows(&out);
    assert_eq!(r[0]["event"], "deferred");
    // Lean build refuses nested dispatch rather than trusting env or expanding budget.
    let bin = env!("CARGO_BIN_EXE_diskm");
    let script = format!(
        "\"{bin}\" run --repo \"$OUTPUT_ROOT\" --purpose nested --kind build --budget-bytes 1048576 -- /bin/sh -c 'touch \"$OUTPUT_ROOT/nested-child\"' 2>\"$OUTPUT_ROOT/nested.log\"; echo $? > \"$OUTPUT_ROOT/nested.status\""
    );
    let out = fx.run_job("parent", "20971520", &script);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = rows(&out);
    let admitted = r.iter().find(|x| x["event"] == "admitted").unwrap();
    let root = PathBuf::from(admitted["root"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(root.join("nested.status"))
            .unwrap()
            .trim(),
        "75"
    );
    assert!(
        !root.join("nested-child").exists(),
        "nested refusal must not spawn"
    );
    let log = fs::read_to_string(root.join("nested.log")).unwrap();
    let nested: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(nested["reason"], "nested_parent_unverified");
}

#[test]
fn fast_overrun_and_missing_output_are_distinct_failures() {
    let fx = Fixture::new("exit");
    for (script, expected) in [
        (
            r#"head -c 1048576 /dev/urandom > "$OUTPUT_ROOT/big""#,
            "output_budget_exceeded",
        ),
        (
            r#"mv "$OUTPUT_ROOT" "$OUTPUT_ROOT.gone""#,
            "measurement_failed",
        ),
    ] {
        let out = fx.run_job("fast", "65536", script);
        assert_eq!(out.status.code(), Some(74), "{out:?}");
        let events = rows(&out);
        assert_eq!(events.last().unwrap()["reason"], expected, "{events:?}");
    }
}

#[test]
fn unsafe_purpose_and_unsupported_limits_never_spawn() {
    let fx = Fixture::new("hard");
    let marker = fx.root.join("started");
    for (extra, purpose) in [
        (vec!["--require-hard-boundary"], "hard"),
        (vec!["--memory-bytes", "18446744073709551615"], "memory"),
        (vec!["--bogus"], "unknown"),
        (vec![], "../escape"),
        (vec!["--kind", "build"], "duplicate"),
    ] {
        let out = fx
            .cmd(&[
                "run",
                "--repo",
                fx.root.to_str().unwrap(),
                "--purpose",
                purpose,
                "--kind",
                "build",
                "--budget-bytes",
                "1048576",
            ])
            .args(&extra)
            .args(["--", "/usr/bin/touch"])
            .arg(&marker)
            .output()
            .unwrap();
        assert!(!marker.exists(), "{extra:?} {purpose}: {out:?}");
        assert!(!out.status.success());
    }
}

#[test]
fn actual_scratch_capacity_keeps_the_ten_gib_reserve() {
    let fx = Fixture::new("reserve");
    let backing = PathBuf::from(std::env::var("TEST_BACKING_IMAGE").unwrap());
    let free = |path: &std::path::Path| {
        let stat = rustix::fs::statvfs(path).unwrap();
        stat.f_bavail.saturating_mul(stat.f_frsize)
    };
    let available = free(&fx.scratch).min(free(&backing));
    let requested = available.saturating_sub(10_u64 << 30).saturating_add(1);
    let marker = fx.root.join("must-not-start");
    let out = fx.run_job(
        "reserve-boundary",
        &requested.to_string(),
        &format!("touch '{}'", marker.display()),
    );
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert_eq!(rows(&out)[0]["reason"], "insufficient_disk_capacity");
    assert!(!marker.exists(), "request beyond reserve must not spawn");
}

#[test]
fn hard_boundary_refuses_before_a_fast_child_can_start() {
    let fx = Fixture::new("hard-fast");
    let marker = fx.root.join("must-not-start");
    let out = fx
        .cmd(&[
            "run",
            "--repo",
            fx.root.to_str().unwrap(),
            "--purpose",
            "hard-fast",
            "--kind",
            "build",
            "--budget-bytes",
            "1048576",
            "--require-hard-boundary",
            "--",
            "/bin/sh",
            "-c",
        ])
        .arg(format!("touch '{}'", marker.display()))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert_eq!(rows(&out)[0]["reason"], "hard_boundary_unavailable");
    assert!(!marker.exists(), "hard-boundary refusal must precede spawn");
}

#[test]
fn evidence_budget_counts_output_and_build_together() {
    let fx = Fixture::new("evidence-total");
    let out = fx.run_job_kind(
        "evidence-total",
        "65536",
        "evidence",
        "head -c 40960 /dev/zero > \"$OUTPUT_ROOT/output\"; head -c 40960 /dev/zero > \"$DISKM_BUILD_ROOT/build\"",
    );
    assert_eq!(out.status.code(), Some(74), "{out:?}");
    let finished = rows(&out)
        .into_iter()
        .find(|row| row["event"] == "finished")
        .unwrap();
    assert_eq!(finished["reason"], "output_budget_exceeded");
}

#[test]
fn reservations_survive_detached_writers_and_release_when_they_close() {
    let fx = Fixture::new("descendant");
    let program = r#"import os,time
if os.fork()==0:
    os.setsid()
    for fd in (0,1,2): os.close(fd)
    for _ in range(120):
        if os.path.exists(os.environ['OUTPUT_ROOT']+'/stop'): break
        time.sleep(.1)
    os._exit(0)
time.sleep(.3)"#;
    let first = fx.run_job(
        "detached",
        "2415919104",
        &format!("exec python3 -c \"{program}\""),
    );
    assert!(first.status.success(), "{first:?}");
    let root = PathBuf::from(rows(&first)[0]["root"].as_str().unwrap());
    let second = fx.run_job("competing", "2415919104", "exit 1");
    fs::write(root.join("stop"), "").unwrap();
    assert_eq!(second.status.code(), Some(75), "{second:?}");
    assert_eq!(rows(&second)[0]["reason"], "insufficient_disk_capacity");
    let third = fx.run_job("after", "2415919104", "exit 0");
    assert!(third.status.success(), "{third:?}");
}

#[test]
fn failed_measurement_retains_the_reservation() {
    let fx = Fixture::new("failed-probe");
    let out = fx.run_job(
        "lost",
        "2415919104",
        r#"mv "$OUTPUT_ROOT" "$OUTPUT_ROOT.moved""#,
    );
    assert_eq!(out.status.code(), Some(74), "{out:?}");
    let out = fx.run_job("second", "2415919104", "exit 1");
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert_eq!(rows(&out)[0]["reason"], "insufficient_disk_capacity");
}

#[test]
fn concurrent_requests_cannot_both_spend_the_last_capacity() {
    let fx = Fixture::new("race");
    let barrier = std::sync::Barrier::new(2);
    let launch = || {
        barrier.wait();
        fx.run_job("race", "2415919104", "sleep 4")
    };
    let (a, b) = std::thread::scope(|s| {
        let other = s.spawn(launch);
        (launch(), other.join().unwrap())
    });
    let (yes, no) = if a.status.success() { (a, b) } else { (b, a) };
    assert!(yes.status.success(), "{yes:?}");
    assert_eq!(no.status.code(), Some(75), "{no:?}");
    assert_eq!(rows(&no)[0]["reason"], "insufficient_disk_capacity");
}

#[test]
fn actual_traversal_lock_and_memory_measurement_prevent_spawn() {
    use std::os::fd::AsRawFd;
    let fx = Fixture::new("resources");
    let file = fs::File::create_new(fx.state.join("traversal.lock")).unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    for (args, reason) in [
        (vec!["--io-heavy"], "io_busy"),
        (
            vec!["--memory-bytes", "18446744073709551615"],
            "memory_pressure",
        ),
        (vec!["--require-hard-boundary"], "hard_boundary_unavailable"),
    ] {
        let output = fx
            .cmd(&[
                "run",
                "--repo",
                fx.root.to_str().unwrap(),
                "--purpose",
                "busy",
                "--kind",
                "build",
                "--budget-bytes",
                "1048576",
            ])
            .args(args)
            .args(["--", "/bin/false"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(75), "{output:?}");
        assert_eq!(rows(&output)[0]["reason"], reason);
    }
}

#[test]
fn upgrade_preserves_the_existing_host_state_and_scratch_permissions() {
    let fx = Fixture::new("upgrade");
    let old = [fx.state.join("admission"), fx.scratch.join("runs")];
    for dir in &old {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o775)).unwrap();
        fs::write(dir.join("previous"), "untouched").unwrap();
    }
    let out = fx.run_job("upgrade", "1048576", "printf ok > \"$OUTPUT_ROOT/result\"");
    assert!(out.status.success(), "{out:?}");
    let receipt = rows(&out);
    let path = std::path::Path::new(receipt[0]["root"].as_str().unwrap());
    assert!(path.starts_with(&fx.scratch));
    assert_eq!(fs::read(path.join("result")).unwrap(), b"ok");
    for dir in old {
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o775);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(fs::read(dir.join("previous")).unwrap(), b"untouched");
    }
}

#[test]
fn installed_callers_share_one_verified_scratch_resolver() {
    let fx = Fixture::new("consumers");
    for args in [vec!["volume", "path", "scratch"], vec!["scratch-dir"]] {
        let out = fx.cmd(&args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, format!("{}\n", fx.scratch.display()).as_bytes());
    }
    let verify = |p: &std::path::Path| fx.cmd(&["volume", "verify-mount"]).arg(p).output().unwrap();
    let good = verify(&fx.scratch);
    assert!(good.status.success() && good.stdout.is_empty(), "{good:?}");
    assert!(!verify(&fx.home).status.success());
    let sub = fx.scratch.join("mirror-output/project/branch");
    for _ in 0..2 {
        let out = fx
            .cmd(&["scratch-dir", "mirror-output/project/branch"])
            .output()
            .unwrap();
        assert!(out.status.success() && sub.is_dir(), "{out:?}");
        assert_eq!(out.stdout, format!("{}\n", sub.display()).as_bytes());
    }
    std::os::unix::fs::symlink(&fx.home, fx.scratch.join("outside")).unwrap();
    for bad in [
        "../escape",
        "/absolute",
        "outside/escape",
        "nested/../../escape",
        "",
    ] {
        let out = fx.cmd(&["scratch-dir", bad]).output().unwrap();
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{bad}: {out:?}"
        );
    }
    assert!(!fx.home.join("escape").exists());
    assert!(!fx.root.join("escape").exists());
    assert!(
        !fx.scratch.join("nested").exists(),
        "invalid path created a prefix"
    );
    fs::remove_file(fx.state.join("volumes/registry.json")).unwrap();
    for args in [
        vec!["volume", "path", "scratch"],
        vec!["scratch-dir", "never"],
    ] {
        let out = fx.cmd(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(75), "{out:?}");
        assert!(out.stdout.is_empty());
    }
    assert!(!fx.scratch.join("never").exists());
}

#[test]
fn standalone_temp_files_are_unique_private_and_inside_scratch() {
    let fx = Fixture::new("temp");
    let make = |purpose: &str| {
        fx.cmd(&["scratch-temp-file", fx.root.to_str().unwrap(), purpose])
            .output()
            .unwrap()
    };
    let mut names = std::collections::HashSet::new();
    for _ in 0..2 {
        let out = make("agent-note");
        assert!(out.status.success(), "{out:?}");
        let p = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim_end());
        assert!(p.canonicalize().unwrap().starts_with(&fx.scratch));
        assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(names.insert(p));
    }
    assert!(!make("../escape").status.success());
}

#[cfg(target_os = "macos")]
#[test]
fn mac_volume_lookup_works_with_minimal_agent_path_and_binds_uuid() {
    let fx = Fixture::new("minimal-path");
    let reg = fx.state.join("volumes/registry.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&reg).unwrap()).unwrap();
    let entry = &mut doc["volumes"]["scratch"];
    let mount = entry["volume_root"].as_str().unwrap();
    let info = Command::new("/usr/sbin/diskutil")
        .args(["info", mount])
        .output()
        .unwrap();
    assert!(info.status.success());
    let uuid = String::from_utf8(info.stdout)
        .unwrap()
        .lines()
        .find_map(|l| l.trim().strip_prefix("Volume UUID:"))
        .unwrap()
        .trim()
        .to_owned();
    assert!(!uuid.is_empty());
    entry.as_object_mut().unwrap().remove("image_path");
    for (id, expected) in [
        (&*uuid, 0),
        (&uuid[1..], 75),
        ("", 75),
        ("incorrect-volume-uuid", 75),
    ] {
        doc["volumes"]["scratch"]["uuid"] = serde_json::json!(id);
        fs::write(&reg, serde_json::to_vec(&doc).unwrap()).unwrap();
        let out = fx
            .cmd(&["volume", "path", "scratch"])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
    }
}

#[test]
fn record_and_browser_paths_are_isolated_siblings_under_one_budget() {
    let fx = Fixture::new("channels");
    let out = fx.run_job(
        "channels",
        "1048576",
        r#"
        set -eu
        test "$(dirname "$OUTPUT_ROOT")" = "$(dirname "$DISKM_RECORD_FILE")"
        test "$(dirname "$OUTPUT_ROOT")" = "$(dirname "$DISKM_BROWSER_PROFILE_DIR")"
        test "$DISKM_BROWSER_PROFILE_DIR" != "$OUTPUT_ROOT"
        test "$CARGO_TARGET_DIR" = "$DISKM_BUILD_ROOT"
        mkdir -p "$DISKM_BROWSER_PROFILE_DIR"
        printf '{}\n' >> "$DISKM_RECORD_FILE"
        head -c 600000 /dev/urandom > "$OUTPUT_ROOT/output"
        head -c 600000 /dev/urandom > "$DISKM_BROWSER_PROFILE_DIR/cache"
    "#,
    );
    assert_eq!(out.status.code(), Some(74), "{out:?}");
    assert_eq!(
        rows(&out).last().unwrap()["reason"],
        "output_budget_exceeded"
    );
}

#[test]
fn corrupt_terminal_receipt_keeps_only_its_own_commitment() {
    let fx = Fixture::new("damaged-terminal");
    let first = fx.run_job("first", "1048576", "exit 0");
    assert!(first.status.success(), "{first:?}");
    let dir = fx.state.join("admission-v2");
    let id = rows(&first)[0]["id"].as_str().unwrap().to_owned();
    fs::write(dir.join(&id), b"{").unwrap();
    let second = fx.run_job("unrelated", "1048576", "exit 0");
    assert!(second.status.success(), "{second:?}");
    let denied = fx.run_job("too-large", "18446744073709551615", "exit 1");
    assert_eq!(rows(&denied)[0]["reason"], "insufficient_disk_capacity");
    let claims: Value =
        serde_json::from_slice(&fs::read(dir.join("claims.json")).unwrap()).unwrap();
    assert_eq!(claims.as_object().unwrap().len(), 1);
    assert_eq!(claims[&id]["budget"], 1048576);
}
