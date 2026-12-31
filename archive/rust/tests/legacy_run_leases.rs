use diskm_shadow::scratch_expired::{plan, Hooks, Run};
use serde_json::json;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static STATE_ENV: Mutex<()> = Mutex::new(());

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    state: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn fixture(name: &str) -> Fixture {
    let base = std::env::temp_dir().join(format!("diskm-legacy-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let root = base.join("scratch");
    let state = base.join("state");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    Fixture { base, root, state }
}

fn legacy_run(f: &Fixture, id: &str, kind: &str, owner_pid: u32) -> PathBuf {
    let run = f.root.join("runs/20261101/repo").join(id);
    fs::create_dir_all(&run).unwrap();
    fs::write(run.join("out.bin"), "x").unwrap();
    let metadata = fs::metadata(&run).unwrap();
    let record = json!({
        "schema_version": 1,
        "path": run,
        "creator": "scratch-new",
        "kind": kind,
        "owner": {"pid": owner_pid, "start_epoch": 1, "comm": "codex"},
        "owners": [{"pid": owner_pid, "start_epoch": 1, "comm": "codex"}],
        "checkout_dev": metadata.dev(),
        "checkout_ino": metadata.ino(),
        "released_at": null,
    });
    fs::write(
        f.state.join("worktree_leases").join(format!("{id}.json")),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    run
}

fn exited_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

fn plan_run(f: &Fixture, path: &Path) -> diskm_shadow::scratch_expired::Plan {
    let _guard = STATE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &f.state);
    let cutoff = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    let mut run = Run::new(&f.root, fs::metadata(&f.root).unwrap().dev(), cutoff);
    run.build_cutoff = Some(cutoff);
    run.paths = vec![path.to_path_buf()];
    run.holds = f.state.join("evidence-holds.json");
    run.deadline = Instant::now() + std::time::Duration::from_secs(30);
    run.hooks = Hooks {
        open: Box::new(|_, _| Ok(false)),
        ..Hooks::default()
    };
    plan(&run).unwrap()
}

fn kept_reason<'a>(plan: &'a diskm_shadow::scratch_expired::Plan, path: &Path) -> Option<&'a str> {
    plan.kept
        .iter()
        .find(|(candidate, _)| candidate == path)
        .map(|(_, reason)| reason.as_str())
}

#[test]
fn unfinished_legacy_build_with_exited_owner_is_kept() {
    let f = fixture("exited");
    let run = legacy_run(&f, "build-exited", "build", exited_pid());
    let planned = plan_run(&f, &run);
    assert!(!planned.removals.contains(&run));
    assert!(kept_reason(&planned, &run).is_some_and(|reason| reason.contains("unfinished-build")));
}

#[test]
fn legacy_build_run_with_live_owner_is_kept() {
    let f = fixture("live");
    let run = legacy_run(&f, "build-live", "build", std::process::id());
    let planned = plan_run(&f, &run);
    assert!(!planned.removals.contains(&run));
    assert!(
        kept_reason(&planned, &run).is_some_and(|reason| reason.contains("live-or-unknown-owner"))
    );
}

#[test]
fn legacy_evidence_run_is_not_treated_as_a_build() {
    let f = fixture("evidence");
    let run = legacy_run(&f, "evidence-run", "evidence", exited_pid());
    let planned = plan_run(&f, &run);
    assert!(!planned.removals.contains(&run));
    assert!(kept_reason(&planned, &run).is_some());
}

#[test]
fn directory_without_any_lease_remains_eligible_as_ordinary_scratch() {
    let f = fixture("missing");
    let run = f.root.join("runs/20261101/repo/no-lease");
    fs::create_dir_all(&run).unwrap();
    fs::write(run.join("out.bin"), "x").unwrap();
    assert!(plan_run(&f, &run).removals.contains(&run));
}

#[test]
fn replaced_legacy_checkout_does_not_inherit_the_old_record() {
    let f = fixture("replaced");
    let run = legacy_run(&f, "build-replaced", "build", exited_pid());
    let record_path = f.state.join("worktree_leases/build-replaced.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    record["checkout_ino"] = json!(record["checkout_ino"].as_u64().unwrap() + 1);
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(plan_run(&f, &run).removals.contains(&run));
}

#[test]
fn unknown_or_null_legacy_owner_entries_keep_the_run() {
    for (label, extra) in [
        ("unknown", json!({"comm": "codex"})),
        ("null", serde_json::Value::Null),
    ] {
        let f = fixture(label);
        let run = legacy_run(&f, label, "build", exited_pid());
        let record_path = f
            .state
            .join("worktree_leases")
            .join(format!("{label}.json"));
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        record["owners"].as_array_mut().unwrap().push(extra);
        fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
        let planned = plan_run(&f, &run);
        assert!(!planned.removals.contains(&run));
        assert!(kept_reason(&planned, &run)
            .is_some_and(|reason| reason.contains("live-or-unknown-owner")));
    }
}

#[test]
fn legacy_worktree_owner_is_protected_from_build_cleanup() {
    let f = fixture("worktree-kind");
    let run = legacy_run(&f, "wt-exited", "worktree", exited_pid());
    let planned = plan_run(&f, &run);
    assert!(!planned.removals.contains(&run));
    assert!(kept_reason(&planned, &run).is_some());
}

#[test]
fn hidden_lease_files_do_not_change_unfinished_build_retention() {
    let f = fixture("hidden-tmp");
    fs::write(f.state.join("worktree_leases/.lease-aborted.json"), "").unwrap();
    let run = legacy_run(&f, "build-ok", "build", exited_pid());
    let planned = plan_run(&f, &run);
    assert!(!planned.removals.contains(&run));
    assert!(kept_reason(&planned, &run).is_some_and(|reason| reason.contains("unfinished-build")));
}
