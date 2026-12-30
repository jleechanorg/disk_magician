use diskm_shadow::scratch_expired::{sweep, Hooks, Run};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

/// Scratch planning reads the process-wide state-dir variable.
static STATE_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A private state directory plus every run this test allocated.
struct Fixture {
    state: PathBuf,
    runs: Vec<PathBuf>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for run in &self.runs {
            let _ = fs::remove_dir_all(run);
        }
        let _ = fs::remove_dir_all(&self.state);
    }
}

fn fixture(name: &str) -> Fixture {
    let state = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("diskm-lease-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&state);
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    // A host with a registered Scratch volume keeps its registry in the state
    // directory; carry it over so lookups verify the same volume.
    let registry = PathBuf::from(std::env::var_os("HOME").unwrap())
        .join(".disk_magician_state/volumes/registry.json");
    if registry.is_file() {
        fs::create_dir_all(state.join("volumes")).unwrap();
        fs::copy(&registry, state.join("volumes/registry.json")).unwrap();
    }
    if cfg!(target_os = "linux") {
        fs::create_dir_all(state.join("repo/config")).unwrap();
        fs::write(state.join("repo/config/config.json"), "{}").unwrap();
    }
    Fixture {
        state,
        runs: Vec::new(),
    }
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Environment every diskm call in a fixture uses.
fn env(f: &Fixture) -> Vec<(&'static str, PathBuf)> {
    let mut vars = vec![("DISK_MAGICIAN_STATE_DIR", f.state.clone())];
    if cfg!(target_os = "linux") {
        vars.push(("DISK_MAGICIAN_STATE_REPO", f.state.join("repo")));
    }
    vars
}

fn diskm(f: &Fixture, args: &[&str]) -> Output {
    Command::new(DISKM)
        .args(args)
        .envs(env(f))
        .output()
        .unwrap()
}

/// Plans the exact lease with the real expired-sweep policy.
fn in_fixture_env<T>(f: &Fixture, action: impl FnOnce() -> T) -> T {
    let _guard = STATE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (name, value) in env(f) {
        std::env::set_var(name, value);
    }
    action()
}

/// Allocates through a short-lived `sh`, as `$(diskm scratch-new ...)` does,
/// so the recorded owner exits as soon as allocation returns.
fn allocate(f: &mut Fixture, kind: &str, extra: &[&str]) -> PathBuf {
    allocate_named(f, kind, extra, "lease-lifecycle")
}
fn allocate_named(f: &mut Fixture, kind: &str, extra: &[&str], purpose: &str) -> PathBuf {
    let output = Command::new("sh")
        .arg("-c")
        .arg(r#"exec_out=$("$0" scratch-new "$@") || exit $?; printf '%s' "$exec_out""#)
        .arg(DISKM)
        .arg(repo())
        .arg(purpose)
        .arg("--kind")
        .arg(kind)
        .args(extra)
        .envs(env(&*f))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "scratch-new failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    f.runs.push(run.clone());
    run
}

fn lease(f: &Fixture, run: &Path) -> serde_json::Value {
    let output = diskm(f, &["scratch-lease", run.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn verdict(f: &Fixture, run: &Path) -> Result<(), &'static str> {
    let inspection = lease(f, run);
    let root = PathBuf::from(inspection["lease"]["root"].as_str().unwrap());
    let mut sweep = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    sweep.build_cutoff = Some(future_cutoff_ns());
    sweep.system_tmp = inspection["lease"]["kind"] == "temp_file";
    sweep.owner_uid = Some(unsafe { libc::geteuid() });
    sweep.paths = vec![run.to_path_buf()];
    sweep.holds = f.state.join("evidence-holds.json");
    sweep.hooks = Hooks {
        open: Box::new(|_, _| Ok(false)),
        ..Hooks::default()
    };
    in_fixture_env(f, || {
        let planned = diskm_shadow::scratch_expired::plan(&sweep).unwrap();
        if planned.removals.contains(&run.to_path_buf()) {
            return Ok(());
        }
        let reason = planned
            .kept
            .iter()
            .find(|(path, _)| path == run)
            .map(|(_, reason)| reason.as_str())
            .unwrap_or("kept:missing-plan-verdict");
        if reason.contains("producer-still-live") || reason.contains("live-or-unknown-owner") {
            Err("kept:producer-still-live")
        } else if reason.contains("private-backup-required") {
            Err("kept:private-backup-required")
        } else if reason.contains("build-not-ready") {
            Err("kept:build-not-ready")
        } else if reason.contains("protected-bundle-kind") {
            Err("kept:protected-bundle-kind")
        } else {
            Err("kept:protected")
        }
    })
}

fn finish(f: &Fixture, run: &Path, outcome: &str) -> Output {
    diskm(f, &["scratch-finish", run.to_str().unwrap(), outcome])
}

#[test]
fn finish_from_a_different_process_of_the_same_user_succeeds() {
    let mut f = fixture("finish");
    let run = allocate(&mut f, "build", &[]);
    let output = finish(&f, &run, "completed");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let inspected = lease(&f, &run);
    assert_eq!(inspected["finish"]["outcome"], "completed");
    assert!(
        inspected["finish"]["finished_by"].is_object(),
        "{inspected}"
    );
    assert_eq!(verdict(&f, &run), Ok(()));
}

#[test]
fn finish_twice_with_different_outcomes_fails() {
    let mut f = fixture("refinish");
    let run = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &run, "completed").status.success());
    assert!(finish(&f, &run, "completed").status.success());
    assert!(!finish(&f, &run, "abandoned").status.success());
}

#[test]
fn owner_pid_records_the_given_live_process() {
    let mut f = fixture("ownerpid");
    let pid = std::process::id().to_string();
    let run = allocate(&mut f, "build", &["--owner-pid", &pid]);
    assert_eq!(
        lease(&f, &run)["lease"]["owner"]["pid"].as_u64(),
        Some(u64::from(std::process::id()))
    );
}

#[test]
fn owner_pid_rejects_a_missing_process() {
    let f = fixture("ownerpid-missing");
    let output = diskm(
        &f,
        &[
            "scratch-new",
            repo().to_str().unwrap(),
            "lease-lifecycle",
            "--kind",
            "build",
            "--owner-pid",
            "2147483646",
        ],
    );
    assert!(!output.status.success());
}

#[test]
fn unfinished_build_with_exited_owner_is_kept() {
    let mut f = fixture("abandoned");
    let run = allocate(&mut f, "build", &[]);
    assert_eq!(lease(&f, &run)["owner_process_state"], "exited");
    assert_eq!(verdict(&f, &run), Err("kept:build-not-ready"));
}

#[test]
fn abandoned_build_early_release_needs_matching_private_backup() {
    use std::os::unix::fs::PermissionsExt;

    let mut f = fixture("abandoned-verified-backup");
    let run = allocate(&mut f, "build", &[]);
    let source = run.join("pack/recovery.bin");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, b"curated recovery").unwrap();
    assert!(finish(&f, &run, "abandoned").status.success());

    let backup = f.state.join("private-recovery");
    fs::create_dir(&backup).unwrap();
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o700)).unwrap();
    let backup_file = backup.join("pack/recovery.bin");
    fs::create_dir_all(backup_file.parent().unwrap()).unwrap();
    let backup_bytes = b"curated recovery";
    fs::write(&backup_file, backup_bytes).unwrap();
    use sha2::{Digest, Sha256};
    let manifest = backup.join("contents.json");
    let update_manifest = |bytes: &[u8]| {
        fs::write(
            &manifest,
            serde_json::json!({
                "pack/recovery.bin": [bytes.len(), format!("{:x}", Sha256::digest(bytes))]
            })
            .to_string(),
        )
        .unwrap();
    };
    update_manifest(backup_bytes);

    let root = PathBuf::from(lease(&f, &run)["lease"]["root"].as_str().unwrap());
    let mut sweep = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    sweep.build_cutoff = Some(future_cutoff_ns());
    sweep.release_build = true;
    sweep.clean = true;
    sweep.paths = vec![run.clone()];
    sweep.holds = f.state.join("evidence-holds.json");
    sweep.log = f.state.join("deletions.log");
    let held = in_fixture_env(&f, || diskm_shadow::scratch_expired::plan(&sweep).unwrap());
    assert!(!held.removals.contains(&run));
    sweep.verified_backup = Some((
        backup.clone(),
        diskm_shadow::build_backup::verify(&run, &backup).unwrap(),
    ));
    sweep.hooks.after_stage = Box::new(|_, staged| {
        fs::write(staged.join("pack/recovery.bin"), b"changed after backup").unwrap();
    });
    let plan = in_fixture_env(&f, || diskm_shadow::scratch_expired::plan(&sweep).unwrap());
    assert!(plan.removals.contains(&run));
    let refused = in_fixture_env(&f, || {
        diskm_shadow::scratch_expired::apply(&sweep, &plan).unwrap()
    });
    assert!(run.exists());
    assert_eq!(
        fs::read(run.join("pack/recovery.bin")).unwrap(),
        b"changed after backup"
    );
    assert!(refused.removed.is_empty());

    fs::write(run.join("pack/recovery.bin"), backup_bytes).unwrap();
    fs::write(&backup_file, backup_bytes).unwrap();
    update_manifest(backup_bytes);
    sweep.build_cutoff = Some(future_cutoff_ns());
    sweep.verified_backup = Some((
        backup.clone(),
        diskm_shadow::build_backup::verify(&run, &backup).unwrap(),
    ));
    sweep.hooks.after_stage = Box::new(|_, _| {});
    let plan = in_fixture_env(&f, || diskm_shadow::scratch_expired::plan(&sweep).unwrap());
    assert!(plan.removals.contains(&run));
    let removed = in_fixture_env(&f, || {
        diskm_shadow::scratch_expired::apply(&sweep, &plan).unwrap()
    });
    assert!(!run.exists());
    assert!(removed.removed.iter().any(|(path, _)| path == &run));
}

#[test]
fn exited_group_leader_with_live_child_is_still_live() {
    // Reproduces Battler 429: a wrapper shell leads its own process group
    // and exits while a child writer keeps running in that group. The lease
    // must report "live" because the group still has a live member.
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("sleep 120 & sleep 120")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        command.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    let leader = child.id() as i32;
    let pgid = unsafe { libc::getpgid(leader) };
    assert_eq!(pgid, leader, "test group leader setup failed");
    let mut f = fixture("exited-leader-live-child");
    let run = allocate(&mut f, "build", &["--owner-pid", &leader.to_string()]);
    // Let the shell spawn its children, then kill only the leader; the
    // sleeping children keep the process group populated.
    std::thread::sleep(std::time::Duration::from_millis(200));
    let _ = unsafe { libc::kill(leader, libc::SIGKILL) };
    let _ = child.wait();
    let state = lease(&f, &run)["owner_process_state"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = unsafe { libc::kill(-leader, libc::SIGKILL) };
    assert_eq!(state, "live", "group child must keep the lease live");
}

#[test]
fn exited_inherited_group_wrapper_keeps_children_live() {
    // A wrapper that inherits an existing process group (not a group leader)
    // exits while its child keeps writing. Recorded pgid must still find the
    // surviving child.
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    let mut leader_cmd = Command::new("/bin/sh");
    leader_cmd
        .arg("-c")
        .arg("sleep 180")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        leader_cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    let mut leader = leader_cmd.spawn().unwrap();
    let leader_pid = leader.id() as i32;
    let group = unsafe { libc::getpgid(leader_pid) };
    if group != leader_pid {
        let _ = leader.kill();
        let _ = leader.wait();
        return;
    }
    // Wrapper joins the leader's group (inherits group, is not a leader).
    let mut wrapper_cmd = Command::new("/bin/sh");
    wrapper_cmd
        .arg("-c")
        .arg("sleep 120")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let group_copy = group;
    unsafe {
        wrapper_cmd.pre_exec(move || {
            libc::setpgid(0, group_copy);
            Ok(())
        });
    }
    let mut wrapper = wrapper_cmd.spawn().unwrap();
    let wrapper_pid = wrapper.id() as i32;
    let mut f = fixture("exited-inherited-group");
    let run = allocate(&mut f, "build", &["--owner-pid", &wrapper_pid.to_string()]);
    let _ = unsafe { libc::kill(wrapper_pid, libc::SIGKILL) };
    let _ = wrapper.wait();
    let state = lease(&f, &run)["owner_process_state"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = unsafe { libc::kill(-group, libc::SIGKILL) };
    let _ = leader.wait();
    assert_eq!(
        state, "live",
        "inherited-group child must keep the lease live"
    );
}

#[test]
fn unfinished_build_with_live_owner_is_kept() {
    let mut f = fixture("live");
    let pid = std::process::id().to_string();
    let run = allocate(&mut f, "build", &["--owner-pid", &pid]);
    assert_eq!(verdict(&f, &run), Err("kept:producer-still-live"));
}

#[test]
fn abandoned_finish_qualifies() {
    let mut f = fixture("abandon-finish");
    let run = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &run, "abandoned").status.success());
    assert_eq!(verdict(&f, &run), Ok(()));
}

#[cfg(target_os = "macos")]
#[test]
fn expired_sweep_reclaims_only_old_completed_builds_with_live_owners() {
    let mut f = fixture("live-completed-sweep");
    let pid = std::process::id().to_string();
    let completed = allocate(&mut f, "build", &["--owner-pid", &pid]);
    assert!(finish(&f, &completed, "completed").status.success());
    assert_eq!(lease(&f, &completed)["owner_process_state"], "live");
    let abandoned = allocate(&mut f, "build", &["--owner-pid", &pid]);
    assert!(finish(&f, &abandoned, "abandoned").status.success());
    let evidence = allocate(&mut f, "evidence", &["--owner-pid", &pid]);
    let backup = allocate_named(&mut f, "build", &["--owner-pid", &pid], "compiler-backup");
    let late = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let linked = allocate(&mut f, "build", &["--owner-pid", &pid]);
    fs::create_dir(linked.join("checkout")).unwrap();
    fs::write(
        linked.join("checkout/.GIT"),
        "gitdir: ../../shared/worktrees/linked",
    )
    .unwrap();
    fs::write(linked.join("checkout/dirty"), "local edits").unwrap();
    let archive = allocate_named(&mut f, "build", &["--owner-pid", &pid], "archive-extra");
    let bare = allocate(&mut f, "build", &["--owner-pid", &pid]);
    fs::write(bare.join("head"), "ref: refs/heads/main").unwrap();
    fs::create_dir(bare.join("Objects")).unwrap();
    fs::create_dir(bare.join("rEFs")).unwrap();
    assert!(finish(&f, &bare, "completed").status.success());
    let logs = allocate(&mut f, "build", &["--owner-pid", &pid]);
    fs::create_dir_all(logs.join(".CODEX/LOG")).unwrap();
    assert!(finish(&f, &logs, "completed").status.success());
    let database = allocate(&mut f, "build", &["--owner-pid", &pid]);
    fs::write(database.join("build.db"), b"protected").unwrap();
    for path in [&evidence, &backup, &late, &linked, &archive, &database] {
        assert!(finish(&f, path, "completed").status.success());
    }
    let recent = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let exited = allocate(&mut f, "build", &[]);
    assert_eq!(lease(&f, &exited)["owner_process_state"], "exited");
    let recent_cutoff = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    assert!(finish(&f, &recent, "completed").status.success());
    assert!(finish(&f, &exited, "completed").status.success());
    fs::write(late.join("new-output"), b"fresh").unwrap();
    fs::File::open(late.join("new-output"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();

    let root = PathBuf::from(lease(&f, &completed)["lease"]["root"].as_str().unwrap());
    let device = fs::symlink_metadata(&root).unwrap().dev();
    let alias = PathBuf::from(format!(
        "{}//./{}/",
        root.parent().unwrap().display(),
        root.file_name().unwrap().to_string_lossy()
    ));
    let mut old = Run::new(&alias, device, 0);
    assert_eq!(old.root.as_os_str(), root.as_os_str());
    old.build_cutoff = Some(future_cutoff_ns());
    old.paths = vec![
        completed.clone(),
        abandoned.clone(),
        backup.clone(),
        evidence.clone(),
        linked.clone(),
        archive.clone(),
        database.clone(),
        logs.clone(),
        bare.clone(),
    ];
    old.hooks = Hooks {
        open: Box::new(|_, _timeout| Ok(false)),
        ..Hooks::default()
    };
    let report = in_fixture_env(&f, || sweep(&old).unwrap());
    assert_eq!(
        report.would_remove,
        vec![completed.clone()],
        "kept={:?}",
        report.kept
    );
    assert!(report
        .kept
        .keys()
        .any(|reason| reason.contains("live-or-unknown-owner")));
    assert!(report
        .kept
        .keys()
        .any(|reason| reason.contains("protected-repository")));
    assert!(report
        .kept
        .keys()
        .any(|reason| reason.contains("private-backup-required")));
    assert!(report
        .kept
        .keys()
        .any(|reason| reason.contains("protected-data")));

    let mut fresh = Run::new(&root, device, 0);
    fresh.build_cutoff = Some(recent_cutoff);
    fresh.paths = vec![recent.clone(), late.clone()];
    fresh.hooks = Hooks {
        open: Box::new(|_, _timeout| Ok(false)),
        ..Hooks::default()
    };
    let report = in_fixture_env(&f, || sweep(&fresh).unwrap());
    assert!(
        report.would_remove.is_empty(),
        "removed={:?}",
        report.would_remove
    );
    assert!(report
        .kept
        .iter()
        .any(|(reason, count)| *count == 2 && reason.contains("build-not-ready")));

    // Even when ordinary expiry sees stale content, a new completion holds it.
    fresh.cutoff = future_cutoff_ns();
    fresh.paths = vec![exited.clone()];
    let report = in_fixture_env(&f, || sweep(&fresh).unwrap());
    assert!(report.would_remove.is_empty());
    assert!(report.kept.keys().any(|r| r.contains("build-not-ready")));
    fresh.build_cutoff = Some(future_cutoff_ns());
    assert_eq!(
        in_fixture_env(&f, || sweep(&fresh).unwrap()).would_remove,
        vec![exited]
    );

    old.hooks.open = Box::new(|_, _| Ok(true));
    assert!(in_fixture_env(&f, || sweep(&old).unwrap())
        .would_remove
        .is_empty());
    old.hooks.open = Box::new(|_, _| Ok(false));
    old.clean = true;
    old.holds = f.state.join("evidence-holds.json");
    old.log = f.state.join("deletions.log");
    let removed = in_fixture_env(&f, || sweep(&old).unwrap());
    assert_eq!(removed.removed.len(), 1, "{:?}", removed.deferred);
    assert!(!completed.exists());
    assert!(logs.exists() && bare.exists());
    assert!(
        [recent, abandoned, backup, evidence, late, linked, archive, database]
            .iter()
            .all(|p| p.exists())
    );
}

#[cfg(target_os = "macos")]
#[test]
fn missing_completed_lease_after_stage_restores_old_live_build() {
    check_lost_lease(false);
    check_lost_lease(true);
}

#[cfg(target_os = "macos")]
fn check_lost_lease(during_probe: bool) {
    let mut f = fixture("lost-lease");
    let pid = std::process::id().to_string();
    let build = allocate(&mut f, "build", &["--owner-pid", &pid]);
    fs::write(build.join("payload"), b"preserve").unwrap();
    assert!(finish(&f, &build, "completed").status.success());
    let root = PathBuf::from(lease(&f, &build)["lease"]["root"].as_str().unwrap());
    let mut run = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    run.build_cutoff = Some(future_cutoff_ns());
    run.paths = vec![build.clone()];
    run.clean = true;
    run.holds = f.state.join("evidence-holds.json");
    run.log = f.state.join("deletions.log");
    run.hooks.open = Box::new(|_, _| Ok(false));
    let state = f.state.clone();
    let displace = move || {
        let dir = state.join("scratch-runs");
        let target = if during_probe {
            fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.to_string_lossy().ends_with(".finished.json"))
                .unwrap()
        } else {
            dir
        };
        fs::rename(target, state.join("displaced")).unwrap();
    };
    if during_probe {
        run.hooks.open = Box::new(move |paths, _| {
            if paths.len() > 1 {
                displace();
            }
            Ok(false)
        });
    } else {
        run.hooks.after_stage = Box::new(move |_, _| displace());
    }
    let result = in_fixture_env(&f, || sweep(&run).unwrap());
    assert!(f.state.join("displaced").exists());
    assert!(result.removed.is_empty());
    assert_eq!(fs::read(build.join("payload")).unwrap(), b"preserve");
}

#[cfg(target_os = "macos")]
#[test]
fn live_owner_must_be_fully_observable_and_outside_the_build() {
    use diskm_shadow::scratch_expired::owner_clear;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let f = fixture("owner-probe");
    // Probe a stable descriptor table, independent of other parallel test threads.
    // The cleaner passes canonical paths, even when the temp dir is a /var alias.
    let root = f.state.canonicalize().unwrap();
    let held = root.join("held");
    let free = root.join("free");
    let cwd = root.join("cwd");
    for dir in [&held, &free, &cwd] {
        fs::create_dir(dir).unwrap();
    }
    let clear = |pid, path: &Path| owner_clear(pid, path, Instant::now() + Duration::from_secs(10));
    assert!(
        !clear(2_000_000_000, &free),
        "invisible owner must fail closed"
    );
    let mut child = Command::new("cat")
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(fs::File::create(held.join("artifact")).unwrap())
        .spawn()
        .unwrap();
    let observed = [
        clear(child.id(), &free),
        clear(child.id(), &held),
        clear(child.id(), &cwd),
    ];
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert_eq!(observed, [true, false, false]);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_keeps_the_live_parent_hold_even_with_a_build_cutoff() {
    let mut f = fixture("linux-owner");
    let pid = std::process::id().to_string();
    let build = allocate(&mut f, "build", &["--owner-pid", &pid]);
    assert!(finish(&f, &build, "completed").status.success());
    let root = PathBuf::from(lease(&f, &build)["lease"]["root"].as_str().unwrap());
    let mut run = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    run.build_cutoff = Some(future_cutoff_ns());
    run.paths = vec![build];
    let report = in_fixture_env(&f, || sweep(&run).unwrap());
    assert!(report.would_remove.is_empty());
    assert!(report
        .kept
        .keys()
        .any(|r| r.contains("live-or-unknown-owner")));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_reclaims_old_completed_build_after_owner_exits() {
    let mut f = fixture("linux-exited-completed-build");
    let build = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &build, "completed").status.success());
    assert_eq!(lease(&f, &build)["owner_process_state"], "exited");
    let root = PathBuf::from(lease(&f, &build)["lease"]["root"].as_str().unwrap());
    let mut run = Run::new(&root, fs::metadata(&root).unwrap().dev(), 0);
    run.paths = vec![build.clone()];
    let report = in_fixture_env(&f, || sweep(&run).unwrap());
    assert!(report.would_remove.is_empty());
    run.build_cutoff = Some(future_cutoff_ns());
    let report = in_fixture_env(&f, || sweep(&run).unwrap());
    assert_eq!(report.would_remove, vec![build]);
}

#[test]
fn unfinished_evidence_run_is_kept() {
    let mut f = fixture("evidence");
    let run = allocate(&mut f, "evidence", &[]);
    assert_eq!(verdict(&f, &run), Err("kept:private-backup-required"));
}

#[test]
fn lease_records_allocator_creator_hints_separately_from_owner() {
    let mut f = fixture("creator");
    let output = Command::new("sh")
        .arg("-c")
        .arg(r#"exec_out=$("$0" scratch-new "$@") || exit $?; printf '%s' "$exec_out""#)
        .arg(DISKM)
        .arg(repo())
        .arg("creator")
        .arg("--kind")
        .arg("build")
        .arg("--owner-pid")
        .arg(std::process::id().to_string())
        .envs(env(&f))
        .env("DISKM_CREATOR", "creator-test")
        .env("DISKM_SESSION_ID", "session-inner")
        .env("CODEX_THREAD_ID", "thread-outer")
        .env("CLAUDE_CODE_SESSION_ID", "claude-session")
        .env("CMUX_WORKSPACE_ID", "workspace-7")
        .env("CMUX_SURFACE_ID", "surface-9")
        .env("UNLISTED_CREATOR_TEST", "must-not-be-captured")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "scratch-new failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    f.runs.push(run.clone());

    let inspected = lease(&f, &run);
    assert_eq!(inspected["lease"]["owner"]["pid"], std::process::id());
    assert_eq!(inspected["lease"]["creator"]["label"], "creator-test");
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["DISKM_SESSION_ID"],
        "session-inner"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CODEX_THREAD_ID"],
        "thread-outer"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CLAUDE_CODE_SESSION_ID"],
        "claude-session"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CMUX_WORKSPACE_ID"],
        "workspace-7"
    );
    assert_eq!(
        inspected["lease"]["creator"]["hints"]["CMUX_SURFACE_ID"],
        "surface-9"
    );
    assert_eq!(
        inspected["lease"]["creator"]["cwd"],
        std::env::current_dir().unwrap().to_string_lossy().as_ref()
    );
    assert!(!inspected.to_string().contains("must-not-be-captured"));
}

#[test]
fn completed_build_still_qualifies() {
    let mut f = fixture("completed");
    let run = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &run, "completed").status.success());
    assert_eq!(verdict(&f, &run), Ok(()));
}

#[test]
fn completed_build_finish_at_cutoff_qualifies() {
    let mut f = fixture("completed-build-at-cutoff");
    let run = allocate(&mut f, "build", &[]);
    assert!(finish(&f, &run, "completed").status.success());
    let finished_ns = lease(&f, &run)["finish"]["finished_epoch_nanos"]
        .as_i64()
        .unwrap();
    let root = PathBuf::from(lease(&f, &run)["lease"]["root"].as_str().unwrap());
    let mut sweep = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    sweep.build_cutoff = Some(finished_ns);
    sweep.paths = vec![run.clone()];
    sweep.holds = f.state.join("evidence-holds.json");
    sweep.hooks = Hooks {
        open: Box::new(|_, _| Ok(false)),
        ..Hooks::default()
    };
    let plan = in_fixture_env(&f, || diskm_shadow::scratch_expired::plan(&sweep).unwrap());
    assert!(plan.removals.contains(&run), "kept={:?}", plan.kept);
}

#[test]
fn old_finished_build_remains_eligible_after_hardlink_sibling_removal() {
    let mut f = fixture("hardlink-ctime");
    let build = allocate(&mut f, "build", &[]);
    let payload = build.join("payload");
    fs::write(&payload, b"build output").unwrap();
    let sibling = f.state.join("hardlink-sibling");
    fs::hard_link(&payload, &sibling).unwrap();
    assert!(finish(&f, &build, "completed").status.success());
    let finished_ns = lease(&f, &build)["finish"]["finished_epoch_nanos"]
        .as_i64()
        .unwrap();

    // Removing one hardlink updates the shared inode's ctime even though the
    // build's bytes and finish record did not change.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::remove_file(sibling).unwrap();
    let payload_meta = fs::symlink_metadata(&payload).unwrap();
    let payload_ctime = payload_meta.ctime() * 1_000_000_000 + payload_meta.ctime_nsec();
    assert!(
        payload_ctime > finished_ns,
        "ctime={payload_ctime} finish={finished_ns}"
    );

    let lease_value = lease(&f, &build);
    let root = PathBuf::from(lease_value["lease"]["root"].as_str().unwrap());
    let mut run = Run::new(&root, fs::metadata(&root).unwrap().dev(), finished_ns);
    run.observed_now = finished_ns + 4 * 60 * 60 * 1_000_000_000 + 1;
    run.build_cutoff = Some(finished_ns);
    run.paths = vec![build.clone()];
    run.holds = f.state.join("evidence-holds.json");
    run.hooks = Hooks {
        open: Box::new(|_, _| Ok(false)),
        ..Hooks::default()
    };

    let plan = in_fixture_env(&f, || diskm_shadow::scratch_expired::plan(&run).unwrap());
    assert!(plan.removals.contains(&build), "kept={:?}", plan.kept);
}

#[test]
fn system_temp_open_file_is_kept_by_expired_sweep() {
    let f = fixture("tempfile");
    let output = Command::new("sh")
        .arg("-c")
        .arg(r#"out=$("$0" scratch-temp-file "$@") || exit $?; printf '%s' "$out""#)
        .arg(DISKM)
        .arg(repo())
        .arg("lease-lifecycle")
        .envs(env(&f))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let file = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    let root = PathBuf::from(lease(&f, &file)["lease"]["root"].as_str().unwrap());
    let root_meta = fs::metadata(&root).unwrap();
    let mut run = Run::new(&root, root_meta.dev(), future_cutoff_ns());
    run.system_tmp = true;
    run.owner_uid = Some(unsafe { libc::geteuid() });
    run.paths = vec![file.clone()];
    run.hooks = Hooks {
        open: Box::new(|_, _| Ok(true)),
        ..Hooks::default()
    };
    let planned = in_fixture_env(&f, || diskm_shadow::scratch_expired::plan(&run).unwrap());
    assert!(!planned.removals.contains(&file));
    assert!(planned
        .kept
        .iter()
        .any(|(path, reason)| path == &file && reason.contains("open-file")));
    let _ = fs::remove_file(&file);
}

fn mutate_lease_record(f: &Fixture, field: &str, delta: u64) {
    let dir = f.state.join("scratch-runs");
    let record = fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.extension().is_some_and(|e| e == "json")
                && !p.to_string_lossy().ends_with(".finished.json")
        })
        .expect("saved scratch-runs lease json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let old = json[field].as_u64().unwrap();
    json[field] = serde_json::json!(old + delta);
    fs::write(&record, serde_json::to_vec(&json).unwrap()).unwrap();
}

#[test]
fn old_lease_without_creator_still_finishes() {
    let mut f = fixture("legacy-creator");
    let path = allocate(&mut f, "build", &[]);
    let digest = Sha256::digest(path.as_os_str().as_bytes());
    let file = f.state.join(format!("scratch-runs/{digest:x}.json"));
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("creator").unwrap();
    fs::write(file, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(lease(&f, &path)["lease"].get("creator").is_none());
    assert!(finish(&f, &path, "completed").status.success());
}

fn future_cutoff_ns() -> i64 {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        + std::time::Duration::from_secs(3600);
    i64::try_from(dur.as_nanos()).unwrap()
}

#[test]
fn reboot_dev_shift_allows_lease_finish_and_expired_sweep() {
    let mut f = fixture("dev-shift-exited");
    let run = allocate(&mut f, "build", &[]);
    let root = PathBuf::from(lease(&f, &run)["lease"]["root"].as_str().unwrap());
    mutate_lease_record(&f, "device", 1);

    // scratch-lease and scratch-finish must succeed despite st_dev shift.
    let inspected = lease(&f, &run);
    assert_eq!(inspected["owner_process_state"], "exited");
    let finished = finish(&f, &run, "completed");
    assert!(
        finished.status.success(),
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );

    // scratch-sweep --expired marks the stale run eligible (not deferred:lease-unavailable).
    let dev = fs::symlink_metadata(&root).unwrap().dev();
    let mut sweep_run = Run::new(&root, dev, future_cutoff_ns());
    sweep_run.build_cutoff = Some(future_cutoff_ns());
    sweep_run.paths = vec![run.clone()];
    sweep_run.hooks = Hooks {
        open: Box::new(|_, _timeout| Ok(false)),
        ..Hooks::default()
    };
    let report = in_fixture_env(&f, || sweep(&sweep_run).unwrap());
    assert_eq!(
        report.would_remove,
        vec![run.clone()],
        "kept={:?} deferred={:?}",
        report.kept,
        report.deferred
    );
    assert!(report.deferred.is_empty(), "{:?}", report.deferred);
    assert!(report.kept.is_empty(), "{:?}", report.kept);
}

#[test]
fn reboot_dev_shift_protects_live_owner_and_inode_mismatch_still_rejects() {
    let mut f = fixture("dev-shift-live-and-ino");
    let pid = std::process::id().to_string();
    let run = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let root = PathBuf::from(lease(&f, &run)["lease"]["root"].as_str().unwrap());
    mutate_lease_record(&f, "device", 1);

    let dev = fs::symlink_metadata(&root).unwrap().dev();
    let mut sweep_run = Run::new(&root, dev, future_cutoff_ns());
    sweep_run.paths = vec![run.clone()];
    sweep_run.hooks = Hooks {
        open: Box::new(|_, _timeout| Ok(false)),
        ..Hooks::default()
    };
    let report = in_fixture_env(&f, || sweep(&sweep_run).unwrap());
    assert!(report.removed.is_empty());
    assert_eq!(
        report
            .kept
            .get("kept:protected-subtree:kept:live-or-unknown-owner"),
        Some(&1),
        "kept={:?} deferred={:?}",
        report.kept,
        report.deferred
    );

    // Mutating inode must still fail lease verification.
    mutate_lease_record(&f, "inode", 1);
    let err = diskm(&f, &["scratch-lease", run.to_str().unwrap()]);
    assert!(!err.status.success());
    let stderr = String::from_utf8_lossy(&err.stderr);
    assert!(
        stderr.contains("lease does not match the current bundle identity"),
        "{stderr}"
    );
    let report = in_fixture_env(&f, || sweep(&sweep_run).unwrap());
    assert!(report.removed.is_empty());
    assert_eq!(
        report
            .kept
            .get("kept:protected-subtree:deferred:lease-unavailable"),
        Some(&1),
        "deferred={:?} kept={:?}",
        report.deferred,
        report.kept
    );
    assert!(!report.complete());
}

#[test]
fn trash_nested_live_and_unknown_legacy_leases_survive_device_shift() {
    let mut f = fixture("trash-nested-device-shift");
    let pid = std::process::id().to_string();
    let live = allocate(&mut f, "build", &["--owner-pid", &pid]);
    mutate_lease_record(&f, "device", 1);
    let root = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let files = root.join(format!(".Trash-{}/files", unsafe { libc::geteuid() }));
    let native = files.join("native");
    let old = files.join("legacy");
    let sibling = files.join("ordinary");
    for path in [&native, &old, &sibling] {
        fs::create_dir_all(path).unwrap();
    }
    fs::rename(live, native.join("live")).unwrap();
    let legacy = root.join(".legacy-source");
    fs::create_dir(&legacy).unwrap();
    let meta = fs::symlink_metadata(&legacy).unwrap();
    let registry = f.state.join("worktree_leases");
    fs::create_dir_all(&registry).unwrap();
    fs::write(
        registry.join("unknown.json"),
        serde_json::json!({
            "path":legacy, "checkout_dev":meta.dev(), "checkout_ino":meta.ino(),
            "owners":[{}], "kind":"build"
        })
        .to_string(),
    )
    .unwrap();
    fs::rename(legacy, old.join("unknown")).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let mut run = Run::new(&root, meta.dev(), future_cutoff_ns());
    run.hooks.open = Box::new(|_, _| Ok(false));
    run.clean = true;
    run.holds = f.state.join("holds.json");
    run.log = f.state.join("removed.log");
    let report = in_fixture_env(&f, || sweep(&run).unwrap());
    assert!(native.join("live").is_dir());
    assert!(old.join("unknown").is_dir());
    assert!(!sibling.exists(), "{:?}", report.kept);
    assert_eq!(report.removed.len(), 1);
}

#[test]
fn trash_moved_native_lease_is_checked_by_identity() {
    let mut f = fixture("trash-lease");
    let pid = std::process::id().to_string();
    let root = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let files = root.join(format!(".Trash-{}/files", unsafe { libc::geteuid() }));
    fs::create_dir_all(&files).unwrap();
    let live = files.join("renamed-live");
    let dead = files.join("renamed-exited");
    fs::rename(allocate(&mut f, "build", &["--owner-pid", &pid]), &live).unwrap();
    fs::rename(allocate(&mut f, "build", &[]), &dead).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let mut run = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        now - 1_000_000_000,
    );
    run.hooks.open = Box::new(|_, _| Ok(false));
    run.holds = f.state.join("holds.json");
    run.log = f.state.join("removed.log");
    run.clean = true;
    let report = in_fixture_env(&f, || sweep(&run).unwrap());
    assert!(live.exists() && !dead.exists(), "{:?}", report.kept);
    assert_eq!(report.removed[0].0, dead);
}

#[test]
fn trash_missing_legacy_identity_cannot_be_disproved_by_a_reused_name() {
    let mut f = fixture("trash-identity-unknown");
    let pid = std::process::id();
    let root = allocate(&mut f, "build", &["--owner-pid", &pid.to_string()]);
    let files = root.join(format!(".Trash-{}/files", unsafe { libc::geteuid() }));
    let nested = files.join("older-parent");
    fs::create_dir_all(&nested).unwrap();
    let original = root.join(".previous");
    fs::create_dir(&original).unwrap();
    fs::rename(&original, nested.join("leased")).unwrap();
    fs::create_dir(&original).unwrap();
    let registry = f.state.join("worktree_leases");
    fs::create_dir_all(&registry).unwrap();
    let mut run = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    run.clean = true;
    run.hooks.open = Box::new(|_, _| Ok(false));
    run.holds = f.state.join("holds.json");
    run.log = f.state.join("removed.log");
    for mistyped in [false, true] {
        let mut record = serde_json::json!({"path":original,"owners":[{"pid":pid}],"kind":"build"});
        if mistyped {
            record["checkout_ino"] = serde_json::json!("invalid");
        }
        fs::write(registry.join("unknown.json"), record.to_string()).unwrap();
        let report = in_fixture_env(&f, || sweep(&run).unwrap());
        assert!(nested.join("leased").exists());
        assert!(
            report
                .kept
                .keys()
                .any(|k| k.contains("live-or-unknown-owner")),
            "{:?}",
            report.kept
        );
    }
}

#[test]
fn explicit_completed_build_release_distinguishes_rust_objects_from_databases() {
    let mut f = fixture("approved-compiler-objects");
    let build = allocate(&mut f, "build", &[]);
    let artifact = build.join("compiler.db.rcgu.o");
    // A complete ARM64 object header and one LC_SEGMENT_64 command.
    let mut header = [0u8; 104];
    for (offset, value) in [
        (0, 0xfeedfacfu32),
        (4, 0x0100000c),
        (12, 1),
        (16, 1),
        (20, 72),
        (32, 0x19),
        (36, 72),
    ] {
        header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    fs::write(&artifact, header).unwrap();
    assert!(finish(&f, &build, "completed").status.success());
    let root = PathBuf::from(lease(&f, &build)["lease"]["root"].as_str().unwrap());
    let mut run = Run::new(&root, fs::metadata(&root).unwrap().dev(), 0);
    run.paths = vec![build.clone()];
    run.build_cutoff = Some(future_cutoff_ns());
    assert!(in_fixture_env(&f, || sweep(&run).unwrap())
        .would_remove
        .is_empty());
    run.cutoff = future_cutoff_ns();
    assert!(in_fixture_env(&f, || sweep(&run).unwrap())
        .would_remove
        .is_empty());
    run.release_build = true;
    assert_eq!(
        in_fixture_env(&f, || sweep(&run).unwrap()).would_remove,
        vec![build.clone()]
    );
    fs::write(&artifact, b"SQLite format 3").unwrap();
    assert!(in_fixture_env(&f, || sweep(&run).unwrap())
        .would_remove
        .is_empty());
    fs::write(&artifact, header).unwrap();
    fs::write(build.join("cache.db"), b"real data").unwrap();
    assert!(in_fixture_env(&f, || sweep(&run).unwrap())
        .would_remove
        .is_empty());
}

#[test]
fn finished_builds_expire_after_four_hours_while_evidence_requires_recovery() {
    use diskm_shadow::time_windows::{COMPLETED_BUILD_HOURS, CONTENT_FLOOR_HOURS};
    let mut f = fixture("finished-build-4h");
    let pid = std::process::id().to_string();
    let completed = allocate(&mut f, "build", &[]);
    let abandoned = allocate(&mut f, "build", &[]);
    let abandoned_live = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let active_build = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let unfinished_exited = allocate(&mut f, "build", &[]);
    let evidence = allocate(&mut f, "evidence", &[]);
    let build_db = allocate(&mut f, "build", &[]);
    let build_hold = allocate(&mut f, "build", &[]);
    fs::write(build_db.join("state.db"), b"sqlite").unwrap();
    let evidence_payload = evidence.join("payload.bin");
    fs::write(&evidence_payload, b"evidence").unwrap();
    fs::File::open(&evidence_payload)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(5 * 3600))
        .unwrap();
    for path in [&completed, &evidence, &build_db, &build_hold] {
        assert!(finish(&f, path, "completed").status.success());
    }
    assert!(finish(&f, &abandoned, "abandoned").status.success());
    assert!(finish(&f, &abandoned_live, "abandoned").status.success());
    for path in [
        &completed,
        &abandoned,
        &unfinished_exited,
        &evidence,
        &build_db,
        &build_hold,
    ] {
        assert_eq!(lease(&f, path)["owner_process_state"], "exited");
    }

    let now_ns = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    let hour_ns = 3600 * 1_000_000_000_i64;
    let sim_cutoff = |age_min: i64, hours: u32| {
        now_ns + age_min * 60 * 1_000_000_000 - i64::from(hours) * hour_ns
    };

    let root = PathBuf::from(lease(&f, &completed)["lease"]["root"].as_str().unwrap());
    let device = fs::symlink_metadata(&root).unwrap().dev();
    let holds = f.state.join("evidence-holds.json");
    let hold_map = serde_json::json!({ build_hold.to_string_lossy().into_owned(): "manual:keep" });
    fs::write(&holds, hold_map.to_string()).unwrap();

    let all = vec![
        completed.clone(),
        abandoned.clone(),
        abandoned_live.clone(),
        active_build.clone(),
        unfinished_exited.clone(),
        evidence.clone(),
        build_db.clone(),
        build_hold.clone(),
    ];
    let make_run = |age_min: i64| {
        let mut r = Run::new(&root, device, sim_cutoff(age_min, CONTENT_FLOOR_HOURS));
        r.build_cutoff = Some(sim_cutoff(age_min, COMPLETED_BUILD_HOURS));
        r.holds = holds.clone();
        r.log = f.state.join("deletions.log");
        r.paths = all.clone();
        r.hooks = Hooks {
            open: Box::new(|_, _| Ok(false)),
            ..Hooks::default()
        };
        r
    };

    // At 30m (< 4h), every unit is held.
    let young = in_fixture_env(&f, || sweep(&make_run(30)).unwrap());
    assert!(
        young.would_remove.is_empty(),
        "30m builds should be held: {:?}",
        young.would_remove
    );

    let just_under = in_fixture_env(&f, || sweep(&make_run(239)).unwrap());
    assert!(
        just_under.would_remove.is_empty(),
        "{:?}",
        just_under.would_remove
    );

    // At five hours, finished exited builds qualify; evidence and protected data stay.
    let report = in_fixture_env(&f, || sweep(&make_run(300)).unwrap());
    let mut got = report.would_remove.clone();
    let mut expected = vec![completed.clone(), abandoned.clone()];
    got.sort();
    expected.sort();
    assert_eq!(got, expected, "kept={:?}", report.kept);
    assert!(report.kept.keys().any(|k| k.contains("pr-evidence")));
    assert!(report
        .kept
        .keys()
        .any(|k| k.contains("private-backup-required")));
    assert!(report.kept.keys().any(|k| k.contains("protected-data")));
    assert!(report.kept.keys().any(|k| k.contains("build-not-ready")));
    assert!(report
        .kept
        .keys()
        .any(|k| k.contains("live-or-unknown-owner")));

    // Abandoned builds cannot use early release without a verified backup.
    let mut rel = make_run(300);
    rel.release_build = true;
    rel.paths = vec![abandoned.clone()];
    let rel_report = in_fixture_env(&f, || sweep(&rel).unwrap());
    assert!(rel_report.would_remove.is_empty());
    assert!(rel_report
        .kept
        .keys()
        .any(|k| k.contains("not-completed-exited-build")));

    // Clean sweep at five hours removes only completed + abandoned exited builds.
    let mut clean = make_run(300);
    clean.clean = true;
    let removed = in_fixture_env(&f, || sweep(&clean).unwrap());
    assert_eq!(removed.removed.len(), 2, "deferred={:?}", removed.deferred);
    assert!(!completed.exists() && !abandoned.exists());
    for kept in [
        &abandoned_live,
        &active_build,
        &unfinished_exited,
        &evidence,
        &build_db,
        &build_hold,
    ] {
        assert!(kept.exists(), "{} must remain", kept.display());
    }

    fs::File::open(&evidence_payload)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(49 * 3600))
        .unwrap();
    let mut expired_evidence = make_run(300);
    expired_evidence.paths = vec![evidence.clone()];
    // Passing 48 hours must not substitute for verified recovery.
    let modified = evidence_payload
        .metadata()
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    expired_evidence.observed_now = modified + 48 * hour_ns;
    let held = in_fixture_env(&f, || sweep(&expired_evidence).unwrap());
    assert!(held.would_remove.is_empty());
    assert!(held
        .kept
        .keys()
        .any(|reason| reason.contains("private-backup-required")));
    expired_evidence.observed_now += 1;
    let expired = in_fixture_env(&f, || sweep(&expired_evidence).unwrap());
    assert!(expired.would_remove.is_empty());
    assert!(expired
        .kept
        .keys()
        .any(|k| k.contains("private-backup-required")));
    assert!(evidence.exists());
}

#[test]
fn browser_profile_inherits_live_lease_before_database_creation() {
    let mut f = fixture("browser-owner");
    let pid = std::process::id().to_string();
    let build = allocate(&mut f, "build", &["--owner-pid", &pid]);
    let root = PathBuf::from(lease(&f, &build)["lease"]["root"].as_str().unwrap());
    let profile = PathBuf::from(format!("{}.browser-profile", build.display()));
    fs::create_dir(&profile).unwrap();
    f.runs.push(profile.clone());
    fs::write(profile.join("Preferences"), b"active").unwrap();
    let mut run = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    run.holds = f.state.join("evidence-holds.json");
    run.paths = vec![profile.clone()];
    let report = in_fixture_env(&f, || sweep(&run).unwrap());
    assert!(
        report.would_remove.is_empty(),
        "live profile nominated for expiry: {:?}",
        report.would_remove
    );
}

#[test]
fn expired_build_leaves_private_profile_and_record_intact() {
    let mut f = fixture("browser-expiry");
    let build = allocate(&mut f, "build", &[]);
    let root = PathBuf::from(lease(&f, &build)["lease"]["root"].as_str().unwrap());
    let profile = PathBuf::from(format!("{}.browser-profile", build.display()));
    let record = PathBuf::from(format!("{}.records.jsonl", build.display()));
    fs::create_dir(&profile).unwrap();
    f.runs.push(profile.clone());
    fs::write(profile.join("history.db"), b"synthetic browser database").unwrap();
    fs::write(&record, b"{}\n").unwrap();
    fs::write(build.join("render"), b"disposable").unwrap();
    assert!(finish(&f, &build, "completed").status.success());
    let mut run = Run::new(
        &root,
        fs::metadata(&root).unwrap().dev(),
        future_cutoff_ns(),
    );
    run.build_cutoff = Some(future_cutoff_ns());
    run.clean = true;
    run.paths = vec![build.clone(), profile.clone()];
    run.holds = f.state.join("evidence-holds.json");
    run.log = f.state.join("deletions.log");
    let report = in_fixture_env(&f, || sweep(&run).unwrap());
    assert_eq!(report.removed.len(), 1, "{:?}", report.deferred);
    assert!(!build.exists());
    assert_eq!(
        fs::read(profile.join("history.db")).unwrap(),
        b"synthetic browser database"
    );
    assert_eq!(fs::read(&record).unwrap(), b"{}\n");
    fs::remove_file(record).unwrap();
}
