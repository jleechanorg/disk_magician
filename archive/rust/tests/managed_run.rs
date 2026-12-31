//! Contract checks for the managed `diskm run` launcher.
//!
//! Harness state is isolated under `OUTPUT_ROOT` when set, with the established
//! CI temp fallback. Production run output must remain on registered Scratch.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

struct Fixture {
    root: PathBuf,
    state: PathBuf,
    output_root: Option<PathBuf>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let output_root = std::env::var_os("OUTPUT_ROOT").map(PathBuf::from);
        let base = output_root.clone().unwrap_or_else(std::env::temp_dir);
        assert!(base.is_absolute());
        let root = base.join(format!(
            "diskm-managed-run-{}-{name}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        // Mirror the established lease fixture so the real CLI verifies the
        // same registered Scratch identity as the host.
        let registry = PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".disk_magician_state/volumes/registry.json");
        if registry.is_file() {
            fs::create_dir_all(state.join("volumes")).unwrap();
            fs::copy(registry, state.join("volumes/registry.json")).unwrap();
        }
        if cfg!(target_os = "linux") {
            fs::create_dir_all(state.join("repo/config")).unwrap();
            fs::write(state.join("repo/config/config.json"), "{}").unwrap();
        }
        Self {
            root,
            state,
            output_root,
        }
    }

    fn invoke(&self, purpose: &str, budget: Option<u64>, child: &str) -> Output {
        self.invoke_kind(purpose, budget, "build", child)
    }

    fn invoke_kind(&self, purpose: &str, budget: Option<u64>, kind: &str, child: &str) -> Output {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("rust manifest has repository root");
        let mut command = Command::new(DISKM);
        command
            .arg("run")
            .arg("--repo")
            .arg(repo)
            .arg("--purpose")
            .arg(purpose)
            .arg("--kind")
            .arg(kind);
        if let Some(bytes) = budget {
            command.arg("--budget-bytes").arg(bytes.to_string());
        }
        command
            .arg("--receipt-fd")
            .arg("1")
            .arg("--")
            .arg("/bin/sh")
            .arg("-c")
            .arg(child)
            .env("DISKM_JOB_ID", format!("test-{purpose}"))
            .env("DISKM_TEST_ROOT", &self.root)
            .env("DISKM_BIN", DISKM)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state);
        if cfg!(target_os = "linux") {
            command.env("DISK_MAGICIAN_STATE_REPO", self.state.join("repo"));
        }
        command.output().unwrap()
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn registered_root(&self) -> Option<PathBuf> {
        let mut cmd = Command::new(DISKM);
        cmd.arg("scratch-dir")
            .env("DISK_MAGICIAN_STATE_DIR", &self.state);
        if cfg!(target_os = "linux") {
            cmd.env("DISK_MAGICIAN_STATE_REPO", self.state.join("repo"));
        }
        let output = cmd.output().unwrap();
        if !output.status.success() {
            return None;
        }
        let root = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
            .canonicalize()
            .unwrap();
        // The legacy directory helper deliberately falls back on unregistered hosts.
        (root != Path::new("/tmp").canonicalize().unwrap()).then_some(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn receipt_records(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn json_values(output: &Output) -> Vec<Value> {
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .filter_map(Result::ok)
        .collect()
}

#[test]
fn managed_run_exports_leased_output_and_finishes_successful_child() {
    let fixture = Fixture::new("success");
    let registered_root = fixture.registered_root();
    let child = r#"test -n "$OUTPUT_ROOT" && test "$OUTPUT_ROOT" != "$DISKM_TEST_ROOT" && test ! -e "$DISKM_RECORD_FILE" && printf '%s\n' '{"event":"producer"}' > "$DISKM_RECORD_FILE" && printf '%s\n' "$$" > "$OUTPUT_ROOT/child.pid" && "$DISKM_BIN" scratch-lease "$OUTPUT_ROOT""#;
    let output = fixture.invoke("success", Some(1_000_000_000), child);

    if registered_root.is_none() {
        assert_eq!(output.status.code(), Some(75));
        return;
    }
    assert!(
        output.status.success(),
        "status={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let records = receipt_records(&output);
    assert_eq!(records.last().unwrap()["channels"]["record"], true);
    assert_eq!(
        records.last().unwrap()["channels"]["misplaced_record"],
        false
    );
    let admitted = records
        .iter()
        .find(|record| record["event"] == "admitted")
        .expect("admission receipt");
    let run = PathBuf::from(admitted["root"].as_str().expect("leased run root"));
    let record_file = PathBuf::from(
        admitted["record_file"]
            .as_str()
            .expect("sibling producer record path"),
    );
    assert_eq!(admitted["id"], "test-success");
    let run_key = admitted["run_key"].as_str().expect("unique run key");
    assert!(run_key.starts_with("run-"));
    assert_eq!(record_file.parent(), run.parent());
    assert!(run.is_absolute());
    assert_ne!(run, fixture.root);
    assert!(run.is_dir());
    assert!(run.starts_with(registered_root.unwrap().join("runs")));
    assert!(!record_file.starts_with(&run));
    if let Some(parent_output) = &fixture.output_root {
        assert!(!run.starts_with(parent_output));
    }
    let child_lease = json_values(&output)
        .into_iter()
        .find(|row| row["owner_process_state"] == "live")
        .expect("child observes its active lease");
    assert_eq!(
        record_file.file_name().unwrap().to_string_lossy(),
        format!(
            "{}.records.jsonl",
            child_lease["lease"]["bundle_id"].as_str().unwrap()
        )
    );
    assert_eq!(
        fs::read_to_string(&record_file).unwrap(),
        "{\"event\":\"producer\"}\n"
    );
    assert_eq!(
        child_lease["lease"]["filepath"],
        run.to_string_lossy().as_ref()
    );
    assert!(child_lease["lease"]["owner"]["pid"].as_u64().unwrap_or(0) > 0);
    let finished = records
        .iter()
        .find(|record| record["event"] == "finished")
        .expect("finish receipt");
    assert_eq!(finished["result"], "completed");
    let mut lease = Command::new(DISKM);
    lease
        .arg("scratch-lease")
        .arg(&run)
        .env("DISK_MAGICIAN_STATE_DIR", &fixture.state);
    if cfg!(target_os = "linux") {
        lease.env("DISK_MAGICIAN_STATE_REPO", fixture.state.join("repo"));
    }
    let inspected = lease.output().unwrap();
    assert!(inspected.status.success());
    let finished_lease = json_values(&inspected)
        .into_iter()
        .find(|row| row["lease"]["filepath"] == run.to_string_lossy().as_ref())
        .expect("finished lease row");
    assert_eq!(finished_lease["owner_process_state"], "exited");
    assert_eq!(finished_lease["finish"]["outcome"], "completed");
    // The writer's process group is recorded so liveness can follow it after
    // the supervisor exits instead of judging the run idle.
    let child_pid: u32 = fs::read_to_string(run.join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let group_records: Vec<String> = fs::read_dir(fixture.state.join("scratch-runs"))
        .unwrap()
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension()? == "group").then(|| fs::read_to_string(path).ok())?
        })
        .collect();
    assert!(
        group_records
            .iter()
            .any(|content| content.trim().parse::<u32>().ok() == Some(child_pid)),
        "writer group {child_pid} not recorded: {group_records:?}"
    );
    fs::remove_file(record_file).unwrap();
}

#[test]
fn managed_run_offers_a_lazy_browser_profile_sibling() {
    let fixture = Fixture::new("browser-profile");
    if fixture.registered_root().is_none() {
        let output = fixture.invoke(
            "browser-profile",
            Some(1_000_000_000),
            "test -n \"${DISKM_BROWSER_PROFILE_DIR:-}\"",
        );
        assert_eq!(output.status.code(), Some(75));
        return;
    }
    let child = r#"
set -eu
test -n "$OUTPUT_ROOT"
expected="${OUTPUT_ROOT}.browser-profile"
test "$DISKM_BROWSER_PROFILE_DIR" = "$expected"
test ! -e "$DISKM_BROWSER_PROFILE_DIR"
mkdir -p "$DISKM_BROWSER_PROFILE_DIR/Default/Network"
printf '%s' browser-state > "$DISKM_BROWSER_PROFILE_DIR/Default/Network/Cookies"
"#;
    let output = fixture.invoke("browser-profile", Some(1_000_000_000), child);
    assert!(
        output.status.success(),
        "status={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let records = receipt_records(&output);
    assert_eq!(records.last().unwrap()["channels"]["profile"], true);
    assert_eq!(
        records.last().unwrap()["channels"]["misplaced_profile"],
        false
    );
    let admitted = records
        .iter()
        .find(|record| record["event"] == "admitted")
        .expect("admission receipt");
    let root = PathBuf::from(admitted["root"].as_str().unwrap());
    let profile = root.with_file_name(format!(
        "{}.browser-profile",
        root.file_name().unwrap().to_string_lossy()
    ));
    assert_eq!(
        fs::read(profile.join("Default/Network/Cookies")).unwrap(),
        b"browser-state"
    );
}

#[test]
fn managed_run_refuses_missing_budget_before_starting_child() {
    let fixture = Fixture::new("missing-budget");
    let marker = fixture.marker("must-not-start");
    let child = format!("printf started > '{}'", marker.display());
    let output = fixture.invoke("missing-budget", None, &child);

    assert_eq!(output.status.code(), Some(75));
    assert!(!marker.exists());
    let records = receipt_records(&output);
    assert!(records
        .iter()
        .any(|record| { record["event"] == "deferred" && record["reason"] == "budget_required" }));
}

#[test]
fn managed_run_refuses_budget_larger_than_available_capacity() {
    let fixture = Fixture::new("over-capacity");
    let marker = fixture.marker("must-not-start");
    let child = format!("printf started > '{}'", marker.display());
    let output = fixture.invoke("over-capacity", Some(u64::MAX), &child);

    assert_eq!(output.status.code(), Some(75));
    assert!(!marker.exists());
    if fixture.registered_root().is_some() {
        assert!(receipt_records(&output)
            .iter()
            .any(|record| record["event"] == "deferred" && record["reason"] == "capacity"));
    }
}

#[test]
fn managed_run_records_failed_child_and_closes_its_lease() {
    let fixture = Fixture::new("failed-child");
    if fixture.registered_root().is_none() {
        let output = fixture.invoke(
            "failed-child",
            Some(1_000_000_000),
            "printf unexpected-start > \"$DISKM_TEST_ROOT/child-started\"",
        );
        assert_eq!(output.status.code(), Some(75));
        assert!(!fixture.marker("child-started").exists());
        return;
    }
    let output = fixture.invoke("failed-child", Some(1_000_000_000), "exit 23");

    assert_eq!(output.status.code(), Some(23));
    let records = receipt_records(&output);
    assert!(records.iter().any(|record| record["event"] == "admitted"));
    assert!(records.iter().any(|record| {
        record["event"] == "finished"
            && record["result"] == "abandoned"
            && record["child_status"] == 23
    }));
}

#[test]
fn managed_evidence_hold_uses_the_unique_run_key() {
    let fixture = Fixture::new("evidence-hold");
    let output = fixture.invoke_kind("evidence-hold", Some(1_000_000_000), "evidence", "exit 23");
    if fixture.registered_root().is_none() {
        assert_eq!(output.status.code(), Some(75));
        return;
    }

    let records = receipt_records(&output);
    let admitted = records
        .iter()
        .find(|record| record["event"] == "admitted")
        .expect("admission receipt");
    let held = records
        .iter()
        .find(|record| record["event"] == "held")
        .expect("held receipt");
    let run_key = admitted["run_key"].as_str().unwrap();
    assert_eq!(held["id"], "test-evidence-hold");
    assert_eq!(held["run_key"], run_key);
    let holds: Value =
        serde_json::from_slice(&fs::read(fixture.state.join("evidence-holds.json")).unwrap())
            .unwrap();
    assert_eq!(
        holds[admitted["root"].as_str().unwrap()],
        format!("diskm-run:{run_key}")
    );
}

#[test]
fn managed_run_stops_a_live_writer_before_it_can_finish_over_budget() {
    let fixture = Fixture::new("live-growth");
    if fixture.registered_root().is_none() {
        return;
    }
    let output = fixture.invoke(
        "live-growth",
        Some(1024 * 1024),
        r#"sleep 1
           dd if=/dev/zero of="$OUTPUT_ROOT/burst" bs=1048576 count=3 2>/dev/null || exit 1
           sleep 4
           touch "$DISKM_TEST_ROOT/survived""#,
    );
    assert_eq!(output.status.code(), Some(74), "{output:?}");
    assert!(!fixture.marker("survived").exists());
}

#[test]
fn managed_run_denies_final_output_over_budget() {
    let fixture = Fixture::new("oversize");
    if fixture.registered_root().is_none() {
        return;
    }
    let output = fixture.invoke(
        "oversize",
        Some(1),
        r#"printf oversized > "$OUTPUT_ROOT/payload""#,
    );
    assert_eq!(output.status.code(), Some(74), "{output:?}");
    assert!(receipt_records(&output)
        .iter()
        .any(|r| r["reason"] == "output_budget_exceeded" && r["result"] == "abandoned"));
}

#[test]
fn managed_run_counts_lazy_sibling_record_toward_output_budget() {
    let fixture = Fixture::new("record-over-budget");
    if fixture.registered_root().is_none() {
        return;
    }
    let output = fixture.invoke(
        "record-over-budget",
        Some(1),
        r#"test ! -e "$DISKM_RECORD_FILE" && printf '{"event":"producer"}\n' > "$DISKM_RECORD_FILE""#,
    );
    assert_eq!(output.status.code(), Some(74), "{output:?}");
    let admitted = receipt_records(&output)
        .into_iter()
        .find(|row| row["event"] == "admitted")
        .expect("admission receipt");
    let record = PathBuf::from(admitted["record_file"].as_str().unwrap());
    let run = PathBuf::from(admitted["root"].as_str().unwrap());
    assert_eq!(record.parent(), run.parent());
    assert!(record.is_file());
    fs::remove_file(record).unwrap();
}

#[test]
fn evidence_build_shares_budget_but_finishes_before_handoff() {
    let fixture = Fixture::new("split-build");
    if fixture.registered_root().is_none() {
        return;
    }
    let child = r#"test "$OUTPUT_ROOT" != "$DISKM_BUILD_ROOT" &&
        test "$CARGO_TARGET_DIR" = "$DISKM_BUILD_ROOT/target" &&
        mkdir "$CARGO_TARGET_DIR" &&
        printf artifact > "$CARGO_TARGET_DIR/object" &&
        printf proof > "$OUTPUT_ROOT/proof""#;
    for (budget, status, outcome) in [(1_000_000, 0, "completed"), (1, 74, "abandoned")] {
        let output = fixture.invoke_kind("split-build", Some(budget), "evidence", child);
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        let rows = receipt_records(&output);
        let admitted = rows.iter().find(|row| row["event"] == "admitted").unwrap();
        let build = admitted["build_root"].as_str().unwrap();
        assert_ne!(admitted["root"], build);
        let inspected = Command::new(DISKM)
            .args(["scratch-lease", build])
            .env("DISK_MAGICIAN_STATE_DIR", &fixture.state)
            .env("DISK_MAGICIAN_STATE_REPO", fixture.state.join("repo"))
            .output()
            .unwrap();
        assert!(
            json_values(&inspected)
                .iter()
                .any(|row| row["finish"]["outcome"] == outcome),
            "{inspected:?}"
        );
    }
}
