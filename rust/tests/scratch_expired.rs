//! Hourly expired Scratch sweep. Fixtures use the real clock: files are made,
//! two seconds pass, and the cutoff is one second ago, so every fixture is
//! stale by both mtime and ctime until a test touches it.
use diskm_shadow::scratch_expired::{
    apply, lease_protects, observe, open_paths_any_with, open_paths_any_with_timeout, plan,
    run_capture, sweep, Intent, Report, Run,
};
use diskm_shadow::scratch_lease::{BundleKind, OwnerProcessState};
use diskm_shadow::time_windows::OPEN_FILE_PROBE_TIMEOUT;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn open_paths_with(path: &Path, lsof: &Path) -> std::io::Result<bool> {
    open_paths_any_with(&[path], lsof)
}

struct Fx {
    root: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let root = fs::canonicalize(
            std::env::var_os("OUTPUT_ROOT")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir),
        )
        .unwrap()
        .join(format!("diskm-expired-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Fx { root }
    }
    fn device(&self) -> u64 {
        fs::symlink_metadata(&self.root).unwrap().dev()
    }
    fn file(&self, relative: &str) -> PathBuf {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"x").unwrap();
        path
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_file(fake_lsof_path(&self.root));
    }
}

fn now_ns() -> i64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    t.as_secs() as i64 * 1_000_000_000 + i64::from(t.subsec_nanos())
}

/// Two seconds pass; the returned cutoff is one second ago.
fn age() -> i64 {
    std::thread::sleep(Duration::from_secs(2));
    now_ns() - 1_000_000_000
}

fn far() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

#[test]
fn newest_includes_directory_activity() {
    let fx = Fx::new("dir-activity");
    fx.file("u/sub/old");
    let cutoff = age();
    assert!(observe(&fx.root.join("u"), fx.device(), far(), 0).newest < cutoff);
    fs::write(fx.root.join("u/sub/tmp"), b"y").unwrap();
    fs::remove_file(fx.root.join("u/sub/tmp")).unwrap();
    assert!(observe(&fx.root.join("u"), fx.device(), far(), 0).newest > cutoff);
}

#[test]
fn descendant_ctime_counts() {
    let fx = Fx::new("ctime");
    let file = fx.file("u/sub/old");
    let cutoff = age();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(observe(&fx.root.join("u"), fx.device(), far(), 0).newest > cutoff);
}

#[test]
fn unit_root_ctime_ignored() {
    let fx = Fx::new("root-ctime");
    fx.file("u/old");
    let cutoff = age();
    fs::rename(fx.root.join("u"), fx.root.join("renamed")).unwrap();
    let seen = observe(&fx.root.join("renamed"), fx.device(), far(), 0);
    assert!(seen.complete && seen.newest < cutoff);
}

#[test]
fn git_contents_are_not_activity() {
    let fx = Fx::new("git-activity");
    fx.file("u/src/main.rs");
    fx.file("u/.git/index");
    let cutoff = age();
    fs::write(fx.root.join("u/.git/index"), b"fresh").unwrap();
    fs::write(fx.root.join("u/.git/lock"), b"fresh").unwrap();
    let seen = observe(&fx.root.join("u"), fx.device(), far(), 0);
    assert!(seen.complete && seen.newest < cutoff);
    assert_eq!(seen.repos, vec![fx.root.join("u/.git")]);
}

#[test]
fn unreadable_subtree_is_incomplete() {
    let fx = Fx::new("unreadable");
    fx.file("u/locked/f");
    let locked = fx.root.join("u/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let seen = observe(&fx.root.join("u"), fx.device(), far(), 0);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!seen.complete && !seen.gaps.is_empty());
}

#[test]
fn cross_device_entry_is_incomplete() {
    let fx = Fx::new("cross-device");
    fx.file("u/f");
    let seen = observe(&fx.root.join("u"), fx.device() + 1, far(), 0);
    assert!(!seen.complete);
}

#[test]
fn non_utf8_name_is_incomplete() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fx::new("non-utf8");
    fs::create_dir_all(fx.root.join("u")).unwrap();
    let odd = fx
        .root
        .join("u")
        .join(std::ffi::OsStr::from_bytes(b"bad\xff"));
    if fs::write(odd, b"x").is_err() {
        return; // the filesystem refuses non-UTF-8 names (APFS)
    }
    assert!(!observe(&fx.root.join("u"), fx.device(), far(), 0).complete);
}

#[test]
fn deadline_marks_incomplete() {
    let fx = Fx::new("deadline");
    fx.file("u/f");
    assert!(!observe(&fx.root.join("u"), fx.device(), Instant::now(), 0).complete);
}

#[test]
fn zero_open_file_probe_budget_fails_closed() {
    let error = open_paths_any_with_timeout(&[Path::new("/tmp")], Duration::ZERO).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn open_file_probe_is_capped_by_remaining_sweep_budget() {
    let fx = Fx::new("open-probe-deadline");
    fx.file("a/f");
    let mut run = run_for(&fx, age());
    run.deadline = Instant::now() + Duration::from_secs(10);
    let observed = std::rc::Rc::new(std::cell::Cell::new(Duration::ZERO));
    let saved = observed.clone();
    run.hooks.open = Box::new(move |_, timeout| {
        saved.set(timeout);
        Ok(false)
    });

    let _ = plan(&run).unwrap();

    assert!(!observed.get().is_zero());
    assert!(observed.get() <= Duration::from_secs(10));
    assert!(observed.get() <= OPEN_FILE_PROBE_TIMEOUT);
}

// ---- planning ----

fn run_for(fx: &Fx, cutoff: i64) -> Run {
    std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    let mut run = Run::new(&fx.root, fx.device(), cutoff);
    run.deadline = far();
    run.holds = fx.root.parent().unwrap().join(format!(
        "{}-holds.json",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    run.hooks.lease = Box::new(|_, _, _| None);
    run
}

fn planned(fx: &Fx, cutoff: i64) -> diskm_shadow::scratch_expired::Plan {
    plan(&run_for(fx, cutoff)).unwrap()
}

fn kept<'a>(plan: &'a diskm_shadow::scratch_expired::Plan, path: &Path) -> Option<&'a str> {
    plan.kept
        .iter()
        .find(|(kept, _)| kept == path)
        .map(|(_, reason)| reason.as_str())
}

#[derive(Clone, Copy)]
enum TrashLayout {
    Linux,
    Mac,
}

fn trash_paths(fx: &Fx, layout: TrashLayout) -> (PathBuf, PathBuf, PathBuf) {
    let uid = unsafe { libc::geteuid() };
    match layout {
        TrashLayout::Linux => {
            let container = fx.root.join(format!(".Trash-{uid}"));
            (
                container.clone(),
                container.join("files"),
                container.join("info"),
            )
        }
        TrashLayout::Mac => {
            let container = fx.root.join(".Trashes").join(uid.to_string());
            let files = container.clone();
            (container, files, PathBuf::new())
        }
    }
}

fn past_session_floor(path: impl AsRef<Path>) {
    let days = u64::from(diskm_shadow::time_windows::SESSION_STORE_FLOOR_DAYS) + 1;
    fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(days * 86400))
        .unwrap();
}

#[test]
fn hourly_sweep_handles_both_per_user_trash_layouts() {
    for (name, layout) in [
        ("trash-linux-layout", TrashLayout::Linux),
        ("trash-mac-layout", TrashLayout::Mac),
    ] {
        let fx = Fx::new(name);
        let (container, files, _) = trash_paths(&fx, layout);
        fs::create_dir_all(&files).unwrap();
        let old_file = files.join("old.txt");
        let old_dir = files.join("old-directory");
        fs::write(&old_file, b"expired").unwrap();
        past_session_floor(&old_file);
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(old_dir.join("payload"), b"expired").unwrap();
        past_session_floor(old_dir.join("payload"));
        let cutoff = age();

        let report = sweep(&clean_run(&fx, cutoff)).unwrap();
        let removed: Vec<_> = report.removed.iter().map(|(path, _)| path).collect();

        assert!(removed.contains(&&old_file), "{name}: {removed:?}");
        assert!(removed.contains(&&old_dir), "{name}: {removed:?}");
        assert!(!old_file.exists() && !old_dir.exists());
        assert!(container.exists(), "the per-user trash container remains");
    }
}

#[test]
fn hourly_sweep_keeps_fresh_hidden_and_foreign_trash_entries() {
    for (name, layout) in [
        ("trash-linux-protected", TrashLayout::Linux),
        ("trash-mac-protected", TrashLayout::Mac),
    ] {
        let fx = Fx::new(name);
        let (container, files, _) = trash_paths(&fx, layout);
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("old.txt"), b"expired").unwrap();
        past_session_floor(files.join("old.txt"));
        let hidden_old = fx.file(&files.join(".hidden-old").to_string_lossy());
        past_session_floor(&hidden_old);
        let cutoff = age();
        let fresh = fx.file(
            &files
                .strip_prefix(&fx.root)
                .unwrap()
                .join("fresh.txt")
                .to_string_lossy(),
        );
        let other_uid = unsafe { libc::geteuid() } ^ 1;
        let foreign = match layout {
            TrashLayout::Linux => fx.root.join(format!(".Trash-{other_uid}/files/foreign")),
            TrashLayout::Mac => fx
                .root
                .join(".Trashes")
                .join(other_uid.to_string())
                .join("foreign"),
        };
        fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        fs::write(&foreign, b"other user's data").unwrap();
        let unrelated_hidden = fx.file(".other-hidden/unrelated");

        let report = sweep(&clean_run(&fx, cutoff)).unwrap();
        let old_file = match layout {
            TrashLayout::Linux => container.join("files/old.txt"),
            TrashLayout::Mac => container.join("old.txt"),
        };
        assert!(
            report.removed.iter().any(|(path, _)| path == &old_file),
            "{name}: {:?}",
            report.deferred
        );
        assert!(
            !hidden_old.exists(),
            "{name}: hidden payload in this user's Trash is eligible"
        );
        for protected in [&fresh, &foreign, &unrelated_hidden] {
            assert!(protected.exists(), "{name}: {protected:?}");
        }
    }
}

#[test]
fn trash_info_sidecar_tracks_its_payload() {
    let fx = Fx::new("trash-sidecars");
    let (_, files, info) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(&files).unwrap();
    fs::create_dir_all(&info).unwrap();
    let orphan = info.join("orphan.txt.trashinfo");
    fs::write(&orphan, b"original-path=/orphan").unwrap();
    let cutoff = age();
    fs::write(files.join("live.txt"), b"retained").unwrap();
    past_session_floor(files.join("live.txt"));
    fs::write(info.join("live.txt.trashinfo"), b"original-path=/live").unwrap();

    let report = sweep(&clean_run(&fx, cutoff)).unwrap();

    assert!(
        report.removed.iter().any(|(path, _)| path == &orphan),
        "{:?}",
        report.deferred
    );
    assert!(info.join("live.txt.trashinfo").exists());
}

#[test]
fn trash_keeps_database_and_memory_payloads_in_both_layouts() {
    for (name, layout) in [
        ("trash-protected-linux", TrashLayout::Linux),
        ("trash-protected-mac", TrashLayout::Mac),
    ] {
        let fx = Fx::new(name);
        let (_, files, _) = trash_paths(&fx, layout);
        fs::create_dir_all(&files).unwrap();
        let protected = [
            "state.db",
            "state.db-wal",
            "cache.sqlite",
            "cache.sqlite-shm",
            "MEMORY.md",
            "nested/store.db-journal",
            "nested/store.sqlite3",
            "nested/MEMORY.md",
            "nested/memory/notes.json",
            "linked/.git",
        ];
        for relative in protected {
            let path = files.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"protected").unwrap();
            past_session_floor(path);
        }
        let ordinary = files.join("ordinary-expired.txt");
        fs::write(&ordinary, b"eligible").unwrap();
        past_session_floor(&ordinary);
        let report = sweep(&clean_run(&fx, age())).unwrap();

        for relative in protected {
            assert!(files.join(relative).exists(), "{name}: {relative}");
        }
        assert!(!ordinary.exists(), "{name}: ordinary sibling");
        assert!(report.removed.iter().any(|(path, _)| path == &ordinary));
    }
}

#[test]
fn direct_protected_files_and_enclosing_repositories_survive_expiry() {
    let fx = Fx::new("direct-protection");
    let paths = [
        "state.sqlite",
        "MEMORY.md",
        "tmp/data.db",
        "worldarchitect.ai/.git",
        "worldarchitect.ai/src/file",
        "mirrors/.git/HEAD",
        "mirrors/file",
    ];
    for name in paths {
        past_session_floor(fx.file(name));
    }
    let loose = fx.file("tmp/loose");
    let run = clean_run(&fx, age());
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals, vec![loose.clone()]);
    let report = apply(&run, &planned).unwrap();
    assert_eq!(report.removed.len(), 1);
    assert!(!loose.exists());
    for name in paths {
        assert!(fx.root.join(name).exists(), "{name}");
    }
}

#[test]
fn ordinary_units_with_protected_descendants_are_kept_in_plan_stage_and_recovery() {
    let fx = Fx::new("ordinary-protected-descendants");
    let db = fx.file("ordinary/nested/cache.sqlite");
    let memory = fx.file("ordinary/nested/MEMORY.md");
    past_session_floor(&db);
    past_session_floor(&memory);
    let run = run_for(&fx, age());
    let planned = plan(&run).unwrap();
    assert!(planned.removals.is_empty(), "{:?}", planned.removals);
    assert_eq!(
        kept(&planned, &fx.root.join("ordinary")),
        Some("kept:protected-subtree:protected-data")
    );

    let staged_fx = Fx::new("ordinary-protected-at-stage");
    let candidate = staged_fx.file("ordinary/payload");
    let mut stage_run = clean_run(&staged_fx, age());
    stage_run.hooks.after_stage = Box::new(|_, item| {
        fs::write(item.join("MEMORY.md"), b"protected").unwrap();
    });
    let stage_plan = plan(&stage_run).unwrap();
    let stage_report = apply(&stage_run, &stage_plan).unwrap();
    assert!(candidate.exists());
    assert!(stage_report.removed.is_empty());

    let recovery_fx = Fx::new("ordinary-protected-at-recovery");
    let (item, _) = stage(&recovery_fx, dead_pid(), "deleting", "ordinary", true);
    fs::write(item.join("nested.sqlite"), b"protected").unwrap();
    let recovery = sweep(&clean_run(&recovery_fx, age())).unwrap();
    assert!(recovery_fx.root.join("ordinary/nested.sqlite").exists());
    assert!(recovery.removed.is_empty());
}

#[test]
fn trash_protects_all_session_stores_logs_and_conversation_data() {
    for (name, layout) in [
        ("trash-session-linux", TrashLayout::Linux),
        ("trash-session-mac", TrashLayout::Mac),
    ] {
        let fx = Fx::new(name);
        let (_, files, _) = trash_paths(&fx, layout);
        fs::create_dir_all(&files).unwrap();
        let protected = [
            "codex-sessions/.codex/sessions/state.jsonl",
            "codex-archive/.codex/sessions_archive/state.jsonl",
            "claude-projects/.claude/projects/project.jsonl",
            "gemini-brain/.gemini/antigravity-cli/brain/session.jsonl",
            "hermes-sessions/.hermes/sessions/session.jsonl",
            "pi-sessions/.pi/agent/sessions/session.jsonl",
            "codex-log/.codex/log/session.log",
            "gemini-conversations/.gemini/antigravity-cli/conversations/session.jsonl",
        ];
        for relative in protected {
            let path = files.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"protected session data").unwrap();
            past_session_floor(path);
        }
        let ordinary = files.join("ordinary-expired-control");
        fs::write(&ordinary, b"eligible").unwrap();
        past_session_floor(&ordinary);
        let report = sweep(&clean_run(&fx, age())).unwrap();

        for relative in protected {
            assert!(files.join(relative).exists(), "{name}: {relative}");
        }
        assert!(!ordinary.exists(), "{name}: ordinary item");
        assert!(report.removed.iter().any(|(path, _)| path == &ordinary));
    }
}

#[test]
fn staged_trash_session_store_is_restored() {
    for (name, layout) in [
        ("trash-session-recovery-linux", TrashLayout::Linux),
        ("trash-session-recovery-mac", TrashLayout::Mac),
    ] {
        let fx = Fx::new(name);
        let (_, files, _) = trash_paths(&fx, layout);
        fs::create_dir_all(&files).unwrap();
        let relative = match layout {
            TrashLayout::Linux => format!(".Trash-{}/files/.codex", unsafe { libc::geteuid() }),
            TrashLayout::Mac => format!(".Trashes/{}/.codex", unsafe { libc::geteuid() }),
        };
        let (item, nonce) = stage(&fx, dead_pid(), "deleting", &relative, true);
        fs::remove_file(item.join("f")).unwrap();
        fs::create_dir_all(item.join("sessions")).unwrap();
        fs::write(
            item.join("sessions/state.jsonl"),
            b"protected staged session",
        )
        .unwrap();
        let intent_path = fx
            .root
            .join(".diskm-expired")
            .join(format!("{nonce}.intent"));
        let mut intent: Intent = serde_json::from_slice(&fs::read(&intent_path).unwrap()).unwrap();
        let parent = fs::symlink_metadata(&files).unwrap();
        intent.parent_identity = Some((parent.dev(), parent.ino()));

        fs::write(&intent_path, serde_json::to_vec(&intent).unwrap()).unwrap();

        let report = sweep(&clean_run(&fx, now_ns())).unwrap();

        assert!(
            fx.root
                .join(&relative)
                .join("sessions/state.jsonl")
                .exists(),
            "{name}"
        );
        assert!(!report
            .removed
            .iter()
            .any(|(path, _)| path == &fx.root.join(&relative)));
    }
}

#[test]
fn unsearchable_trash_is_partial() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping unreadable Trash permission fixture when running as root");
        return;
    }
    let fx = Fx::new("trash-unsearchable");
    let (container, files, _) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("unreadable-payload"), b"unsearchable").unwrap();
    let unrelated = fx.root.join("ordinary-expired-unit");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("payload"), b"eligible").unwrap();
    past_session_floor(unrelated.join("payload"));
    let cutoff = age();
    fs::set_permissions(&files, fs::Permissions::from_mode(0o400)).unwrap();

    let result = sweep(&clean_run(&fx, cutoff));

    fs::set_permissions(&files, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&container, fs::Permissions::from_mode(0o700)).unwrap();
    let report = result.unwrap();
    assert!(
        !report.complete(),
        "unsearchable Trash data makes the report partial"
    );
    assert!(
        !unrelated.exists(),
        "unrelated Scratch unit is still reclaimed"
    );
    assert!(report.removed.iter().any(|(path, _)| path == &unrelated));
}

#[test]
fn trash_link_is_removed_without_touching_the_target() {
    let fx = Fx::new("trash-link");
    let (_, files, _) = trash_paths(&fx, TrashLayout::Mac);
    fs::create_dir_all(&files).unwrap();
    let marker = fx.file(".outside/precious");
    let link = files.join("alias");
    std::os::unix::fs::symlink(marker.parent().unwrap(), &link).unwrap();
    let report = sweep(&clean_run(&fx, age())).unwrap();
    assert!(report.removed.iter().any(|(path, _)| path == &link));
    assert!(!link.is_symlink());
    assert_eq!(fs::read(marker).unwrap(), b"x");
}

#[test]
fn trash_metadata_survives_another_sweeps_pending_stage() {
    let fx = Fx::new("trash-concurrent");
    let (_, files, info) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(files).unwrap();
    fs::create_dir_all(&info).unwrap();
    let sidecar = info.join("busy.trashinfo");
    fs::write(&sidecar, b"original location").unwrap();
    fx.file(&format!(".diskm-expired/{}-1.intent", std::process::id()));
    let run = clean_run(&fx, age());
    assert!(!plan(&run).unwrap().removals.contains(&sidecar));
    let report = sweep(&run).unwrap();
    assert!(sidecar.exists());
    assert!(report.removed.is_empty());
}

#[test]
fn trash_open_or_held_payload_stays() {
    let fx = Fx::new("trash-open-held");
    let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
    let payload = files.join("busy.txt");
    fs::create_dir_all(&files).unwrap();
    fs::write(&payload, b"retained").unwrap();
    past_session_floor(&payload);
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.hooks.open = Box::new(|paths, _timeout| Ok(paths.iter().any(|p| p.ends_with("busy.txt"))));
    assert!(!plan(&run).unwrap().removals.contains(&payload));

    run.hooks.open = Box::new(|_, _timeout| Ok(false));
    let holds = serde_json::json!({ payload.to_string_lossy(): "active evidence" });
    fs::write(&run.holds, holds.to_string()).unwrap();
    let held = plan(&run).unwrap();
    assert!(!held.removals.contains(&payload));
    assert!(kept(&held, &payload).is_some());
}

#[test]
fn foreign_owned_trash_descendant_holds_its_item_but_not_siblings() {
    let uid = unsafe { libc::geteuid() };
    if uid != 0 {
        // Run this fixture separately as root in an isolated container.
        eprintln!("skipping real foreign-owner fixture without chown privilege");
        return;
    }
    let foreign_uid = uid ^ 1;
    for (name, layout) in [
        ("trash-linux-foreign-child", TrashLayout::Linux),
        ("trash-mac-foreign-child", TrashLayout::Mac),
    ] {
        let fx = Fx::new(name);
        let (_, files, _) = trash_paths(&fx, layout);
        let item = files.join("foreign-item");
        fs::create_dir_all(&item).unwrap();
        let foreign = item.join("foreign-child");
        fs::write(&foreign, b"another UID owns this descendant").unwrap();
        past_session_floor(&foreign);
        let sibling = files.join("expired-sibling");
        fs::write(&sibling, b"owned by this UID").unwrap();
        past_session_floor(&sibling);

        use std::os::unix::ffi::OsStrExt;
        let foreign_c = std::ffi::CString::new(foreign.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::chown(foreign_c.as_ptr(), foreign_uid, libc::getegid()) },
            0
        );
        assert_eq!(fs::metadata(&foreign).unwrap().uid(), foreign_uid);
        let cutoff = age();

        let report = sweep(&clean_run(&fx, cutoff)).unwrap();

        assert!(
            report.removed.iter().any(|(path, _)| path == &sibling),
            "{name}"
        );
        assert!(
            !report.removed.iter().any(|(path, _)| path == &item),
            "{name}"
        );
        assert!(foreign.exists() && item.exists(), "{name}");
        assert!(!sibling.exists(), "{name}");
        assert!(report.kept.values().sum::<usize>() > 0, "{name}");
    }
}

#[test]
fn recovery_keeps_a_trash_intent_for_a_different_run_uid() {
    let fx = Fx::new("trash-cross-uid-recovery");
    let foreign_uid = unsafe { libc::geteuid() } ^ 1;
    let original = format!(".Trash-{foreign_uid}/files/foreign-payload");
    let parent = fx.root.join(format!(".Trash-{foreign_uid}/files"));
    fs::create_dir_all(&parent).unwrap();
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", &original, true);
    let intent_path = fx
        .root
        .join(".diskm-expired")
        .join(format!("{nonce}.intent"));
    let mut intent: Intent = serde_json::from_slice(&fs::read(&intent_path).unwrap()).unwrap();
    let meta = fs::symlink_metadata(&parent).unwrap();
    intent.parent_identity = Some((meta.dev(), meta.ino()));
    fs::write(&intent_path, serde_json::to_vec(&intent).unwrap()).unwrap();
    let info = parent.with_file_name("info");
    fs::create_dir_all(&info).unwrap();
    let sidecar = info.join("foreign-payload.trashinfo");
    fs::write(&sidecar, b"original-path=/preserve-foreign-intent").unwrap();
    let run = clean_run(&fx, age());

    let result = sweep(&run);

    assert!(item.join("f").exists());
    assert!(intent_path.is_file());
    assert!(sidecar.is_file());
    assert!(!fx.root.join(original).exists());
    assert!(
        result.is_err(),
        "foreign Trash transaction must fail closed"
    );
}

#[test]
fn trash_directory_moved_away_and_back_after_intent_is_retained() {
    let fx = Fx::new("trash-move-race");
    let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(&files).unwrap();
    let target = files.join("moved-directory");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("payload"), b"keep after move race").unwrap();
    past_session_floor(target.join("payload"));
    let sibling = files.join("inactive-sibling");
    fs::write(&sibling, b"eligible control").unwrap();
    past_session_floor(&sibling);
    let cutoff = age();
    let away = fx.root.join(".hidden-moved-away");
    let once = std::cell::Cell::new(false);
    let target_hook = target.clone();
    let away_hook = away.clone();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.crash = Box::new(move |point| {
        if point == "before-trash-rename" && !once.replace(true) {
            fs::rename(&target_hook, &away_hook).unwrap();
            fs::rename(&away_hook, &target_hook).unwrap();
        }
        false
    });

    let report = sweep(&run).unwrap();

    assert!(target.join("payload").exists());
    assert!(!sibling.exists(), "inactive sibling remains eligible");
    assert!(report.deferred.iter().any(|(path, _)| path == &target));
}

#[test]
fn trash_directory_leases_hold_planned_staged_and_recovered_units() {
    for verdict in ["kept:live-or-unknown-owner", "deferred:lease-unavailable"] {
        let fx = Fx::new("trash-lease-planned");
        let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
        fs::create_dir_all(&files).unwrap();
        let target = files.join("leased-directory");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("payload"), b"leased").unwrap();
        past_session_floor(target.join("payload"));
        let sibling = files.join("inactive-sibling");
        fs::write(&sibling, b"eligible").unwrap();
        past_session_floor(&sibling);
        let cutoff = age();
        let mut run = clean_run(&fx, cutoff);
        run.hooks.lease = Box::new(move |_, original, _| {
            original.ends_with("leased-directory").then_some(verdict)
        });
        let report = sweep(&run).unwrap();
        assert!(target.join("payload").exists(), "{verdict}: planned");
        assert!(!sibling.exists(), "{verdict}: planned sibling");
        assert!(report.kept.values().sum::<usize>() > 0, "{verdict}");

        let fx = Fx::new("trash-lease-staged");
        let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
        fs::create_dir_all(&files).unwrap();
        let target = files.join("leased-directory");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("payload"), b"leased").unwrap();
        past_session_floor(target.join("payload"));
        let sibling = files.join("inactive-sibling");
        fs::write(&sibling, b"eligible").unwrap();
        past_session_floor(&sibling);
        let cutoff = age();
        let mut run = clean_run(&fx, cutoff);
        run.hooks.lease = Box::new(move |_, original, actual| {
            (original.ends_with("leased-directory") && original != actual).then_some(verdict)
        });
        let report = sweep(&run).unwrap();
        assert!(target.join("payload").exists(), "{verdict}: staged");
        assert!(!sibling.exists(), "{verdict}: staged sibling");
        assert!(report.removed.iter().any(|(path, _)| path == &sibling));

        let fx = Fx::new("trash-lease-recovery");
        let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
        fs::create_dir_all(&files).unwrap();
        let original = format!(".Trash-{}/files/leased-directory", unsafe {
            libc::geteuid()
        });
        let (_item, nonce) = stage(&fx, dead_pid(), "deleting", &original, true);
        past_session_floor(_item.join("f"));
        let intent_path = fx
            .root
            .join(".diskm-expired")
            .join(format!("{nonce}.intent"));
        let mut intent: Intent = serde_json::from_slice(&fs::read(&intent_path).unwrap()).unwrap();
        let parent = fs::symlink_metadata(&files).unwrap();
        intent.parent_identity = Some((parent.dev(), parent.ino()));
        fs::write(&intent_path, serde_json::to_vec(&intent).unwrap()).unwrap();
        let sibling = files.join("inactive-sibling");
        fs::write(&sibling, b"eligible").unwrap();
        past_session_floor(&sibling);
        let cutoff = age();
        let mut run = clean_run(&fx, cutoff);
        run.hooks.lease = Box::new(move |_, original, _| {
            original.ends_with("leased-directory").then_some(verdict)
        });
        sweep(&run).unwrap();
        assert!(
            fx.root.join(&original).join("f").exists(),
            "{verdict}: recovery"
        );
        assert!(!sibling.exists(), "{verdict}: recovery sibling");
    }
}

#[test]
fn moving_old_file_into_trash_resets_its_content_age() {
    let fx = Fx::new("trash-move-ctime");
    let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(&files).unwrap();
    let old = fx.file("outside/old.txt");
    past_session_floor(&old);
    let cutoff = age();
    let payload = files.join("old.txt");
    fs::rename(&old, &payload).unwrap();

    let plan = planned(&fx, cutoff);

    assert!(observe(&payload, fx.device(), far(), cutoff).newest_file > cutoff);
    assert!(!plan.removals.contains(&payload));
    assert!(payload.exists());
}

#[test]
fn symlinked_trash_container_is_not_followed() {
    let fx = Fx::new("trash-symlink");
    let outside = fx.root.join(".hidden-outside");
    fs::create_dir_all(outside.join("files")).unwrap();
    fs::write(outside.join("files/old"), b"outside").unwrap();
    let cutoff = age();
    let link = fx
        .root
        .join(format!(".Trash-{}", unsafe { libc::geteuid() }));
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let plan = planned(&fx, cutoff);

    assert!(outside.join("files/old").exists());
    assert!(!plan.removals.iter().any(|p| p.starts_with(&outside)));
    assert!(link.is_symlink());
}

#[test]
fn stale_folder_is_one_removal() {
    let fx = Fx::new("one-removal");
    fx.file("a/deep/f");
    let cutoff = age();
    assert_eq!(planned(&fx, cutoff).removals, vec![fx.root.join("a")]);
}

#[test]
fn fresh_file_does_not_shelter_stale_sibling_folder() {
    let fx = Fx::new("siblings");
    fx.file("old/f");
    let cutoff = age();
    fx.file("fresh/f");
    let plan = planned(&fx, cutoff);
    assert_eq!(plan.removals, vec![fx.root.join("old")]);
    assert_eq!(kept(&plan, &fx.root.join("fresh")), Some("kept:fresh"));
}

#[test]
fn held_descendant_keeps_whole_candidate_and_no_child_is_removed() {
    let fx = Fx::new("held-descendant");
    fx.file("task/keep/e");
    fx.file("task/scratch/f");
    fx.file("task/notes");
    let cutoff = age();
    let run = run_for(&fx, cutoff);
    let holds = serde_json::json!({ fx.root.join("task/keep").to_str().unwrap(): "pr" });
    fs::write(&run.holds, holds.to_string()).unwrap();
    let plan = plan(&run).unwrap();
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert!(kept(&plan, &fx.root.join("task"))
        .unwrap()
        .starts_with("kept:protected-descendant:pr-evidence"));
    assert!(plan
        .kept
        .iter()
        .all(|(path, _)| path.parent() == Some(&fx.root)));
    fs::remove_file(&run.holds).unwrap();
}

#[test]
fn stale_evidence_directory_expires_unless_held_by_evidence_holds() {
    let fx = Fx::new("repo-style-evidence");
    fx.file("wt/docs/evidence/e");
    fx.file("wt/mvp_site/evidence/e");
    fx.file("tmp/wt2/docs/evidence/e");
    fx.file("evidence/top/e");
    fx.file("evidence_held/e");
    let cutoff = age();
    let run = run_for(&fx, cutoff);
    let holds =
        serde_json::json!({ fx.root.join("evidence_held").to_str().unwrap(): "auto:https://pr/1" });
    fs::write(&run.holds, holds.to_string()).unwrap();
    let plan = plan(&run).unwrap();
    let mut removals = plan.removals.clone();
    removals.sort();
    assert_eq!(removals, vec![fx.root.join("tmp/wt2"), fx.root.join("wt")]);
    assert!(fx.root.join("evidence").is_dir());
    assert_eq!(
        kept(&plan, &fx.root.join("evidence/top")),
        Some("kept:protected-subtree:private-backup-required")
    );
    assert_eq!(
        kept(&plan, &fx.root.join("evidence_held")),
        Some("kept:protected-subtree:pr-evidence")
    );
    let _ = fs::remove_file(&run.holds);
}

#[test]
fn evidence_requires_verified_backup_even_after_48_hours_and_keeps_atomic_units() {
    let fx = Fx::new("default-evidence-backup-window");
    let old = fx.file("evidence/worldai2d/old/old.bin");
    let fresh = fx.file("evidence/worldai2d/old/nested/fresh.bin");
    let other = fx.file("evidence/another/only.bin");
    let young = fx.file("evidence/young/only.bin");
    let now = now_ns();
    set_mtime(&old, now - 49 * 3600 * 1_000_000_000);
    set_mtime(&fresh, now - 5 * 3600 * 1_000_000_000);
    set_mtime(&other, now - 49 * 3600 * 1_000_000_000);
    set_mtime(&young, now - 3 * 3600 * 1_000_000_000);
    let run = run_for(&fx, now - 4 * 3600 * 1_000_000_000);

    let preview = plan(&run).unwrap();
    assert!(preview.removals.is_empty(), "{:?}", preview.removals);
    assert_eq!(
        kept(&preview, &fx.root.join("evidence/worldai2d/old")),
        Some("kept:protected-subtree:private-backup-required")
    );
    assert_eq!(
        kept(&preview, &fx.root.join("evidence/another")),
        Some("kept:protected-subtree:private-backup-required")
    );
    assert_eq!(
        kept(&preview, &fx.root.join("evidence/young")),
        Some("kept:fresh")
    );

    // A clean pass without a verified private backup must preserve the same
    // evidence units; the nested fresh file keeps its containing unit whole.
    let mut clean = clean_run(&fx, now - 4 * 3600 * 1_000_000_000);
    clean.observed_now = now;
    let report = sweep(&clean).unwrap();
    assert!(old.exists() && fresh.exists() && other.exists() && young.exists());
    assert!(report.removed.is_empty(), "{:?}", report.removed);

    set_mtime(&fresh, now - 49 * 3600 * 1_000_000_000);
    let aged = plan(&run).unwrap();
    assert!(aged.removals.is_empty(), "{:?}", aged.removals);
    assert_eq!(
        kept(&aged, &fx.root.join("evidence/worldai2d/old")),
        Some("kept:protected-subtree:private-backup-required")
    );
}

#[test]
fn hold_added_after_staged_validation_is_rechecked_before_removal() {
    let fx = Fx::new("late-hold-boundary");
    let candidate = fx.file("candidate/data");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.clean = true;
    let holds_path = run.holds.clone();
    let held_path = candidate.to_string_lossy().into_owned();
    run.hooks.before_finish = Box::new(move |_| {
        fs::write(
            &holds_path,
            serde_json::json!({held_path.clone(): "late PR hold"}).to_string(),
        )
        .unwrap();
    });
    let planned = plan(&run).unwrap();
    let report = apply(&run, &planned).unwrap();
    assert!(
        candidate.exists(),
        "late hold must preserve the staged unit"
    );
    assert!(report.removed.is_empty());
    assert!(report
        .deferred
        .iter()
        .any(|(_, reason)| reason.contains("hold")));
}

#[test]
fn evidence_holds_inside_and_containing_block_ancestors() {
    let fx = Fx::new("holds");
    fx.file("h1/inner/f");
    fx.file("h1/other/f");
    fx.file("h2/f");
    let cutoff = age();
    let run = run_for(&fx, cutoff);
    let holds = serde_json::json!({
        fx.root.join("h1/inner").to_str().unwrap(): "pr 1",
        fx.root.join("h2").to_str().unwrap(): "pr 2",
    });
    fs::write(&run.holds, holds.to_string()).unwrap();
    let plan = plan(&run).unwrap();
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert!(kept(&plan, &fx.root.join("h2"))
        .unwrap()
        .starts_with("kept:protected-subtree"));
    assert!(kept(&plan, &fx.root.join("h1"))
        .unwrap()
        .starts_with("kept:protected-descendant"));
    fs::remove_file(&run.holds).unwrap();
}

#[test]
fn hidden_first_component_not_candidate_but_descendants_are_ordinary() {
    let fx = Fx::new("hidden");
    fx.file(".diskm-ballast/f");
    fx.file("x/.venv/lib/f");
    let cutoff = age();
    assert_eq!(planned(&fx, cutoff).removals, vec![fx.root.join("x")]);
}

#[test]
fn runs_descend_to_run_level_and_leases_protect() {
    let fx = Fx::new("runs");
    fx.file("runs/2026-11-22/repo/done/f");
    fx.file("runs/2026-11-22/repo/live/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.hooks.lease = Box::new(|_, path, _| {
        path.ends_with("live")
            .then_some("kept:live-or-unknown-owner")
    });
    let plan = plan(&run).unwrap();
    assert_eq!(
        plan.removals,
        vec![fx.root.join("runs/2026-11-22/repo/done")]
    );
    assert!(kept(&plan, &fx.root.join("runs/2026-11-22/repo/live"))
        .unwrap()
        .starts_with("kept:protected-subtree"));
}

#[test]
fn split_lifetimes_preserve_held_evidence() {
    let fx = Fx::new("split-lifetimes");
    // The delivery artifacts share a run with an unrelated stale sibling.
    // A held item protects that entire run, while the separate build expires.
    let master = fx.file("runs/20261213/repo/mixed/delivery/master.mp4");
    let notes = fx.file("runs/20261213/repo/mixed/notes.txt");
    fx.file("runs/20261213/repo/build/output.bin");
    let evidence = fx.file("runs/20261213/repo/evidence/report.json");
    let status = fx.file("runs/20261213/repo/status/result.json");
    let cutoff = age();
    fs::write(&status, b"completed").unwrap();

    let run = clean_run(&fx, cutoff);
    let holds = serde_json::json!({
        master.to_str().unwrap(): "pr:https://example.test/delivery",
        evidence.to_str().unwrap(): "pr:https://example.test/evidence",
    });
    fs::write(&run.holds, holds.to_string()).unwrap();

    let planned = plan(&run).unwrap();
    let build = fx.root.join("runs/20261213/repo/build");
    assert_eq!(planned.removals, vec![build.clone()]);
    assert_eq!(
        kept(&planned, &fx.root.join("runs/20261213/repo/mixed")),
        Some("kept:protected-descendant:pr-evidence")
    );
    assert_eq!(
        kept(&planned, &fx.root.join("runs/20261213/repo/evidence")),
        Some("kept:protected-descendant:pr-evidence")
    );
    assert_eq!(
        kept(&planned, &fx.root.join("runs/20261213/repo/status")),
        Some("kept:fresh")
    );

    let report = apply(&run, &planned).unwrap();
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].0, build);
    assert!(!build.exists());
    for retained in [master, notes, evidence] {
        assert_eq!(fs::read(retained).unwrap(), b"x");
    }
    assert_eq!(fs::read(status).unwrap(), b"completed");
    assert_eq!(rows(&fx).len(), 1);
    let _ = fs::remove_file(&run.holds);
}

#[test]
fn lease_protection_by_kind_and_owner_state() {
    use BundleKind::{Build, Evidence, Scratch};
    use OwnerProcessState::{Exited, IdentityChanged, Live, Unavailable};
    for kind in [Scratch, Build, Evidence] {
        assert!(lease_protects(&kind, &Live).is_some());
        assert!(lease_protects(&kind, &Unavailable).is_some());
        assert!(lease_protects(&kind, &Exited).is_none());
        assert!(lease_protects(&kind, &IdentityChanged).is_none());
    }
}

#[test]
fn stale_child_dir_beside_fresh_file_is_kept_with_its_parent() {
    let fx = Fx::new("child-dir");
    fx.file("a/old-dir/f");
    let cutoff = age();
    fx.file("a/fresh");
    let plan = planned(&fx, cutoff);
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert_eq!(kept(&plan, &fx.root.join("a")), Some("kept:fresh"));
    assert!(kept(&plan, &fx.root.join("a/old-dir")).is_none());
}

#[test]
fn fresh_candidate_kept_whole() {
    let fx = Fx::new("fresh-whole");
    fx.file("a/f");
    let cutoff = age();
    fx.file("b/f");
    let plan = planned(&fx, cutoff);
    assert_eq!(plan.removals, vec![fx.root.join("a")]);
    assert_eq!(kept(&plan, &fx.root.join("b")), Some("kept:fresh"));
}

#[test]
fn report_lists_are_capped_and_kept_paths_are_counted() {
    let mut report = Report::default();
    for index in 0..600 {
        report
            .removed
            .push((PathBuf::from(format!("/r/{index}")), 1));
    }
    report.kept.insert("kept:fresh".into(), 15_000);
    report
        .deferred
        .push((PathBuf::from("/d"), "deferred:changed".into()));
    let summary = report.summary();
    assert_eq!(summary["removed"].as_array().unwrap().len(), 500);
    assert_eq!(summary["truncated"]["removed"], 100);
    assert_eq!(summary["kept"]["kept:fresh"], 15_000);
    assert_eq!(summary["deferred"].as_array().unwrap().len(), 1);
    assert!(summary["truncated"]["deferred"].is_null() || summary["truncated"]["deferred"] == 0);
}

#[test]
fn symlink_is_a_link_candidate() {
    let fx = Fx::new("symlink");
    let target = fx.file("target-dir/f");
    std::os::unix::fs::symlink(target.parent().unwrap(), fx.root.join("link")).unwrap();
    let cutoff = age();
    let mut removals = planned(&fx, cutoff).removals;
    removals.sort();
    assert_eq!(
        removals,
        vec![fx.root.join("link"), fx.root.join("target-dir")]
    );
}

// ---- git protection ----

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn init(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    fs::write(path.join("f"), b"1").unwrap();
    git(path, &["add", "f"]);
    git(path, &["commit", "-qm", "one"]);
}

/// A bare repository outside the fixture root that stands in for a remote.
fn hosted(fx: &Fx, repo: &Path) -> PathBuf {
    let bare = fx.root.parent().unwrap().join(format!(
        "{}-remote.git",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = fs::remove_dir_all(&bare);
    git(
        repo,
        &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
    );
    git(repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(repo, &["fetch", "-q", "origin"]);
    bare
}

fn why(plan: &diskm_shadow::scratch_expired::Plan, reason: &str) -> bool {
    plan.kept.iter().any(|(_, kept)| kept.ends_with(reason))
}

#[test]
fn ordinary_expiry_leaves_git_units_to_the_verified_archive_command() {
    let fx = Fx::new("repo-protection");
    let repo = fx.root.join("feature/repo");
    init(&repo);
    let bare = hosted(&fx, &repo);
    let before = git(&bare, &["show-ref"]);
    git(&repo, &["checkout", "-qb", "feature"]);
    fs::write(repo.join("file"), b"new").unwrap();
    git(&repo, &["add", "file"]);
    git(&repo, &["commit", "-qm", "unpublished"]);
    fs::write(repo.join("file"), b"dirty").unwrap();
    let empty = fx.root.join("empty/repo");
    fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "-q"]);
    init(&fx.root.join("missing/repo"));
    fx.file("corrupt/repo/.git/HEAD");
    fx.file("loose/artifact");
    let report = sweep(&clean_run(&fx, age())).unwrap();
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].0, fx.root.join("loose"));
    for name in ["feature", "empty", "missing", "corrupt"] {
        assert!(fx.root.join(name).exists());
    }
    assert_eq!(fs::read(repo.join("file")).unwrap(), b"dirty");
    assert_eq!(before, git(&bare, &["show-ref"]));
    let _ = fs::remove_dir_all(&bare);
}

// ---- transaction, recovery and command line ----

fn log_of(fx: &Fx) -> PathBuf {
    fx.root.parent().unwrap().join(format!(
        "{}-deletions.log",
        fx.root.file_name().unwrap().to_str().unwrap()
    ))
}

fn clean_run(fx: &Fx, cutoff: i64) -> Run {
    let mut run = run_for(fx, cutoff);
    run.clean = true;
    run.log = log_of(fx);
    run.hooks.open = Box::new(|_, _timeout| Ok(false));
    run
}

fn rows(fx: &Fx) -> Vec<String> {
    fs::read_to_string(log_of(fx))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    child.id()
}

/// A stage left by process `pid`, holding `original` in `state`.
fn stage(fx: &Fx, pid: u32, state: &str, original: &str, with_item: bool) -> (PathBuf, String) {
    let nonce = format!("{pid}-{}", now_ns());
    let dir = fx.root.join(".diskm-expired");
    let item = dir.join(&nonce).join("item");
    let original_path = fx.root.join(original);
    if with_item {
        fs::create_dir_all(&item).unwrap();
        fs::write(item.join("f"), b"x").unwrap();
    } else {
        fs::create_dir_all(dir.join(&nonce)).unwrap();
    }
    let info = fs::symlink_metadata(if with_item { &item } else { &fx.root }).unwrap();
    let intent = Intent {
        build: false,
        media: false,
        backup_digest: None,
        state: state.into(),
        original: original.into(),
        device: info.dev(),
        inode: info.ino(),
        parent_identity: None,
        newest: i64::MAX,
        bytes: 1024,
        row: format!(
            "2026-11-22T00:00:00Z\tdiskm-expired\tremove\t1\t{}\t{nonce}\n",
            original_path.display()
        ),
    };
    fs::write(
        dir.join(format!("{nonce}.intent")),
        serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();
    (item, nonce)
}

#[test]
fn dry_run_removes_nothing_and_lists_interrupted_stages() {
    let fx = Fx::new("dry-run");
    fx.file("a/f");
    let (item, nonce) = stage(&fx, dead_pid(), "staged", "gone", true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.clean = false;
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && item.exists());
    assert_eq!(report.would_remove, vec![fx.root.join("a")]);
    assert_eq!(report.interrupted, vec![nonce]);
    assert!(rows(&fx).is_empty());
}

#[test]
fn dry_run_lists_only_candidates_with_a_successful_open_file_check() {
    let fx = Fx::new("dry-run-open-check");
    fx.file("open/f");
    fx.file("free/f");
    fx.file("unknown/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.hooks.open =
        Box::new(
            |paths, _timeout| match paths[0].file_name().and_then(|name| name.to_str()) {
                Some("open") => Ok(true),
                Some("unknown") => Err(std::io::Error::other("probe unavailable")),
                _ => Ok(false),
            },
        );

    let report = sweep(&run).unwrap();

    assert_eq!(report.would_remove, vec![fx.root.join("free")]);
    assert_eq!(
        report.deferred,
        vec![
            (fx.root.join("open"), "deferred:open-file".into()),
            (
                fx.root.join("unknown"),
                "deferred:probe-error:probe unavailable".into()
            )
        ]
    );
    assert!(!report.complete());
    assert!(fx.root.join("open/f").exists() && fx.root.join("free/f").exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn clean_removes_a_stale_folder_and_logs_one_row() {
    let fx = Fx::new("clean");
    fx.file("a/deep/f");
    fx.file("fresh-later/f");
    let cutoff = age();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!fx.root.join("a").exists());
    assert_eq!(report.removed.len(), 2);
    let rows = rows(&fx);
    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains("\tdiskm-expired\tremove\t"));
    assert!(rows
        .iter()
        .any(|row| row.contains(fx.root.join("a").to_str().unwrap())));
    // The stage and intent are gone once the receipt is durable.
    assert_eq!(
        fs::read_dir(fx.root.join(".diskm-expired"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn read_only_tree_is_removed() {
    let fx = Fx::new("read-only");
    let file = fx.file("a/ro/f");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(file.parent().unwrap(), fs::Permissions::from_mode(0o500)).unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!fx.root.join("a").exists());
}

#[test]
fn symlink_is_unlinked_and_its_target_preserved() {
    let fx = Fx::new("symlink-clean");
    let outside = Fx::new("symlink-target");
    let target = outside.file("keep/f");
    std::os::unix::fs::symlink(target.parent().unwrap(), fx.root.join("link")).unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(fs::symlink_metadata(fx.root.join("link")).is_err());
    assert!(target.exists());
}

#[test]
fn candidate_with_a_protected_descendant_is_untouched_by_clean() {
    let fx = Fx::new("parent-stays");
    fx.file("task/evidence/e");
    fx.file("task/scratch/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let holds = serde_json::json!({ fx.root.join("task/evidence").to_str().unwrap(): "pr" });
    fs::write(&run.holds, holds.to_string()).unwrap();
    sweep(&run).unwrap();
    fs::remove_file(&run.holds).unwrap();
    assert!(fx.root.join("task/evidence/e").exists());
    assert!(fx.root.join("task/scratch/f").exists());
}

#[test]
fn incomplete_unit_and_ancestors_are_never_removed() {
    let fx = Fx::new("incomplete");
    fx.file("u/locked/f");
    fx.file("u/ok/f");
    let locked = fx.root.join("u/locked");
    let cutoff = age();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let report = sweep(&clean_run(&fx, cutoff));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    report.unwrap();
    assert!(fx.root.join("u").is_dir() && locked.is_dir());
    assert!(fx.root.join("u/ok").exists());
}

#[test]
fn deadline_stops_without_unverified_removal() {
    let fx = Fx::new("deadline-clean");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.deadline = Instant::now();
    let report = sweep(&run).unwrap();
    assert!(report.timed_out && !report.complete());
    assert!(fx.root.join("a/f").exists());
}

#[test]
fn probe_failure_restores() {
    let fx = Fx::new("probe-fail");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|_, _timeout| Err(std::io::Error::other("lsof failed")));
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && report.removed.is_empty());
    assert!(rows(&fx).is_empty());
}

#[test]
fn staged_tree_with_fresh_content_restores() {
    let fx = Fx::new("fresh-staged");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.after_stage = Box::new(|_, item| fs::write(item.join("late"), b"new").unwrap());
    sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && fx.root.join("a/late").exists());
}

#[test]
fn content_created_during_open_probe_restores_staged_tree() {
    let fx = Fx::new("fresh-during-probe");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|paths, _timeout| {
        if paths[0].file_name().is_some_and(|name| name == "item") {
            fs::write(paths[0].join("late"), b"new")?;
        }
        Ok(false)
    });
    sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists());
    assert!(fx.root.join("a/late").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn mixed_case_holds_cover_the_original_before_and_after_staging() {
    let fx = Fx::new("mixed-holds");
    fx.file("build-123/artifact");
    fx.file("build-1234/artifact");
    let mut run = clean_run(&fx, age());
    let spelling = fx.root.display().to_string();
    let reference = format!(
        "PR 🎯 `{}/Build-123/Artifact`",
        spelling.to_ascii_uppercase()
    );
    let extracted =
        diskm_shadow::evidence_holds::extract(&reference, &[(spelling.clone(), spelling)]);
    let hold = extracted
        .into_iter()
        .next()
        .expect("mixed-case PR reference");
    assert_eq!(hold, fx.root.join("Build-123/Artifact"));
    let data = serde_json::json!({hold.to_str().unwrap(): "pr"}).to_string();
    fs::write(&run.holds, &data).unwrap();
    let preview = plan(&run).unwrap();
    assert_eq!(preview.removals, vec![fx.root.join("build-1234")]);
    fs::write(&run.holds, "{}").unwrap();
    let holds = run.holds.clone();
    run.paths = vec![fx.root.join("build-123")];
    run.hooks.after_stage = Box::new(move |_, _| fs::write(&holds, &data).unwrap());
    let result = sweep(&run).unwrap();
    assert!(result.removed.is_empty());
    assert!(fx.root.join("build-123/artifact").is_file());
    fs::remove_file(&run.holds).unwrap();
}

#[test]
fn hold_added_after_stage_restores() {
    let fx = Fx::new("hold-after-stage");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let (holds, original) = (run.holds.clone(), fx.root.join("a"));
    run.hooks.after_stage = Box::new(move |_, _| {
        fs::write(
            &holds,
            serde_json::json!({original.to_str().unwrap(): "pr"}).to_string(),
        )
        .unwrap();
    });
    sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(fx.root.join("a/f").exists());
}

#[test]
fn hold_added_between_plan_and_stage_keeps_the_candidate() {
    let fx = Fx::new("hold-before-stage");
    fx.file("a/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    fs::write(
        &run.holds,
        serde_json::json!({fx.root.join("a").to_str().unwrap(): "pr"}).to_string(),
    )
    .unwrap();
    let report = apply(&run, &planned).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(fx.root.join("a/f").exists());
    assert_eq!(report.deferred[0].1, "deferred:changed");
}

#[test]
fn content_changed_between_plan_and_stage_defers() {
    let fx = Fx::new("changed");
    fx.file("a/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    fs::write(fx.root.join("a/f"), b"new").unwrap();
    let report = apply(&run, &planned).unwrap();
    assert!(fx.root.join("a/f").exists());
    assert_eq!(report.deferred[0].1, "deferred:changed");
}

#[test]
fn crash_after_removal_replays_the_receipt_once() {
    let fx = Fx::new("crash-replay");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.crash = Box::new(|point| point == "removed");
    assert!(sweep(&run).is_err());
    assert!(!fx.root.join("a").exists() && rows(&fx).is_empty());
    let intents = || {
        fs::read_dir(fx.root.join(".diskm-expired"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".intent"))
            .count()
    };
    assert_eq!(intents(), 1);
    // The crashed process is gone; recovery in a later run reconciles it.
    let mut again = clean_run(&fx, cutoff);
    again.hooks.crash = Box::new(|_| false);
    let nonce_pid = std::process::id();
    let dir = fx.root.join(".diskm-expired");
    for entry in fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let renamed = name.replacen(&format!("{nonce_pid}-"), &format!("{}-", dead_pid()), 1);
        fs::rename(dir.join(&name), dir.join(renamed)).unwrap();
    }
    sweep(&again).unwrap();
    sweep(&again).unwrap();
    assert_eq!(rows(&fx).len(), 1);
    assert_eq!(intents(), 0);
}

#[test]
fn interrupted_staged_dead_pid_is_restored_not_deleted() {
    let fx = Fx::new("recover-staged");
    let (item, _) = stage(&fx, dead_pid(), "staged", "back", true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|_, _timeout| Ok(false));
    sweep(&run).unwrap();
    assert!(fx.root.join("back/f").exists() && !item.exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn interrupted_deleting_dead_pid_is_finished_when_checks_pass() {
    let fx = Fx::new("recover-deleting");
    let (item, _) = stage(&fx, dead_pid(), "deleting", "gone", true);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!item.exists() && !fx.root.join("gone").exists());
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn deleting_stage_with_item_absent_reconciles_the_receipt_once() {
    let fx = Fx::new("recover-absent");
    let (_, nonce) = stage(&fx, dead_pid(), "deleting", "gone", false);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert_eq!(
        rows(&fx).iter().filter(|row| row.contains(&nonce)).count(),
        1
    );
}

#[test]
fn deleting_stage_with_a_new_hold_is_restored_then_kept() {
    let fx = Fx::new("recover-hold");
    let (item, _) = stage(&fx, dead_pid(), "deleting", "held", true);
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({fx.root.join("held").to_str().unwrap(): "pr"}).to_string(),
    )
    .unwrap();
    sweep(&run).unwrap();
    let restored = fx.root.join("held/f").exists();
    sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(restored && fx.root.join("held/f").exists() && !item.exists());
}

#[test]
fn deleting_stage_registered_as_independent_media_is_restored() {
    const CHILD: &str = "DISKM_RECOVERY_MEDIA_TEST_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let scratch = root.join("scratch");
        fs::create_dir_all(&scratch).unwrap();
        let fx = Fx {
            root: scratch.clone(),
        };
        let (item, _) = stage(&fx, dead_pid(), "deleting", "media", true);
        fs::write(
            root.join("media-config.json"),
            r#"{"scratch_independent_media_roots":["media"]}"#,
        )
        .unwrap();
        let run = clean_run(&fx, age());
        sweep(&run).unwrap();
        assert!(scratch.join("media/f").is_file());
        assert!(!item.exists());
        return;
    }

    let root = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("diskm-recovery-media-{}", now_ns()));
    fs::create_dir_all(&root).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "deleting_stage_registered_as_independent_media_is_restored",
        ])
        .env(CHILD, &root)
        .env("DISKM_REGISTRY_TEST_ROOT", &root)
        .env("DISK_MAGICIAN_CONFIG", root.join("media-config.json"))
        .env("HOME", &root)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn restore_blocked_keeps_the_stage_and_intent() {
    let fx = Fx::new("restore-blocked");
    let (item, nonce) = stage(&fx, dead_pid(), "staged", "taken", true);
    let cutoff = age();
    fx.file("taken");
    let run = clean_run(&fx, cutoff);
    for _ in 0..2 {
        sweep(&run).unwrap();
        assert!(item.exists());
        assert!(fx
            .root
            .join(format!(".diskm-expired/{nonce}.intent"))
            .exists());
        assert!(fx.root.join("taken").exists());
    }
}

#[test]
fn live_pid_stage_is_untouched() {
    let fx = Fx::new("live-stage");
    let (item, _) = stage(&fx, std::process::id(), "deleting", "gone", true);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(item.exists());
}

#[test]
fn pressure_sweep_staging_is_never_read_or_removed() {
    let fx = Fx::new("coexist");
    let live = fx.file(&format!(".diskm-remove-{}-root-1/item", std::process::id()));
    let dead = fx.file(&format!(".diskm-remove-{}-root-2/item", dead_pid()));
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(live.exists() && dead.exists());
}

fn keep_alive(args: &str) -> std::process::Child {
    let child = Command::new("sh").args(["-c", args]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    child
}

#[test]
fn open_file_in_the_candidate_restores() {
    let fx = Fx::new("open-file");
    let file = fx.file("a/f");
    let mut child = keep_alive(&format!("exec 3< '{}'; sleep 30", file.display()));
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|paths, timeout| {
        diskm_shadow::scratch_expired::open_paths_any_with_timeout(paths, timeout)
    });
    let report = sweep(&run).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(file.exists() && report.removed.is_empty());
}

#[test]
fn process_working_directory_in_the_candidate_restores() {
    let fx = Fx::new("cwd");
    fx.file("a/f");
    let mut child = keep_alive(&format!("cd '{}' && sleep 30", fx.root.join("a").display()));
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|paths, timeout| {
        diskm_shadow::scratch_expired::open_paths_any_with_timeout(paths, timeout)
    });
    let report = sweep(&run).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(fx.root.join("a/f").exists() && report.removed.is_empty());
}

#[test]
fn expired_with_a_conflicting_option_is_a_usage_error() {
    let args = ["--max-candidates", "1"];
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(["scratch-sweep", "--expired"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{args:?}");
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("--max-candidates"), "{message}");
}

#[test]
fn expired_without_a_registered_scratch_volume_is_a_usage_error() {
    let home = Fx::new("no-registry");
    if cfg!(target_os = "linux") {
        fs::create_dir_all(home.root.join("repo/config")).unwrap();
        fs::write(home.root.join("repo/config/config.json"), "{}").unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--min-hours",
            "4",
            "--deadline-ms",
            "5",
        ])
        .env("HOME", &home.root)
        .env("DISK_MAGICIAN_STATE_DIR", &home.root)
        .env("DISK_MAGICIAN_STATE_REPO", home.root.join("repo"))
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{message}");
    assert!(message.contains("Scratch"), "{message}");
}

// ---- review round: drain, gitfiles, leases, freshness, alternates, races ----

#[test]
fn run_capture_drains_a_listing_larger_than_the_pipe() {
    let mut command = Command::new("sh");
    command.args(["-c", "head -c 8000000 /dev/zero | tr '\\0' x"]);
    let (status, out, _) = run_capture(&mut command, None, Duration::from_secs(20)).unwrap();
    assert!(status.success());
    assert_eq!(out.len(), 8_000_000);
}

#[test]
fn run_capture_times_out_a_stuck_command() {
    let mut command = Command::new("sleep");
    command.arg("5");
    let error = run_capture(&mut command, None, Duration::from_millis(200)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn clean_with_the_real_open_file_probe_removes_a_stale_folder() {
    let fx = Fx::new("real-probe");
    fx.file("a/deep/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.clean = true;
    run.log = log_of(&fx);
    let report = sweep(&run).unwrap();
    assert!(!fx.root.join("a").exists(), "{:?}", report.deferred);
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn ordinary_expiry_preserves_unpushed_external_gitfile_checkout() {
    let fx = Fx::new("external-gitfile");
    let main = fx
        .root
        .parent()
        .unwrap()
        .join(format!("diskm-expired-ext-gf-{}-main", std::process::id()));
    let _ = fs::remove_dir_all(&main);
    init(&main);
    let bare = hosted(&fx, &main);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            fx.root.join("u/wt").to_str().unwrap(),
        ],
    );
    // The `.git` file points to the linked worktree metadata outside Scratch.
    // Its unpushed commit must be archived before deleting this checkout.
    fs::write(fx.root.join("u/wt/g"), b"2").unwrap();
    git(&fx.root.join("u/wt"), &["add", "g"]);
    git(&fx.root.join("u/wt"), &["commit", "-qm", "wt"]);
    let head = git(&fx.root.join("u/wt"), &["rev-parse", "HEAD"])
        .trim()
        .to_owned();

    let cutoff = age();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    let refs = git(
        &bare,
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
    );
    assert!(report.removed.is_empty(), "{:?}", report.removed);
    assert!(fx.root.join("u/wt/g").exists());
    assert!(!refs.contains("refs/heads/wt-branch"));
    assert_eq!(
        git(&fx.root.join("u/wt"), &["rev-parse", "HEAD"]).trim(),
        head
    );
    let _ = fs::remove_dir_all(&main);
    let _ = fs::remove_dir_all(&bare);
}

fn lease_after_plan(reason: &'static str) -> impl Fn(&Path, &Path, &Path) -> Option<&'static str> {
    // Free while planning and revalidating; marked once the tree is staged.
    move |_, original, actual| (original != actual).then_some(reason)
}

#[test]
fn lease_taken_after_planning_restores_the_staged_run() {
    let reason = "kept:live-or-unknown-owner";
    let fx = Fx::new("lease-staged");
    fx.file("runs/2026-11-22/repo/run1/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.lease = Box::new(lease_after_plan(reason));
    let report = sweep(&run).unwrap();
    assert!(
        fx.root.join("runs/2026-11-22/repo/run1/f").exists(),
        "{reason}"
    );
    assert!(report.removed.is_empty() && rows(&fx).is_empty());
}

#[test]
fn deleting_stage_recovery_rechecks_the_lease() {
    let fx = Fx::new("lease-recover");
    let original = "runs/2026-11-22/repo/run1";
    fs::create_dir_all(fx.root.join(original).parent().unwrap()).unwrap();
    let (item, _) = stage(&fx, dead_pid(), "deleting", original, true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.lease = Box::new(lease_after_plan("kept:live-or-unknown-owner"));
    sweep(&run).unwrap();
    assert!(fx.root.join(original).join("f").exists() && !item.exists());
    assert!(rows(&fx).is_empty());
}

fn set_newest(fx: &Fx, nonce: &str, newest: i64) {
    let path = fx.root.join(format!(".diskm-expired/{nonce}.intent"));
    let mut intent: Intent = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    intent.newest = newest;
    fs::write(path, serde_json::to_vec(&intent).unwrap()).unwrap();
}

#[test]
fn deleting_stage_with_a_file_written_during_downtime_is_restored() {
    let fx = Fx::new("recover-fresh-file");
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", "late", true);
    set_newest(&fx, &nonce, now_ns());
    std::thread::sleep(Duration::from_millis(50));
    fs::write(item.join("closed-new-file"), b"authored while down").unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(fx.root.join("late/closed-new-file").exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn deleting_stage_with_only_our_own_removals_is_finished() {
    let fx = Fx::new("recover-partial");
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", "half", true);
    fs::create_dir_all(item.join("gone")).unwrap();
    fs::write(item.join("gone/x"), b"x").unwrap();
    set_newest(&fx, &nonce, now_ns());
    std::thread::sleep(Duration::from_millis(50));
    // The interrupted removal had already deleted one entry: only directory
    // times moved.
    fs::remove_file(item.join("gone/x")).unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!item.exists() && !fx.root.join("half").exists());
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn restore_never_overwrites_a_destination_created_during_the_restore() {
    let fx = Fx::new("restore-race");
    fx.file("a");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|p, _timeout| {
        if p.iter()
            .any(|p| p.to_string_lossy().contains(".diskm-expired"))
        {
            Err(std::io::Error::other("probe failed"))
        } else {
            Ok(false)
        }
    });
    let target = fx.root.join("a");
    run.hooks.crash = Box::new(move |point| {
        if point == "restore" {
            fs::write(&target, b"keep me").unwrap();
        }
        false
    });
    let report = sweep(&run).unwrap();
    assert_eq!(fs::read(fx.root.join("a")).unwrap(), b"keep me");
    assert!(report
        .deferred
        .iter()
        .any(|(_, why)| why == "deferred:restore-blocked"));
    let stages = fs::read_dir(fx.root.join(".diskm-expired"))
        .unwrap()
        .count();
    assert_eq!(stages, 2, "stage directory and intent are both kept");
}

#[test]
fn hidden_entries_under_runs_are_not_candidates() {
    let fx = Fx::new("runs-hidden");
    fx.file("runs/2026-11-22/.DS_Store");
    fx.file("runs/2026-11-22/repo/done/f");
    let cutoff = age();
    assert_eq!(
        planned(&fx, cutoff).removals,
        vec![fx.root.join("runs/2026-11-22/repo/done")]
    );
}

// ---- round three: open-file probe ----

#[test]
fn run_capture_does_not_wait_for_a_descendant_holding_the_pipe() {
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 30 & exit 0"]);
    let started = Instant::now();
    let error = run_capture(&mut command, None, Duration::from_millis(500)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(10));
}

// ---- the open-file probe against a fake lsof ----

/// The script sits beside the fixture root, so `Fx::drop` removes it by name.
fn fake_lsof_path(root: &Path) -> PathBuf {
    root.parent().unwrap().join(format!(
        "{}-fake-lsof",
        root.file_name().unwrap().to_str().unwrap()
    ))
}

fn fake_lsof(fx: &Fx, script: &str) -> PathBuf {
    let path = fake_lsof_path(&fx.root);
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    // A fork in another test thread can briefly hold the script's write
    // descriptor ("text file busy"); run it once until it starts.
    for _ in 0..100 {
        if Command::new(&path).output().is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    path
}

#[test]
fn fake_lsof_script_does_not_outlive_its_fixture() {
    let script = {
        let fx = Fx::new("fake-lsof-leak");
        fake_lsof(&fx, "exit 0")
    };
    assert!(
        !script.exists(),
        "{} leaked into the temp dir",
        script.display()
    );
}

#[test]
fn lsof_warnings_beside_a_complete_listing_do_not_fail_the_probe() {
    let fx = Fx::new("fake-lsof-warn");
    // Linux lsof warns about unreadable mounts yet exits 0 with a full listing.
    let lsof = fake_lsof(
        &fx,
        "echo 'lsof: WARNING: cannot stat() fuse file system' >&2\nprintf 'p1\\nn/elsewhere/x\\np2\\nn/held/dir/file\\n'\nexit 0",
    );
    assert!(open_paths_with(Path::new("/held/dir"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/held/other"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/held/di"), &lsof).unwrap());
}

#[test]
fn a_partial_listing_with_a_failing_status_fails_closed() {
    let fx = Fx::new("fake-lsof-partial");
    // Exit 1 means lsof could not read everything: the candidate may be missing.
    for script in [
        "printf 'p1\\nn/elsewhere/x\\n'\nexit 1",
        "echo 'lsof: error' >&2\nprintf 'p1\\nn/elsewhere/x\\n'\nexit 1",
        "printf 'p1\\nn/elsewhere/x\\n'\nexit 2",
    ] {
        let lsof = fake_lsof(&fx, script);
        assert!(
            open_paths_with(Path::new("/held/dir"), &lsof).is_err(),
            "{script}"
        );
    }
}

#[test]
fn a_candidate_missing_from_a_partial_listing_is_kept() {
    let fx = Fx::new("fake-lsof-kept");
    fx.file("a/f");
    let lsof = fake_lsof(&fx, "printf 'p1\\nn/elsewhere\\n'\nexit 1");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(move |paths, _timeout| {
        diskm_shadow::scratch_expired::open_paths_any_with(paths, &lsof)
    });
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && report.removed.is_empty());
}

#[test]
fn an_unparsable_or_failed_lsof_fails_closed() {
    let fx = Fx::new("fake-lsof-bad");
    for script in [
        "echo 'garbage output'",
        "printf 'p1\\nn/x\\n42rubbish\\n'",
        "echo 'lsof: error' >&2\nexit 2",
        "echo 'lsof: error' >&2\nexit 1",
        "exit 0",
    ] {
        let lsof = fake_lsof(&fx, script);
        assert!(
            open_paths_with(Path::new("/held"), &lsof).is_err(),
            "{script}"
        );
    }
    assert!(open_paths_with(Path::new("/held"), Path::new("/nonexistent/lsof")).is_err());
}

#[test]
fn macos_shaped_listing_with_field_lines_is_parsed() {
    let fx = Fx::new("fake-lsof-macos");
    // macOS lsof also emits `f` (descriptor) lines between `p` and `n`.
    let lsof = fake_lsof(
        &fx,
        "printf 'p123\\nfcwd\\nn/some/dir\\nftxt\\nn/bin/x\\np124\\nf3\\ntREG\\nn/other\\n'",
    );
    assert!(open_paths_with(Path::new("/some/dir"), &lsof).unwrap());
    assert!(open_paths_with(Path::new("/bin/x"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/nowhere"), &lsof).unwrap());
    // Only `n` lines are paths: a descriptor or type value is never matched.
    assert!(!open_paths_with(
        Path::new("/some"),
        &fake_lsof(&fx, "printf 'p1\\nf/some\\nfcwd\\n'")
    )
    .unwrap());
}

#[test]
fn a_listing_without_a_process_line_or_with_stray_lines_fails_closed() {
    let fx = Fx::new("fake-lsof-shape");
    for script in [
        "printf 'fcwd\\nn/x\\n'",
        "printf 'p1\\n/x\\n'",
        "printf 'p1\\n 7\\n'",
        "printf 'p1\\n9\\n'",
        "printf '\\n\\n'",
    ] {
        let lsof = fake_lsof(&fx, script);
        assert!(open_paths_with(Path::new("/x"), &lsof).is_err(), "{script}");
    }
}

#[test]
fn report_with_non_utf8_paths_does_not_panic() {
    use std::os::unix::ffi::OsStrExt;
    let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/r/bad\xff"));
    let mut report = Report::default();
    report.removed.push((odd.clone(), 1));
    report.would_remove.push(odd.clone());
    report.deferred.push((odd, "deferred:incomplete".into()));
    let summary = report.summary();
    assert!(summary["removed"][0][0]
        .as_str()
        .unwrap()
        .starts_with("/r/bad"));
}

#[test]
fn a_non_utf8_run_name_is_deferred_not_removed() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fx::new("non-utf8-run");
    let dir = fx.root.join("runs/2026-11-22/repo");
    fs::create_dir_all(&dir).unwrap();
    let odd = dir.join(std::ffi::OsStr::from_bytes(b"run\xff"));
    if fs::create_dir(&odd).is_err() {
        return; // the filesystem refuses non-UTF-8 names (APFS)
    }
    fs::write(odd.join("f"), b"x").unwrap();
    let cutoff = age();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    report.summary();
    assert!(odd.join("f").exists());
    assert!(
        report
            .kept
            .keys()
            .any(|reason| reason == "deferred:incomplete"),
        "{:?}",
        report.kept
    );
}

// ---- round five: real lease lookup, physical worktree containment ----

static LEASE_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A run under `runs/` with a retired-allocator lease record owned by `pid`,
/// planned through the REAL lease lookup (not the stubbed hook).
fn legacy_lease_plan(
    fx: &Fx,
    damage: impl FnOnce(&Path),
    pid: u32,
) -> diskm_shadow::scratch_expired::Plan {
    let _guard = LEASE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let state = fx.root.parent().unwrap().join(format!(
        "{}-state",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = fs::remove_dir_all(&state);
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &state);
    if cfg!(target_os = "linux") {
        fs::create_dir_all(state.join("repo/config")).unwrap();
        fs::write(state.join("repo/config/config.json"), "{}").unwrap();
        std::env::set_var("DISK_MAGICIAN_STATE_REPO", state.join("repo"));
    }
    let run_dir = fx
        .file("runs/20261101/repo/r1/out")
        .parent()
        .unwrap()
        .to_path_buf();
    let info = fs::metadata(&run_dir).unwrap();
    let record = state.join("worktree_leases/r1.json");
    fs::write(
        &record,
        serde_json::json!({
            "schema_version": 1, "path": run_dir, "creator": "scratch-new", "kind": "build",
            "owner": {"pid": pid, "start_epoch": 1, "comm": "codex"},
            "owners": [{"pid": pid, "start_epoch": 1, "comm": "codex"}],
            "checkout_dev": info.dev(), "checkout_ino": info.ino(), "released_at": null,
        })
        .to_string(),
    )
    .unwrap();
    damage(&record);
    let cutoff = age();
    let mut run = run_for(fx, cutoff);
    run.hooks.lease = diskm_shadow::scratch_expired::Hooks::default().lease;
    let planned = plan(&run);
    let _ = fs::set_permissions(&record, fs::Permissions::from_mode(0o600));
    let _ = fs::remove_dir_all(&state);
    planned.unwrap()
}

#[test]
fn a_legacy_lease_record_made_unreadable_keeps_the_run() {
    let fx = Fx::new("lease-unreadable");
    let plan = legacy_lease_plan(
        &fx,
        |record| fs::set_permissions(record, fs::Permissions::from_mode(0o000)).unwrap(),
        std::process::id(),
    );
    assert!(plan.removals.is_empty(), "{:?}", plan.kept);
    assert!(why(&plan, "lease-unavailable"), "{:?}", plan.kept);
}

#[test]
fn a_malformed_legacy_lease_record_keeps_the_run() {
    let fx = Fx::new("lease-malformed");
    let plan = legacy_lease_plan(
        &fx,
        |record| fs::write(record, b"{ not json").unwrap(),
        std::process::id(),
    );
    assert!(plan.removals.is_empty(), "{:?}", plan.kept);
    assert!(why(&plan, "lease-unavailable"), "{:?}", plan.kept);
}

#[test]
fn legacy_leases_still_decide_by_owner_when_readable() {
    let fx = Fx::new("lease-live");
    let plan = legacy_lease_plan(&fx, |_| {}, std::process::id());
    assert!(
        plan.removals.is_empty() && why(&plan, "live-or-unknown-owner"),
        "{:?}",
        plan.kept
    );
    let fx = Fx::new("lease-exited");
    let plan = legacy_lease_plan(&fx, |_| {}, dead_pid());
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert!(why(&plan, "unfinished-build"), "{:?}", plan.kept);
}

#[test]
fn a_run_with_no_lease_record_at_all_is_unchanged() {
    let fx = Fx::new("lease-absent");
    let plan = legacy_lease_plan(
        &fx,
        |record| fs::remove_file(record).unwrap(),
        std::process::id(),
    );
    assert_eq!(plan.removals, vec![fx.root.join("runs/20261101/repo/r1")]);
}

// ---- the report says why a staged tree was restored ----

fn restore_cause(setup: impl FnOnce(&mut Run)) -> String {
    let fx = Fx::new("restore-cause");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    setup(&mut run);
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists());
    report.deferred[0].1.clone()
}

#[test]
fn a_restored_tree_reports_its_cause() {
    assert_eq!(
        restore_cause(|run| run.hooks.open = Box::new(|p, _timeout| Ok(p
            .iter()
            .any(|p| p.to_string_lossy().contains(".diskm-expired"))))),
        "deferred:restored:open-file"
    );
    assert_eq!(
        restore_cause(|run| run.hooks.open = Box::new(|p, _timeout| {
            if p.iter()
                .any(|p| p.to_string_lossy().contains(".diskm-expired"))
            {
                Err(std::io::Error::other("lsof timeout"))
            } else {
                Ok(false)
            }
        })),
        "deferred:restored:probe-error:lsof timeout"
    );
    assert_eq!(
        restore_cause(|run| run.hooks.after_stage =
            Box::new(|_, item| fs::write(item.join("late"), b"x").unwrap())),
        "deferred:restored:fresh-content"
    );
}

#[test]
fn each_tree_is_checked_right_after_it_is_staged_and_repo_less_trees_skip_the_scan() {
    let fx = Fx::new("check-order");
    fx.file("a/f");
    fx.file("b/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (staged, probed) = (events.clone(), events.clone());
    run.hooks.after_stage = Box::new(move |path, _| {
        staged.borrow_mut().push(format!(
            "stage:{}",
            path.file_name().unwrap().to_str().unwrap()
        ));
    });
    run.hooks.open = Box::new(move |paths, _timeout| {
        probed.borrow_mut().push(format!("open:{}", paths.len()));
        Ok(false)
    });
    // A directory the borrower scan cannot read must not matter to trees
    // without repositories: they never need the scan.
    fx.file("locked/f");
    fs::set_permissions(fx.root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let report = sweep(&run).unwrap();
    fs::set_permissions(fx.root.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        *events.borrow(),
        ["open:1", "stage:a", "open:2", "open:1", "stage:b", "open:2"]
    );
    assert_eq!(report.removed.len(), 2, "{:?}", report.deferred);
}

// ---- round seven: typed lease fields ----

fn retype(field: &'static str, value: serde_json::Value) -> impl FnOnce(&Path) {
    move |record| {
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
        match value {
            serde_json::Value::Null => {
                json.as_object_mut().unwrap().remove(field);
            }
            other => json[field] = other,
        }
        fs::write(record, json.to_string()).unwrap();
    }
}

#[test]
fn a_matching_legacy_record_with_mistyped_fields_keeps_the_run() {
    use serde_json::{json, Value::Null};
    let cases: [(&str, serde_json::Value); 6] = [
        ("checkout_dev", json!("12")),
        ("checkout_ino", json!("34")),
        ("checkout_dev", Null),
        ("owners", Null),
        ("owners", json!([{"pid": "7"}])),
        ("path", json!(5)),
    ];
    for (field, value) in cases {
        let fx = Fx::new("lease-retyped");
        let plan = legacy_lease_plan(&fx, retype(field, value.clone()), dead_pid());
        assert!(
            plan.removals.is_empty(),
            "{field} = {value}: {:?}",
            plan.kept
        );
    }
}

// ---- round eight: diagnostics and unreadable reflogs are not proof ----

fn chmod(path: &Path, mode: u32) {
    let done = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    // Restoring may find the tree gone (removed); locking must succeed.
    assert!(mode != 0 || done.is_ok(), "cannot lock {}", path.display());
}

#[test]
fn open_file_check_also_checks_original_path_when_staged() {
    let fx = Fx::new("open-original");
    let target = fx.root.join("sockdir");
    fx.file("sockdir/sock");
    let mut run = clean_run(&fx, age());
    let orig = target.clone();
    run.hooks.open = Box::new(move |paths, _timeout| Ok(paths.contains(&orig.as_path())));
    let report = sweep(&run).unwrap();
    assert!(target.exists() && report.removed.is_empty());
}

#[test]
fn runs_beneath_an_evidence_named_directory_are_judged_by_their_lease() {
    let fx = Fx::new("evidence-ancestor");
    fx.file("runs/2026-11-22/evidence/run1/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.hooks.lease = Box::new(|_, _, _| Some("kept:live-or-unknown-owner"));
    let held = plan(&run).unwrap();
    assert!(held.removals.is_empty(), "{:?}", held.removals);
    assert_eq!(
        kept(&held, &fx.root.join("runs/2026-11-22/evidence/run1")),
        Some("kept:protected-subtree:kept:live-or-unknown-owner")
    );
    assert_eq!(
        planned(&fx, cutoff).removals,
        vec![fx.root.join("runs/2026-11-22/evidence/run1")]
    );
}

#[test]
fn open_paths_with_decodes_escaped_lsof_names() {
    let fx = Fx::new("lsof-escape");
    let script = fx.root.join("fake-lsof");
    let target = fx.root.join("dir\nwith\tnewline");
    let escaped = format!(
        "p123\nn{}/sock\n",
        fx.root.join("dir\\nwith\\tnewline").display()
    );
    fs::write(&script, format!("#!/bin/sh\nprintf '%s' '{escaped}'\n")).unwrap();
    chmod(&script, 0o700);
    assert!(open_paths_with(&target, &script).unwrap());
}

#[test]
fn incomplete_observation_marks_report_incomplete() {
    let fx = Fx::new("report-incomplete");
    fx.file("locked/f");
    let cutoff = age();
    chmod(&fx.root.join("locked"), 0o000);
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    chmod(&fx.root.join("locked"), 0o700);
    assert!(!report.timed_out && !report.complete());
    for reason in [
        "deferred:restored:incomplete:unreadable",
        "deferred:restored:probe-error:lsof",
    ] {
        let mut r = diskm_shadow::scratch_expired::Report::default();
        r.deferred.push(("c".into(), reason.into()));
        assert!(!r.complete(), "{reason}");
    }
    for reason in [
        "deferred:incomplete",
        "kept:protected-subtree:deferred:lease-unavailable",
    ] {
        let mut r = diskm_shadow::scratch_expired::Report::default();
        r.kept.insert(reason.into(), 1);
        assert!(!r.complete(), "{reason}");
    }
}

#[test]
fn pre_stage_open_check_skips_staging() {
    let fx = Fx::new("pre-stage-open");
    fx.file("live/f");
    let mut run = clean_run(&fx, age());
    let staged = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = staged.clone();
    run.hooks.open = Box::new(|_, _timeout| Ok(true));
    run.hooks.after_stage = Box::new(move |_, _| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let report = sweep(&run).unwrap();
    assert!(!staged.load(std::sync::atomic::Ordering::SeqCst));
    assert!(fx.root.join("live/f").exists() && report.removed.is_empty());
}

#[test]
fn top_level_file_age_is_its_content_mtime_not_ctime() {
    let fx = Fx::new("top-file-ctime");
    let file = fx.file("top.txt");
    let cutoff = age();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(planned(&fx, cutoff).removals, vec![file.clone()]);
    fs::write(&file, b"fresh").unwrap();
    assert_eq!(kept(&planned(&fx, cutoff), &file), Some("kept:fresh"));
}

#[test]
fn lsof_target_fs_warning_fails_closed() {
    let fx = Fx::new("lsof-target-warn");
    let lsof = fake_lsof(
        &fx,
        "echo 'lsof: WARNING: cannot stat() tmpfs file system /held' >&2\necho '      Output information may be incomplete.' >&2\nprintf 'p1\\nn/elsewhere/x\\n'\nexit 0",
    );
    assert!(open_paths_with(Path::new("/held/dir"), &lsof).is_err());
    assert!(!open_paths_with(Path::new("/other/dir"), &lsof).unwrap());
}

#[test]
fn recovery_rejects_symlink_stage_and_escaping_original() {
    let fx = Fx::new("recover-escape");
    let outside = fx.root.parent().unwrap().join("recover-outside-target");
    fs::create_dir_all(&outside).unwrap();
    let stages = fx.root.join(".diskm-expired");
    fs::create_dir_all(&stages).unwrap();
    let stage = stages.join("999999-1");
    std::os::unix::fs::symlink(&outside, &stage).unwrap();
    fs::write(
        stages.join("999999-1.intent"),
        serde_json::json!({
            "state": "deleting", "original": "gone", "device": 1, "inode": 1, "newest": 0,
            "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    let err = sweep(&clean_run(&fx, age())).err().unwrap();
    assert!(err.to_string().contains("unsafe stage"), "{err}");
    let _ = fs::remove_dir_all(&outside);

    let fx2 = Fx::new("recover-escape-orig");
    let stages2 = fx2.root.join(".diskm-expired");
    fs::create_dir_all(stages2.join("999999-2")).unwrap();
    fs::write(
        stages2.join("999999-2.intent"),
        serde_json::json!({
            "state": "staged", "original": "../outside", "device": 1, "inode": 1, "newest": 0,
            "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    let err2 = sweep(&clean_run(&fx2, age())).err().unwrap();
    assert!(err2.to_string().contains("unsafe original path"), "{err2}");
}

#[test]
fn recovery_rejects_symlink_staging_root() {
    let fx = Fx::new("recover-root-link");
    let outside = fx.root.parent().unwrap().join("recover-root-outside");
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(outside.join("999999-1")).unwrap();
    let target = outside.join("999999-1/item");
    fs::write(&target, b"keep").unwrap();
    let info = fs::symlink_metadata(&target).unwrap();
    fs::write(
        outside.join("999999-1.intent"),
        serde_json::json!({
            "state": "deleting", "original": "gone", "device": info.dev(), "inode": info.ino(),
            "newest": 0, "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, fx.root.join(".diskm-expired")).unwrap();
    let err = sweep(&clean_run(&fx, age())).err().unwrap();
    assert!(err.to_string().contains("unsafe staging root"), "{err}");
    assert!(target.exists());
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn revalidation_lease_unavailable_marks_report_incomplete() {
    let fx = Fx::new("reval-lease-err");
    fx.file("runs/20261101/repo/r1/out");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals.len(), 1);
    run.hooks.lease = Box::new(|_, _, _| Some("deferred:lease-unavailable"));
    let report = apply(&run, &planned).unwrap();
    assert!(!report.complete() && report.removed.is_empty());
}

#[test]
fn restore_blocked_marks_report_incomplete() {
    let mut r = diskm_shadow::scratch_expired::Report::default();
    r.deferred
        .push(("x".into(), "deferred:restore-blocked".into()));
    assert!(!r.complete());
}

#[test]
fn recovery_restores_when_new_dir_added_during_deleting() {
    let fx = Fx::new("recover-new-dir");
    fx.file("folder/old");
    let cutoff = age();
    let stages = fx.root.join(".diskm-expired");
    fs::create_dir_all(stages.join("999999-1/item")).unwrap();
    fs::rename(fx.root.join("folder"), stages.join("999999-1/item")).unwrap();
    let info = fs::symlink_metadata(stages.join("999999-1/item")).unwrap();
    fs::write(
        stages.join("999999-1.intent"),
        serde_json::json!({
            "state": "deleting", "original": "folder", "device": info.dev(),
            "inode": info.ino(), "newest": cutoff - 1_000_000_000, "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(stages.join("999999-1/item/new-directory")).unwrap();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(
        fx.root.join("folder/new-directory").exists(),
        "{:?}",
        report.deferred
    );
    assert!(report.removed.is_empty());
}

struct RestorePerms(Vec<PathBuf>);
impl Drop for RestorePerms {
    fn drop(&mut self) {
        for dir in &self.0 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_volume_metadata_dirs_do_not_blind_sweep() {
    let fx = Fx::new("macos-vol-meta");
    fx.file("u/artifact");

    let mut guard = RestorePerms(Vec::new());
    for name in [
        ".DocumentRevisions-V100",
        ".Spotlight-V100",
        ".TemporaryItems",
        ".Trashes",
        ".fseventsd",
    ] {
        let dir = fx.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        guard.0.push(dir);
    }

    let run = clean_run(&fx, age());
    let report = sweep(&run).unwrap();

    assert!(
        report.complete(),
        "sweep should complete cleanly: deferred={:?} kept={:?}",
        report.deferred,
        report.kept
    );
    assert!(
        report.removed.iter().any(|(p, _)| p == &fx.root.join("u")),
        "disposable output should be removed through plan+apply: deferred={:?} kept={:?}",
        report.deferred,
        report.kept
    );
    assert!(!fx.root.join("u").exists());
    for dir in &guard.0 {
        assert!(dir.exists(), "volume metadata dir must not be removed");
    }
}

#[test]
fn unreadable_dir_is_deferred_and_does_not_blind_unrelated_candidates() {
    let fx = Fx::new("unreadable-local-only");
    let hidden = fx.root.join(".custom-hidden");
    fs::create_dir_all(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let locked = fx.root.join("locked");
    fx.file("locked/secret");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = RestorePerms(vec![hidden, locked.clone()]);
    fx.file("stale-repo/artifact");

    let report = sweep(&clean_run(&fx, age())).unwrap();

    assert!(
        report
            .removed
            .iter()
            .any(|(p, _)| p == &fx.root.join("stale-repo")),
        "unrelated stale output must not be blocked by unreadable dirs: {:?}",
        report.kept
    );
    assert!(!fx.root.join("stale-repo").exists());
    assert!(locked.exists());
    assert_eq!(report.kept.get("deferred:incomplete"), Some(&1));
    assert!(!report.complete());
    assert!(
        report
            .unreadable_sources
            .iter()
            .any(|s| s.starts_with(locked.to_str().unwrap())),
        "{:?}",
        report.unreadable_sources
    );
}

#[test]
fn cli_parses_exact_expired_scope_without_admitting_an_unregistered_root() {
    let fx = Fx::new("expired-cli-scope");
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(["scratch-sweep", "--expired", "--path"])
        .arg(fx.file("not-registered"))
        .env("DISK_MAGICIAN_CONFIG", fx.root.join("missing-config"))
        .env("DISK_MAGICIAN_STATE_DIR", &fx.root)
        .env("HOME", &fx.root)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!error.contains("drop --root system-tmp, --path"), "{error}");
    assert!(fx.root.join("not-registered").exists());
}

#[test]
fn exact_scope_preserves_other_units_holds_and_prior_intents() {
    let fx = Fx::new("exact");
    let selected = fx.root.join("selected");
    let held = fx.root.join("held");
    let unrelated = fx.file("other/leaf");
    let nested = fx.file("selected/nested/leaf");
    fx.file("held/leaf");
    let (staged, _) = stage(&fx, dead_pid(), "staged", "previous", true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({(held.to_string_lossy()):"fixture"}).to_string(),
    )
    .unwrap();
    run.paths = vec![nested.clone()];
    assert!(plan(&run).is_err());
    assert!(nested.exists());
    run.paths = vec![selected.clone()];
    run.clean = false;
    assert_eq!(sweep(&run).unwrap().would_remove, vec![selected.clone()]);
    assert!(selected.exists());
    run.clean = true;
    run.paths = vec![selected.clone(), held.clone()];
    let report = sweep(&run).unwrap();
    assert_eq!(
        report.removed.iter().map(|(p, _)| p).collect::<Vec<_>>(),
        vec![&selected]
    );
    assert!(held.exists() && unrelated.exists() && staged.exists());
    assert_eq!(rows(&fx).len(), 1);
    assert!(!fx.root.join("previous").exists());
    run.paths.clear();
    let report = sweep(&run).unwrap();
    assert!(!staged.exists());
    assert!(
        fx.root.join("previous/leaf").exists() || fx.root.join("previous/f").exists(),
        "{:?}",
        report.deferred
    );
}

#[test]
fn eligible_unit_needs_two_fresh_open_listings_not_three() {
    let fx = Fx::new("open-probe-count");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let observed = calls.clone();
    run.hooks.open = Box::new(move |_, _timeout| {
        observed.set(observed.get() + 1);
        Ok(false)
    });
    let report = sweep(&run).unwrap();
    assert_eq!(report.removed.len(), 1);
    assert_eq!(calls.get(), 2, "fresh before and after staging");
}

#[test]
fn grouped_open_listing_fails_closed_for_either_prefix() {
    use diskm_shadow::scratch_expired::open_paths_any_with;
    let fx = Fx::new("grouped-probe");
    let original = fx.root.join("original");
    let staged = fx.root.join("staged");
    let paths = &[original.as_path(), staged.as_path()];
    #[cfg(target_os = "macos")]
    {
        let other_case = original.display().to_string().to_ascii_uppercase();
        let busy = fake_lsof(&fx, &format!("printf 'p91\\nfcwd\\nn{other_case}/leaf\\n'"));
        assert!(open_paths_any_with(paths, &busy).unwrap());
        let warning = fake_lsof(&fx, &format!(
            "printf 'p91\\nn/other\\n'; printf 'lsof: WARNING: cannot stat() file system {other_case}\\n' >&2"));
        assert!(open_paths_any_with(paths, &warning).is_err());
    }
    for target in paths {
        let hit = fake_lsof(
            &fx,
            &format!("printf 'p99\\nn{}/leaf\\n'", target.display()),
        );
        assert!(open_paths_any_with(paths, &hit).unwrap());
        let warning = fake_lsof(&fx, &format!(
            "printf 'p99\\nn/elsewhere\\n'; printf 'lsof: WARNING: cannot stat() file system {}\\nOutput information may be incomplete.\\n' >&2",
            target.display()
        ));
        assert!(open_paths_any_with(paths, &warning).is_err());
    }
    let near = fake_lsof(
        &fx,
        &format!("printf 'p99\\nn{}-other/leaf\\n'", original.display()),
    );
    assert!(!open_paths_any_with(paths, &near).unwrap());
}

#[test]
fn exact_mode_rejects_non_directory_path() {
    let fx = Fx::new("exact-non-dir");
    let leaf = fx.file("file-not-directory");
    let mut run = clean_run(&fx, age());
    run.paths = vec![leaf];
    assert!(plan(&run).is_err());
}

#[test]
fn parallel_plan_preserves_deterministic_order() {
    let fx = Fx::new("parallel-plan");
    for i in 0..16 {
        fx.file(&format!("stale-{i:02}/payload.txt"));
    }
    let cutoff = age();
    fx.file("fresh-00/recent.txt");
    let run = clean_run(&fx, cutoff);
    let first = plan(&run).unwrap();
    let second = plan(&run).unwrap();
    let expected: Vec<PathBuf> = (0..16)
        .map(|i| fx.root.join(format!("stale-{i:02}")))
        .collect();
    assert_eq!(first.removals, expected);
    assert_eq!(second.removals, expected);
    assert_eq!(first.kept, second.kept);
    assert!(first
        .kept
        .iter()
        .any(|(p, r)| p == &fx.root.join("fresh-00") && r == "kept:fresh"));
}

#[test]
fn umbrella_containers_descend_one_level_and_preserve_umbrella_dir() {
    let fx = Fx::new("umbrella-descent");
    fx.file("tmp/stale-dir/payload");
    fx.file("tmp/stale-file");
    fx.file("tmp/held-dir/payload");
    fx.file("tmp/open-dir/payload");
    fx.file("tmp/.hidden-keep/secret");
    fx.file("worldarchitect.ai/stale-wt/payload");
    fx.file("worldarchitect.ai/held-wt/payload");

    let cutoff = age();
    fx.file("tmp/fresh-dir/recent");
    fx.file("worldarchitect.ai/fresh-wt/recent");

    let open_target = fx.root.join("tmp/open-dir");
    let mut run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({
            fx.root.join("tmp/held-dir").to_str().unwrap(): "auto:https://pr/1",
            fx.root.join("worldarchitect.ai/held-wt").to_str().unwrap(): "auto:https://pr/2",
        })
        .to_string(),
    )
    .unwrap();
    run.hooks.open = Box::new(move |paths, _timeout| Ok(paths.contains(&open_target.as_path())));

    let planned = plan(&run).unwrap();
    let mut removals = planned.removals.clone();
    removals.sort();
    assert_eq!(
        removals,
        vec![
            fx.root.join("tmp/open-dir"),
            fx.root.join("tmp/stale-dir"),
            fx.root.join("tmp/stale-file"),
            fx.root.join("worldarchitect.ai/stale-wt"),
        ]
    );
    assert_eq!(
        kept(&planned, &fx.root.join("tmp/fresh-dir")),
        Some("kept:fresh")
    );
    assert_eq!(
        kept(&planned, &fx.root.join("worldarchitect.ai/fresh-wt")),
        Some("kept:fresh")
    );
    assert_eq!(
        kept(&planned, &fx.root.join("tmp/held-dir")),
        Some("kept:protected-subtree:pr-evidence")
    );
    assert_eq!(
        kept(&planned, &fx.root.join("worldarchitect.ai/held-wt")),
        Some("kept:protected-subtree:pr-evidence")
    );
    assert!(kept(&planned, &fx.root.join("tmp/.hidden-keep")).is_none());

    let report = apply(&run, &planned).unwrap();
    let _ = fs::remove_file(&run.holds);
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            fx.root.join("tmp/stale-dir"),
            fx.root.join("tmp/stale-file"),
            fx.root.join("worldarchitect.ai/stale-wt"),
        ]
    );
    assert!(report
        .deferred
        .iter()
        .any(|(p, why)| p == &fx.root.join("tmp/open-dir") && why == "deferred:open-file"));
    assert!(fx.root.join("tmp").is_dir());
    assert!(fx.root.join("worldarchitect.ai").is_dir());
    assert!(fx.root.join("tmp/fresh-dir/recent").exists());
    assert!(fx.root.join("tmp/held-dir/payload").exists());
    assert!(fx.root.join("tmp/open-dir/payload").exists());
    assert!(fx.root.join("tmp/.hidden-keep/secret").exists());
    assert!(fx.root.join("worldarchitect.ai/fresh-wt/recent").exists());
    assert!(fx.root.join("worldarchitect.ai/held-wt/payload").exists());
}

#[test]
fn umbrella_dir_survives_when_all_children_are_removed() {
    let fx = Fx::new("umbrella-empty");
    fx.file("tmp/old-a/f");
    fx.file("worldarchitect.ai/old-b/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let report = sweep(&run).unwrap();
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            fx.root.join("tmp/old-a"),
            fx.root.join("worldarchitect.ai/old-b"),
        ]
    );
    assert!(fx.root.join("tmp").is_dir());
    assert!(fx.root.join("worldarchitect.ai").is_dir());
}

#[test]
fn system_tmp_expired_sweeps_stale_user_entries_and_preserves_protected() {
    let fx = Fx::new("sys-tmp");
    fx.file("state.sqlite");
    fx.file("MEMORY.md");
    fx.file("old-dir/payload");
    let old_file = fx.file("old-file");
    let old_link = fx.root.join("old-link");
    std::os::unix::fs::symlink(fx.root.join("old-dir"), &old_link).unwrap();
    fx.file("tmux-1000/sock");
    fx.file("ssh-agent/s");
    fx.file("com.apple.launchd.foo/bar");
    fx.file("systemd-private-123/tmp");
    fx.file("snap-private-tmp/x");
    fx.file(".X11-unix/X0");
    fx.file(".diskm-expired/old");
    let fifo = fx.root.join("stale-fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    fx.file("held-dir/payload");
    fx.file("open-dir/payload");

    let cutoff = age();
    fx.file("fresh-dir/recent");

    let open_target = fx.root.join("open-dir");
    let mut run = clean_run(&fx, cutoff);
    run.system_tmp = true;
    fs::write(
        &run.holds,
        serde_json::json!({ fx.root.join("held-dir").to_str().unwrap(): "auto:https://pr/1" })
            .to_string(),
    )
    .unwrap();
    run.hooks.open = Box::new(move |paths, _timeout| Ok(paths.contains(&open_target.as_path())));

    let report = sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![fx.root.join("old-dir"), old_file, old_link.clone()]
    );
    assert!(!fx.root.join("old-dir").exists());
    assert!(!fx.root.join("old-file").exists());
    assert!(fs::symlink_metadata(&old_link).is_err());

    for keep in [
        "tmux-1000/sock",
        "ssh-agent/s",
        "com.apple.launchd.foo/bar",
        "systemd-private-123/tmp",
        "snap-private-tmp/x",
        ".X11-unix/X0",
        ".diskm-expired/old",
        "stale-fifo",
        "state.sqlite",
        "MEMORY.md",
        "held-dir/payload",
        "open-dir/payload",
        "fresh-dir/recent",
    ] {
        assert!(fx.root.join(keep).exists(), "missing {keep}");
    }

    let uid = unsafe { libc::geteuid() };
    let stages = fx.root.join(format!(".diskm-expired-{uid}"));
    let meta = fs::symlink_metadata(&stages).unwrap();
    assert_eq!(meta.uid(), uid);
    assert_eq!(meta.mode() & 0o777, 0o700);
}

#[test]
fn system_tmp_skips_other_uid_and_dotfiles_without_marking_incomplete() {
    let fx = Fx::new("sys-tmp-uid");
    fx.file("other-user-dir/f");
    let hidden = fx.root.join(".X11-unix");
    fs::create_dir_all(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = RestorePerms(vec![hidden]);

    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.system_tmp = true;
    run.owner_uid = Some(unsafe { libc::geteuid() } + 1);

    let report = sweep(&run).unwrap();
    assert!(report.complete(), "{:?}", report.summary());
    assert!(report.removed.is_empty());
    assert!(fx.root.join("other-user-dir/f").exists());
}

#[test]
fn system_tmp_rejects_insecure_staging_dir_and_allows_exact_file_path() {
    let fx = Fx::new("sys-tmp-stage");
    let target = fx.file("stale-file");
    let uid = unsafe { libc::geteuid() };
    let stages = fx.root.join(format!(".diskm-expired-{uid}"));
    fs::create_dir(&stages).unwrap();
    fs::set_permissions(&stages, fs::Permissions::from_mode(0o755)).unwrap();

    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.system_tmp = true;
    run.paths = vec![target.clone()];
    assert!(sweep(&run).is_err());
    assert!(target.exists());

    fs::set_permissions(&stages, fs::Permissions::from_mode(0o700)).unwrap();
    let report = sweep(&run).unwrap();
    assert_eq!(report.removed.len(), 1);
    assert!(!target.exists());
}

#[test]
fn system_tmp_cli_accepts_expired_with_root_system_tmp() {
    let fx = Fx::new("sys-tmp-cli");
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--root",
            "system-tmp",
            "--deadline-ms",
            "5000",
        ])
        .env("HOME", &fx.root)
        .env("DISK_MAGICIAN_STATE_DIR", &fx.root)
        .output()
        .unwrap();
    assert_ne!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    if body["roots"].is_array() {
        body = body["roots"][0].clone(); // macOS: /tmp and the per-user temp dir
    }
    assert_eq!(body["clean"], false);
    assert!(body["report"].is_object());
}

#[cfg(target_os = "linux")]
#[test]
fn cli_open_directory_deferral_has_success_receipt() {
    let candidate = Fx::new("cli-open-only");
    let state = Fx::new("cli-open-state");
    assert!(Command::new("touch")
        .args(["-d", "5 hours ago"])
        .arg(&candidate.root)
        .status()
        .unwrap()
        .success());
    let mut holder = Command::new("sleep")
        .arg("30")
        .current_dir(&candidate.root)
        .spawn()
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--root",
            "system-tmp",
            "--clean",
            "--min-hours",
            "4",
            "--path",
        ])
        .arg(&candidate.root)
        .env("HOME", &state.root)
        .env("DISK_MAGICIAN_STATE_DIR", &state.root)
        .env(
            "DISK_MAGICIAN_DELETION_LOG",
            state.root.join("deletions.log"),
        )
        .output()
        .unwrap();
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["status"], "expired_sweep");
    assert_eq!(body["report"]["deferred"][0][1], "deferred:open-file");
    assert!(candidate.root.exists());
    let receipts = state.root.join("receipts/tmp_sweep");
    let path = fs::read_dir(receipts)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let receipt: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(receipt["outcome"], "success");
}

#[cfg(target_os = "linux")]
#[test]
fn cli_unreadable_subtree_reports_partial_without_a_known_git_repo() {
    let candidate = Fx::new("cli-blind");
    let state = Fx::new("cli-blind-state");
    let hidden = candidate.root.join("unreadable");
    fs::create_dir(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&hidden).is_ok() {
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--root",
            "system-tmp",
            "--path",
        ])
        .arg(&candidate.root)
        .env("HOME", &state.root)
        .env("DISK_MAGICIAN_STATE_DIR", &state.root)
        .output();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(75));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "partial");
    assert_eq!(report["report"]["deferred"][0][1], "deferred:incomplete");
    let receipt = fs::read_dir(state.root.join("receipts/tmp_sweep"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&fs::read(receipt.path()).unwrap()).unwrap();
    assert_eq!(body["outcome"], "partial");
}

// ---- read-only reclaim report ----

fn set_mtime(path: &Path, ns: i64) {
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    let ts = libc::timespec {
        tv_sec: ns.div_euclid(1_000_000_000),
        tv_nsec: ns.rem_euclid(1_000_000_000),
    };
    let times = [ts, ts];
    assert_eq!(
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        },
        0
    );
}

fn units_of(fx: &Fx, cutoff: i64) -> serde_json::Value {
    let run = run_for(fx, cutoff);
    apply(&run, &plan(&run).unwrap()).unwrap().summary()
}

fn unit<'a>(summary: &'a serde_json::Value, path: &Path) -> &'a serde_json::Value {
    summary["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["path"] == path.to_str().unwrap())
        .unwrap_or_else(|| panic!("no unit {} in {summary}", path.display()))
}

#[test]
fn expired_uses_content_mtime_for_age() {
    let fx = Fx::new("content-mtime");
    let edge = [
        fx.file("edge/before"),
        fx.file("edge/at"),
        fx.file("edge/after"),
    ];
    let meta = fx.file("meta/old");
    let cutoff = age();
    for (file, delta) in edge.iter().zip([-1, 0, 1]) {
        set_mtime(file, cutoff + delta);
    }
    set_mtime(&meta, cutoff - 5_000_000_000);
    fs::set_permissions(&meta, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(fx.root.join("meta/tmp"), b"y").unwrap();
    fs::remove_file(fx.root.join("meta/tmp")).unwrap();
    let summary = units_of(&fx, cutoff);
    let e = unit(&summary, &fx.root.join("edge"));
    assert_eq!(
        (e["files"].as_u64(), e["old_files"].as_u64()),
        (Some(3), Some(2))
    );
    assert_eq!(e["newest_content_ns"].as_i64(), Some(cutoff + 1));
    let m = unit(&summary, &fx.root.join("meta"));
    assert!(m["newest_content_ns"].as_i64().unwrap() < cutoff, "{m}");
    assert!(m["newest_metadata_ns"].as_i64().unwrap() > cutoff, "{m}");
    assert_eq!(m["old_files"], 1);
    assert_eq!(m["disposition"], "eligible", "{m}");
}

#[test]
fn expired_accounts_for_old_bytes_and_gaps() {
    let fx = Fx::new("accounting");
    let a = fx.file("elig/a");
    fs::write(&a, vec![7u8; 100_000]).unwrap();
    fs::hard_link(&a, fx.root.join("elig/a-link")).unwrap();
    fx.file("held/payload");
    fx.file("blind/ok");
    fx.file("blind/locked/x");
    let locked = fx.root.join("blind/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let cutoff = age();
    fx.file("mixed/recent");
    set_mtime(&fx.file("mixed/old"), cutoff - 5_000_000_000);
    let run = run_for(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({ fx.root.join("held").to_str().unwrap(): "auto:https://pr/1" })
            .to_string(),
    )
    .unwrap();
    let summary = apply(&run, &plan(&run).unwrap()).unwrap().summary();
    let _ = fs::remove_file(&run.holds);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    let e = unit(&summary, &fx.root.join("elig"));
    assert_eq!(e["disposition"], "eligible");
    assert_eq!(e["files"], 1, "hardlinks inside a unit count once: {e}");
    let bytes = e["bytes"].as_u64().unwrap();
    assert!(bytes >= 100_000);
    assert_eq!(
        (e["old_bytes"].as_u64(), e["eligible_bytes"].as_u64()),
        (Some(bytes), Some(bytes))
    );
    let h = unit(&summary, &fx.root.join("held"));
    assert!(
        h["disposition"].as_str().unwrap().starts_with("kept:"),
        "{h}"
    );
    assert!(
        h["bytes"].as_u64().unwrap() > 0 && h["eligible_bytes"] == 0,
        "{h}"
    );
    let b = unit(&summary, &fx.root.join("blind"));
    assert!(b["gaps"][0].as_str().unwrap().contains("locked"), "{b}");
    let m = unit(&summary, &fx.root.join("mixed"));
    assert!(
        m["old_bytes"].as_u64().unwrap() > 0 && m["eligible_bytes"] == 0,
        "{m}"
    );
    assert_eq!(m["files"], 2);
    let t = &summary["totals"];
    assert_eq!(t["eligible_bytes"].as_u64().unwrap(), bytes);
    assert_eq!(t["gap_units"], 1);
}

fn user_tmp_fixture(name: &str) -> (PathBuf, PathBuf) {
    let base = fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let stale = base.join("user-tmp/stale-dir");
    fs::create_dir_all(&stale).unwrap();
    let five_hours = Duration::from_secs(5 * 3600);
    let dir = fs::File::open(&stale).unwrap();
    dir.set_modified(SystemTime::now() - five_hours).unwrap();
    (base, stale)
}

#[test]
fn per_user_temp_root_is_swept_beside_tmp() {
    let (base, stale) = user_tmp_fixture("per-user-tmp");
    let sweep = |clean: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
        command.args(["scratch-sweep", "--expired", "--root", "system-tmp"]);
        command.args(["--min-hours", "4", "--path"]).arg(&stale);
        command.args(["--clean"].iter().take(usize::from(clean)));
        command
            .env("HOME", &base)
            .env("DISK_MAGICIAN_STATE_DIR", &base)
            .env("DISK_MAGICIAN_DELETION_LOG", base.join("deletions.log"))
            .env(
                "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
                base.join("user-tmp"),
            )
            .output()
            .unwrap()
    };
    let dry = sweep(false);
    assert_eq!(
        dry.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(body["report"]["would_remove"][0], stale.to_str().unwrap());
    assert!(stale.exists());
    let clean = sweep(true);
    assert_eq!(
        clean.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert!(!stale.exists());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn legacy_home_scratch_is_swept_beside_tmp() {
    let (base, _) = user_tmp_fixture("home-scratch");
    let stale = base.join("home-scratch/old-qa");
    fs::create_dir_all(&stale).unwrap();
    let five_hours = Duration::from_secs(5 * 3600);
    fs::File::open(&stale)
        .unwrap()
        .set_modified(SystemTime::now() - five_hours)
        .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(["scratch-sweep", "--expired", "--root", "system-tmp"])
        .args(["--min-hours", "4", "--clean", "--path"])
        .arg(&stale)
        .env("HOME", &base)
        .env("DISK_MAGICIAN_STATE_DIR", &base)
        .env("DISK_MAGICIAN_DELETION_LOG", base.join("deletions.log"))
        .env(
            "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
            base.join("user-tmp"),
        )
        .env(
            "DISK_MAGICIAN_HOME_SCRATCH_OVERRIDE",
            base.join("home-scratch"),
        )
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!stale.exists());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn lsof_var_alias_of_a_private_path_counts_as_open() {
    let fx = Fx::new("fake-lsof-private");
    // macOS lsof prints /var/... for sockets under /private/var/...
    let lsof = fake_lsof(&fx, "printf 'p1\\nn/var/folders/x/T/dir/sock\\n'\nexit 0");
    assert!(open_paths_with(Path::new("/private/var/folders/x/T/dir"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/private/var/folders/x/T/di"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/private/var/folders/y/T/dir"), &lsof).unwrap());
}

fn user_tmp_sweep(base: &Path, args: &[&Path], clean: bool) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
    command.args(["scratch-sweep", "--expired", "--root", "system-tmp"]);
    command.args(["--min-hours", "4"]);
    command.args(["--clean"].iter().take(usize::from(clean)));
    for path in args {
        command.arg("--path").arg(path);
    }
    command
        .env("HOME", base)
        .env("DISK_MAGICIAN_STATE_DIR", base)
        .env("DISK_MAGICIAN_DELETION_LOG", base.join("deletions.log"))
        .env(
            "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
            base.join("user-tmp"),
        )
        .output()
        .unwrap()
}

#[test]
fn a_path_outside_every_temp_root_rejects_the_whole_run_before_any_removal() {
    let (base, stale) = user_tmp_fixture("unmatched-path");
    let outside = base.join("elsewhere/dir");
    fs::create_dir_all(&outside).unwrap();
    let out = user_tmp_sweep(&base, &[&stale, &outside], true);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stale.exists(),
        "a matching path was removed before the unmatched one was rejected"
    );
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn a_symlinked_spelling_of_a_temp_root_still_selects_that_root() {
    let (base, stale) = user_tmp_fixture("alias-path");
    let alias = base.join("alias");
    std::os::unix::fs::symlink(base.join("user-tmp"), &alias).unwrap();
    let spelled = alias.join("stale-dir");
    let out = user_tmp_sweep(&base, &[&spelled], false);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["report"]["would_remove"][0], stale.to_str().unwrap());
    fs::remove_dir_all(&base).unwrap();
}

/// Clears the macOS user-immutable flag on drop so fixtures can be removed.
#[cfg(target_os = "macos")]
struct Unlock(Vec<PathBuf>);
#[cfg(target_os = "macos")]
impl Drop for Unlock {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = Command::new("chflags").arg("nouchg").arg(path).status();
        }
    }
}

/// `chflags uchg` makes rename and unlink fail with EPERM, as the system
/// `sunlnk` directories in the macOS per-user temp dir do.
#[cfg(target_os = "macos")]
#[test]
fn eperm_on_one_candidate_is_deferred_and_the_rest_are_removed() {
    let fx = Fx::new("eperm-candidate");
    fs::create_dir_all(fx.root.join("plain")).unwrap();
    fs::create_dir_all(fx.root.join("stuck")).unwrap();
    let locked_file = fx.file("nested/locked-file");
    let flag = |path: &Path| {
        assert!(Command::new("chflags")
            .arg("uchg")
            .arg(path)
            .status()
            .unwrap()
            .success())
    };
    flag(&fx.root.join("stuck"));
    flag(&locked_file);
    let _unlock = Unlock(vec![fx.root.join("stuck"), locked_file.clone()]);

    let mut run = clean_run(&fx, age());
    run.system_tmp = true;
    let report = sweep(&run).unwrap();

    assert_eq!(report.removed.len(), 1, "{:?}", report.summary());
    assert!(!fx.root.join("plain").exists());
    let reason = |name: &str| {
        let path = fx.root.join(name);
        report
            .deferred
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, r)| r.clone())
    };
    assert_eq!(
        reason("stuck").as_deref(),
        Some("deferred:permission-denied")
    );
    assert_eq!(
        reason("nested").as_deref(),
        Some("deferred:restored:permission-denied")
    );
    assert!(fx.root.join("stuck").exists() && locked_file.exists());
    assert!(report.complete(), "{:?}", report.summary());
    let stages = fx
        .root
        .join(format!(".diskm-expired-{}", unsafe { libc::geteuid() }));
    assert_eq!(
        fs::read_dir(stages).unwrap().count(),
        0,
        "leftover stage state"
    );
}

#[cfg(target_os = "macos")]
fn chflags(flag: &str, path: &Path) {
    assert!(Command::new("chflags")
        .arg(flag)
        .arg(path)
        .status()
        .unwrap()
        .success());
}

/// A refused deletion that already removed part of the tree must still leave
/// a deletion-log row for what is gone, and the unit is not counted removed.
#[cfg(target_os = "macos")]
#[test]
fn partial_deletion_before_eperm_is_logged_and_not_counted_removed() {
    let fx = Fx::new("eperm-partial");
    for n in 0..40 {
        fs::write(
            fx.file("part/keep").with_file_name(format!("plain-{n}")),
            vec![b'x'; 8192],
        )
        .unwrap();
    }
    let locked = fx.root.join("part/keep");
    chflags("uchg", &locked);
    let _unlock = Unlock(vec![locked.clone()]);

    let mut run = clean_run(&fx, age());
    run.system_tmp = true;
    let report = sweep(&run).unwrap();

    assert!(report.removed.is_empty(), "{:?}", report.summary());
    assert!(report.complete());
    let left = fs::read_dir(fx.root.join("part")).unwrap().count();
    eprintln!("entries left after the refused deletion: {left} of 41");
    let log = rows(&fx);
    if left < 41 {
        assert_eq!(log.len(), 1, "{log:?}");
        let cols: Vec<_> = log[0].split('\t').collect();
        assert_eq!(cols[2], "remove");
        assert!(cols[3].parse::<u64>().unwrap() > 0, "{log:?}");
        assert_eq!(cols[4], fx.root.join("part").to_str().unwrap());
    } else {
        assert!(
            log.is_empty(),
            "nothing was removed, nothing to log: {log:?}"
        );
    }
}

/// A run that died after logging the partial deletion and before restoring is
/// resumed by the next run; the row is logged once, not twice.
#[cfg(target_os = "macos")]
#[test]
fn resumed_partial_deletion_logs_its_row_once() {
    let fx = Fx::new("eperm-resume");
    let nonce = format!("{}-1", dead_pid());
    let dir = fx.root.join(".diskm-expired");
    let item = dir.join(&nonce).join("item");
    fs::create_dir_all(&item).unwrap();
    fs::write(item.join("locked"), b"x").unwrap();
    let locked = item.join("locked");
    chflags("uchg", &locked);
    let _unlock = Unlock(vec![locked]);
    let info = fs::symlink_metadata(&item).unwrap();
    let original = fx.root.join("part");
    let intent = Intent {
        build: false,
        media: false,
        backup_digest: None,
        state: "deleting".into(),
        original: "part".into(),
        device: info.dev(),
        inode: info.ino(),
        parent_identity: None,
        newest: 0,
        bytes: 1 << 20,
        row: format!(
            "2026-11-22T00:00:00Z\tdiskm-expired\tremove\t1024\t{}\t{nonce}\n",
            original.display()
        ),
    };
    for round in 0..2 {
        if round == 1 {
            // The crash again: the remainder goes back into the stage.
            fs::create_dir_all(dir.join(&nonce)).unwrap();
            fs::rename(&original, &item).unwrap();
        }
        let intent_file = dir.join(format!("{nonce}.intent"));
        fs::write(intent_file, serde_json::to_vec(&intent).unwrap()).unwrap();
        let report = sweep(&clean_run(&fx, age())).unwrap();
        assert!(report.removed.is_empty(), "{:?}", report.summary());
        assert!(original.join("locked").exists(), "{:?}", report.summary());
    }
    assert_eq!(rows(&fx).len(), 1, "{:?}", rows(&fx));
}

#[test]
fn unreadable_candidate_keeps_self_and_reports_source_without_blocking_lender() {
    let fx = Fx::new("unreadable-candidate");
    fx.file("lender/artifact");
    let hidden = fx.root.join("hidden");
    fx.file("hidden/secret");
    chmod(&hidden, 0o000);
    let _restore = RestorePerms(vec![hidden.clone()]);
    if fs::read_dir(&hidden).is_ok() {
        return;
    }
    fx.file("evidence/e");
    let cutoff = age();
    fx.file("fresh/f");
    let mut run = clean_run(&fx, cutoff);
    run.clean = false;
    let planned = plan(&run).unwrap();
    assert!(planned.removals.contains(&fx.root.join("lender")));
    assert!(!planned.removals.contains(&fx.root.join("hidden")));
    let report = apply(&run, &planned).unwrap().summary();
    assert!(
        report["unreadable_sources"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s.as_str())
            .any(|s| s.starts_with(hidden.to_str().unwrap())),
        "{report}"
    );

    let clean = clean_run(&fx, cutoff);
    let swept = apply(&clean, &plan(&clean).unwrap()).unwrap();
    assert!(
        swept
            .removed
            .iter()
            .any(|(p, _)| p == &fx.root.join("lender")),
        "{:?}",
        swept.removed
    );
    assert!(!fx.root.join("lender").exists());
    assert!(hidden.exists());
}

#[test]
fn fully_readable_run_reports_no_unreadable_sources() {
    let fx = Fx::new("no-sources");
    fx.file("plain/f");
    let report = units_of(&fx, age());
    let plain = unit(&report, &fx.root.join("plain"));
    assert!(plain["unreadable_sources"].is_null(), "{report}");
}

#[test]
fn mirrors_and_worldarchitect_unknown_are_umbrellas_judged_per_child() {
    let fx = Fx::new("umbrella-mirrors");
    fx.file("mirrors/stale-id/payload");
    fx.file("mirrors/guarded-id/sub/held");
    fx.file("worldarchitect.ai/unknown/stale-x/payload");
    fx.file("worldarchitect.ai/unknown/guarded-x/sub/held");
    let cutoff = age();
    fx.file("mirrors/fresh-id/recent");
    fx.file("worldarchitect.ai/unknown/fresh-x/recent");

    let run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({
            fx.root.join("mirrors/guarded-id/sub/held").to_str().unwrap(): "auto:https://pr/1",
            fx.root.join("worldarchitect.ai/unknown/guarded-x/sub/held").to_str().unwrap(): "auto:https://pr/2",
        })
        .to_string(),
    )
    .unwrap();
    let planned = plan(&run).unwrap();
    for (unit, why) in [
        ("mirrors/fresh-id", "kept:fresh"),
        ("worldarchitect.ai/unknown/fresh-x", "kept:fresh"),
        ("mirrors/guarded-id", "kept:protected-descendant"),
        (
            "worldarchitect.ai/unknown/guarded-x",
            "kept:protected-descendant",
        ),
    ] {
        assert!(
            kept(&planned, &fx.root.join(unit))
                .unwrap()
                .starts_with(why),
            "{unit}"
        );
    }
    let report = apply(&run, &planned).unwrap();
    let _ = fs::remove_file(&run.holds);
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            fx.root.join("mirrors/stale-id"),
            fx.root.join("worldarchitect.ai/unknown/stale-x"),
        ]
    );
    assert!(fx.root.join("mirrors/fresh-id/recent").exists());
    assert!(fx.root.join("mirrors/guarded-id/sub/held").exists());
    assert!(fx
        .root
        .join("worldarchitect.ai/unknown/fresh-x/recent")
        .exists());
    assert!(fx
        .root
        .join("worldarchitect.ai/unknown/guarded-x/sub/held")
        .exists());
}

#[test]
fn mirror_output_is_judged_per_branch_key() {
    let fx = Fx::new("mirror-output-branches");
    fx.file("mirror-output/3973095348/1141096397/old/out.bin");
    fx.file("mirror-output/3973095348/2222222222/fresh/out.bin");
    fx.file("mirror-output/1111111111/3333333333/held/out.bin");
    fx.file("mirror-output/1111111111/4444444444/held/out.bin");
    let cutoff = age();
    fx.file("mirror-output/3973095348/5555555555/fresh/out.bin");
    fx.file("mirror-output/6666666666/.hidden-branch/out.bin");

    let run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({
            fx.root.join("mirror-output/3973095348/2222222222/fresh/out.bin").to_str().unwrap(): "auto:https://pr/7",
            fx.root.join("mirror-output/1111111111/3333333333/held/out.bin").to_str().unwrap(): "auto:https://pr/8",
        })
        .to_string(),
    )
    .unwrap();
    let planned = plan(&run).unwrap();
    for (relative, why) in [
        ("mirror-output/3973095348/1141096397", "remove"),
        (
            "mirror-output/3973095348/2222222222",
            "kept:protected-descendant",
        ),
        ("mirror-output/3973095348/5555555555", "kept:fresh"),
        (
            "mirror-output/1111111111/3333333333",
            "kept:protected-descendant",
        ),
        ("mirror-output/1111111111/4444444444", "remove"),
    ] {
        let path = fx.root.join(relative);
        if why == "remove" {
            assert!(planned.removals.contains(&path), "{relative}");
        } else {
            assert!(
                kept(&planned, &path).unwrap().starts_with(why),
                "{relative}"
            );
        }
    }
    for container in ["mirror-output", "mirror-output/3973095348"] {
        assert!(
            !planned.removals.contains(&fx.root.join(container)),
            "{container}"
        );
    }
    let mut targeted = clean_run(&fx, cutoff);
    targeted.paths = vec![fx.root.join("mirror-output/3973095348/1141096397")];
    assert_eq!(
        plan(&targeted).unwrap().removals,
        vec![fx.root.join("mirror-output/3973095348/1141096397")]
    );
    targeted.paths = vec![fx.root.join("mirror-output/3973095348")];
    assert!(plan(&targeted).is_err(), "container is not a candidate");

    let mut probed = run_for(&fx, cutoff);
    probed.clean = false;
    probed.hooks.open = Box::new(|_, _| Ok(true));
    let open_plan = plan(&probed).unwrap();
    assert!(open_plan.removals.is_empty());
    assert_eq!(
        kept(
            &open_plan,
            &fx.root.join("mirror-output/3973095348/1141096397")
        ),
        Some("deferred:open-file")
    );

    let report = apply(&run, &planned).unwrap();
    let mut removed: Vec<PathBuf> = report.removed.into_iter().map(|(p, _)| p).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            fx.root.join("mirror-output/1111111111/4444444444"),
            fx.root.join("mirror-output/3973095348/1141096397"),
        ]
    );
    assert!(fx
        .root
        .join("mirror-output/3973095348/2222222222/fresh/out.bin")
        .exists());
    assert!(fx
        .root
        .join("mirror-output/1111111111/3333333333/held/out.bin")
        .exists());
    assert!(!planned
        .removals
        .contains(&fx.root.join("mirror-output/6666666666/.hidden-branch")));
    assert!(fx
        .root
        .join("mirror-output/6666666666/.hidden-branch/out.bin")
        .exists());
}

#[test]
fn evidence_and_worldai2d_are_registered_candidate_containers() {
    let fx = Fx::new("evidence-candidates");
    let wyrm_stale = fx.file("evidence/wyrm-stale/payload");
    fx.file("evidence/wyrm-held/pr-review/reference");
    let worldai_stale = fx.file("evidence/worldai2d/stale-run/payload");
    fx.file("evidence/worldai2d/held-run/pr-review/reference");
    let cutoff = age();
    let old_evidence = now_ns() - 49 * 3600 * 1_000_000_000;
    set_mtime(
        &fx.root.join("evidence/wyrm-held/pr-review/reference"),
        old_evidence,
    );
    set_mtime(
        &fx.root
            .join("evidence/worldai2d/held-run/pr-review/reference"),
        old_evidence,
    );
    set_mtime(&wyrm_stale, old_evidence);
    set_mtime(&worldai_stale, old_evidence);
    fx.file("evidence/wyrm-fresh/recent");
    fx.file("evidence/worldai2d/fresh-run/recent");

    let run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({
            fx.root.join("evidence/wyrm-held/pr-review/reference").to_str().unwrap(): "auto:https://pr/3",
            fx.root.join("evidence/worldai2d/held-run/pr-review/reference").to_str().unwrap(): "auto:https://pr/4",
        })
        .to_string(),
    )
    .unwrap();

    let planned = plan(&run).unwrap();
    for (relative, reason) in [
        (
            "evidence/wyrm-stale",
            "kept:protected-subtree:private-backup-required",
        ),
        (
            "evidence/wyrm-held",
            "kept:protected-descendant:pr-evidence",
        ),
        ("evidence/wyrm-fresh", "kept:fresh"),
        (
            "evidence/worldai2d/stale-run",
            "kept:protected-subtree:private-backup-required",
        ),
        (
            "evidence/worldai2d/held-run",
            "kept:protected-descendant:pr-evidence",
        ),
        ("evidence/worldai2d/fresh-run", "kept:fresh"),
    ] {
        assert_eq!(
            kept(&planned, &fx.root.join(relative)),
            Some(reason),
            "{relative}"
        );
    }

    let mut targeted = clean_run(&fx, cutoff);
    let unit = fx.root.join("evidence/worldai2d/stale-run");
    targeted.paths = vec![unit.clone()];
    let exact = plan(&targeted).unwrap();
    assert!(exact.removals.is_empty());
    assert_eq!(
        kept(&exact, &unit),
        Some("kept:protected-subtree:private-backup-required")
    );
    targeted.paths = vec![fx.root.join("evidence")];
    match plan(&targeted) {
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput),
        Ok(_) => panic!("container itself must not be a registered candidate"),
    }

    let report = apply(&run, &planned).unwrap();
    assert!(report.removed.is_empty());
    assert!(worldai_stale.exists() && wyrm_stale.exists());
    assert!(fx
        .root
        .join("evidence/wyrm-held/pr-review/reference")
        .exists());
    assert!(fx
        .root
        .join("evidence/worldai2d/held-run/pr-review/reference")
        .exists());
}

#[test]
fn configured_candidate_container_is_judged_per_child() {
    const CHILD: &str = "DISKM_REGISTRY_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let root = PathBuf::from(std::env::var_os("DISKM_REGISTRY_TEST_ROOT").unwrap());
        let scratch = root.join("scratch");
        let cutoff = age();
        fs::create_dir_all(scratch.join("custom/fresh")).unwrap();
        fs::write(scratch.join("custom/fresh/recent"), b"fresh").unwrap();
        fs::write(scratch.join("custom/builds/active/new"), b"active").unwrap();
        let mut run = Run::new(
            &scratch,
            fs::symlink_metadata(&scratch).unwrap().dev(),
            cutoff,
        );
        run.deadline = far();
        run.holds = root.join("holds.json");
        run.clean = true;

        let stale = scratch.join("custom/stale");
        let planned = plan(&run).unwrap();
        assert!(planned.removals.contains(&stale));
        let old_build = scratch.join("custom/builds/old");
        assert!(planned.removals.contains(&old_build));
        assert_eq!(
            kept(&planned, &scratch.join("custom/builds/active")),
            Some("kept:fresh")
        );
        assert!(!planned.removals.contains(&scratch.join("custom/builds")));
        assert_eq!(
            kept(&planned, &scratch.join("custom/fresh")),
            Some("kept:fresh")
        );

        run.paths = vec![stale.clone()];
        assert_eq!(plan(&run).unwrap().removals, vec![stale]);
        run.paths = vec![old_build.clone()];
        run.hooks.open = Box::new(|_, _| Ok(false));
        run.log = root.join("deletions.log");
        sweep(&run).unwrap();
        assert!(!old_build.exists());
        assert!(scratch.join("custom/builds/active/old").exists());
        assert!(scratch.join("custom/builds/active/new").exists());
        run.paths = vec![scratch.join("custom")];
        assert!(
            plan(&run).is_err(),
            "registered containers are not candidates"
        );
        return;
    }

    let fx = Fx::new("custom-candidate-container");
    fs::create_dir_all(fx.root.join("scratch/custom/stale")).unwrap();
    fx.file("scratch/custom/stale/old");
    fx.file("scratch/custom/builds/old/output");
    fx.file("scratch/custom/builds/active/old");
    fs::write(
        fx.root.join("candidate-config.json"),
        r#"{"scratch_expired_candidate_containers":["custom/builds/", "custom"]}"#,
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "configured_candidate_container_is_judged_per_child",
        ])
        .env(CHILD, "1")
        .env("DISKM_REGISTRY_TEST_ROOT", &fx.root)
        .env(
            "DISK_MAGICIAN_CONFIG",
            fx.root.join("candidate-config.json"),
        )
        .env("HOME", &fx.root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn independent_media_root_expires_loose_files_without_removing_its_container() {
    const CHILD: &str = "DISKM_INDEPENDENT_MEDIA_TEST_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let scratch = root.join("scratch");
        let old = scratch.join("iso-gameplay/old.png");
        let fresh = scratch.join("iso-gameplay/fresh.png");
        let nested = scratch.join("iso-gameplay/review/old.png");
        let cutoff = age();
        fs::write(&fresh, b"fresh").unwrap();
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, b"nested entity").unwrap();

        let mut run = Run::new(
            &scratch,
            fs::symlink_metadata(&scratch).unwrap().dev(),
            cutoff,
        );
        run.deadline = far();
        run.holds = root.join("holds.json");
        let planned = plan(&run).unwrap();
        assert!(planned.removals.is_empty());
        assert!(scratch.join("iso-gameplay").is_dir());
        assert!(old.is_file() && fresh.is_file() && nested.is_file());
        if scratch.join("ISO-GAMEPLAY").is_dir() {
            fs::write(
                root.join("media-config.json"),
                r#"{"scratch_independent_media_roots":["ISO-GAMEPLAY"]}"#,
            )
            .unwrap();
            assert!(plan(&run).unwrap().removals.is_empty());
        }
        run.paths = vec![old.clone()];
        assert!(plan(&run).is_err(), "expiry cannot select media files");
        return;
    }

    let fx = Fx::new("independent-media-root");
    fs::create_dir_all(fx.root.join("scratch/iso-gameplay")).unwrap();
    fx.file("scratch/iso-gameplay/old.png");
    fs::write(
        fx.root.join("media-config.json"),
        r#"{"scratch_independent_media_roots":["iso-gameplay"]}"#,
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "independent_media_root_expires_loose_files_without_removing_its_container",
        ])
        .env(CHILD, &fx.root)
        .env("DISKM_REGISTRY_TEST_ROOT", &fx.root)
        .env("DISK_MAGICIAN_CONFIG", fx.root.join("media-config.json"))
        .env("HOME", &fx.root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn outputs_use_inclusive_four_hour_boundary_and_keep_backup_window_media() {
    const CHILD: &str = "DISKM_EXACT_AGE_BOUNDARY_TEST_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let scratch = root.join("scratch");
        let exact = scratch.join("media/review/exact-4h.png");
        let young = scratch.join("media/review/young-4h-plus-1ns.png");
        let backup = scratch.join("media/review/backup-window.png");
        let older = scratch.join("media/review/expired.png");
        fs::create_dir_all(exact.parent().unwrap()).unwrap();
        let now = now_ns();
        let floor = 4 * 3600 * 1_000_000_000_i64;
        for (path, age) in [
            (&exact, floor),
            (&young, floor - 1),
            (&backup, 12 * floor),
            (&older, 12 * floor + 1),
        ] {
            fs::write(path, b"image").unwrap();
            set_mtime(path, now - age);
        }
        let mut run = Run::new(
            &scratch,
            fs::symlink_metadata(&scratch).unwrap().dev(),
            now - floor,
        );
        run.outputs = true;
        run.observed_now = now;
        run.deadline = far();
        run.holds = root.join("holds.json");
        let plan = plan(&run).unwrap();
        assert!(!plan.removals.contains(&exact));
        assert!(
            kept(&plan, &exact).is_some_and(|reason| reason.contains("private-backup-required"))
        );
        assert!(!plan.removals.contains(&young));
        assert_eq!(kept(&plan, &young), Some("kept:fresh"));
        assert!(!plan.removals.contains(&backup));
        assert!(
            kept(&plan, &backup).is_some_and(|reason| reason.contains("private-backup-required"))
        );

        assert!(kept(&plan, &older).is_some_and(|r| r.contains("private-backup-required")));
        run.clean = true;
        run.log = root.join("deletions.log");
        run.hooks.open = Box::new(|_, _| Ok(false));
        let report = sweep(&run).unwrap();
        assert!(report.removed.is_empty());
        assert!(older.is_file() && backup.is_file() && young.is_file() && exact.is_file());
        return;
    }

    let fx = Fx::new("exact-age-boundaries");
    fs::create_dir_all(fx.root.join("scratch/media/review")).unwrap();
    let config = fx.root.join("media-config.json");
    fs::write(&config, r#"{"scratch_independent_media_roots":["media"]}"#).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "outputs_use_inclusive_four_hour_boundary_and_keep_backup_window_media",
        ])
        .env(CHILD, &fx.root)
        .env("DISKM_REGISTRY_TEST_ROOT", &fx.root)
        .env("DISK_MAGICIAN_CONFIG", &config)
        .env("HOME", &fx.root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn mtime_of(path: &Path) -> i64 {
    let m = fs::symlink_metadata(path).unwrap();
    m.mtime() * 1_000_000_000 + m.mtime_nsec()
}

#[test]
fn expired_removes_old_content_despite_recent_metadata() {
    let fx = Fx::new("old-content-new-ctime");
    let file = fx.file("u/sub/f");
    let cutoff = age();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir(fx.root.join("u/new-empty-dir")).unwrap();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!fx.root.join("u").exists(), "{:?}", report.deferred);
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn expired_recent_regular_file_anywhere_keeps_the_unit() {
    let fx = Fx::new("recent-file-anywhere");
    fx.file("u/a/old");
    fx.file("u/b/c/old");
    let cutoff = age();
    let fresh = fx.file("u/b/c/d/fresh");
    let dir = fresh.parent().unwrap();
    for d in [dir, dir.parent().unwrap()] {
        set_mtime(d, cutoff - 5_000_000_000);
    }
    let plan = planned(&fx, cutoff);
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert_eq!(kept(&plan, &fx.root.join("u")), Some("kept:fresh"));
}

#[test]
fn expired_unit_without_regular_files_keeps_metadata_age() {
    let fx = Fx::new("no-regular-files");
    fs::create_dir_all(fx.root.join("u/empty")).unwrap();
    let cutoff = age();
    fs::create_dir(fx.root.join("u/new")).unwrap();
    assert_eq!(
        kept(&planned(&fx, cutoff), &fx.root.join("u")),
        Some("kept:fresh")
    );
}

#[test]
fn expired_write_restoring_old_mtime_between_plan_and_stage_defers() {
    let fx = Fx::new("restored-mtime-before-stage");
    let file = fx.file("u/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals, vec![fx.root.join("u")]);
    let old = mtime_of(&file);
    fs::write(&file, b"rewritten").unwrap();
    set_mtime(&file, old);
    let report = apply(&run, &planned).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"rewritten");
    assert_eq!(
        report.deferred,
        vec![(fx.root.join("u"), "deferred:changed".into())]
    );
}

#[test]
fn expired_descendant_added_or_replaced_after_plan_defers() {
    for replace in [false, true] {
        let fx = Fx::new(if replace {
            "replaced-after-plan"
        } else {
            "added-after-plan"
        });
        fx.file("u/sub/f");
        let outside = fx.root.parent().unwrap().join(format!("{}-new", now_ns()));
        let cutoff = age();
        let run = clean_run(&fx, cutoff);
        let planned = plan(&run).unwrap();
        assert_eq!(planned.removals, vec![fx.root.join("u")]);
        let sub = fx.root.join("u/sub");
        let old = mtime_of(&sub);
        fs::write(&outside, b"new").unwrap();
        set_mtime(&outside, cutoff - 5_000_000_000);
        let target = sub.join(if replace { "f" } else { "g" });
        fs::rename(&outside, &target).unwrap();
        set_mtime(&sub, old);
        let report = apply(&run, &planned).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            report.deferred,
            vec![(fx.root.join("u"), "deferred:changed".into())]
        );
    }
}

#[test]
fn expired_staged_write_restoring_old_mtime_restores() {
    let fx = Fx::new("restored-mtime-staged");
    fx.file("u/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.after_stage = Box::new(|_, item| {
        let f = item.join("f");
        let old = mtime_of(&f);
        fs::write(&f, b"rewritten").unwrap();
        set_mtime(&f, old);
    });
    let report = sweep(&run).unwrap();
    assert_eq!(fs::read(fx.root.join("u/f")).unwrap(), b"rewritten");
    assert_eq!(
        report.deferred,
        vec![(fx.root.join("u"), "deferred:restored:fresh-content".into())]
    );
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_staged_top_level_file_write_restoring_old_mtime_restores() {
    let fx = Fx::new("restored-mtime-staged-file");
    fx.file("f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.after_stage = Box::new(|_, item| {
        let old = mtime_of(item);
        fs::write(item, b"rewritten").unwrap();
        set_mtime(item, old);
    });
    let report = sweep(&run).unwrap();
    assert_eq!(fs::read(fx.root.join("f")).unwrap(), b"rewritten");
    assert_eq!(
        report.deferred,
        vec![(fx.root.join("f"), "deferred:restored:fresh-content".into())]
    );
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_top_level_file_write_restoring_old_mtime_before_rename_defers() {
    let fx = Fx::new("restored-mtime-before-rename");
    let file = fx.file("f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals, vec![file.clone()]);
    let once = std::sync::atomic::AtomicBool::new(true);
    run.hooks.open = Box::new(move |paths, _timeout| {
        if once.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let old = mtime_of(paths[0]);
            fs::write(paths[0], b"rewritten").unwrap();
            set_mtime(paths[0], old);
        }
        Ok(false)
    });
    let report = apply(&run, &planned).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"rewritten");
    assert_eq!(report.deferred, vec![(file, "deferred:changed".into())]);
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_recovery_restores_a_downtime_write_with_old_mtime() {
    let fx = Fx::new("restored-mtime-recovery");
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", "late", true);
    let old = mtime_of(&item.join("f"));
    set_newest(&fx, &nonce, now_ns());
    std::thread::sleep(Duration::from_millis(50));
    fs::write(item.join("f"), b"authored while down").unwrap();
    set_mtime(&item.join("f"), old);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert_eq!(
        fs::read(fx.root.join("late/f")).unwrap(),
        b"authored while down"
    );
    assert!(rows(&fx).is_empty());
}

fn future_dated_unit(fx: &Fx) -> i64 {
    fx.file("u/old");
    fs::create_dir(fx.root.join("u/later")).unwrap();
    set_mtime(&fx.root.join("u/later"), now_ns() + 86_400_000_000_000);
    age()
}

#[test]
fn expired_future_dated_dir_with_write_after_plan_is_preserved() {
    let fx = Fx::new("future-dir-after-plan");
    let run = clean_run(&fx, future_dated_unit(&fx));
    let planned = plan(&run).unwrap();
    fs::write(fx.root.join("u/fresh"), b"new").unwrap();
    apply(&run, &planned).unwrap();
    assert_eq!(fs::read(fx.root.join("u/fresh")).unwrap(), b"new");
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_future_dated_dir_with_write_after_staging_is_preserved() {
    let fx = Fx::new("future-dir-after-stage");
    let mut run = clean_run(&fx, future_dated_unit(&fx));
    run.hooks.after_stage = Box::new(|_, item| fs::write(item.join("fresh"), b"new").unwrap());
    sweep(&run).unwrap();
    // Never staged (so no write lands) or restored with the write: either way kept.
    assert!(fx.root.join("u/old").exists());
    let fresh = fx.root.join("u/fresh");
    assert!(!fresh.exists() || fs::read(&fresh).unwrap() == b"new");
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_future_dated_dir_with_write_during_recovery_is_preserved() {
    let fx = Fx::new("future-dir-recovery");
    let cutoff = future_dated_unit(&fx);
    let mut run = clean_run(&fx, cutoff);
    run.hooks.crash = Box::new(|point| point == "staged");
    let _ = sweep(&run);
    let dir = fx.root.join(".diskm-expired");
    let mut fresh = fx.root.join("u/fresh");
    for entry in fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(nonce) = name.strip_suffix(".intent") {
            // Interrupted mid-deletion, as finish() leaves it, by a now-dead process.
            let mut intent: Intent =
                serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            intent.state = "deleting".into();
            fs::write(entry.path(), serde_json::to_vec(&intent).unwrap()).unwrap();
            let dead = nonce.replacen(
                &format!("{}-", std::process::id()),
                &format!("{}-", dead_pid()),
                1,
            );
            fs::rename(dir.join(nonce), dir.join(&dead)).unwrap();
            fs::rename(entry.path(), dir.join(format!("{dead}.intent"))).unwrap();
            fresh = dir.join(dead).join("item/fresh");
        }
    }
    fs::write(&fresh, b"new").unwrap();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert_eq!(fs::read(fx.root.join("u/fresh")).unwrap(), b"new");
    assert!(rows(&fx).is_empty());
}

/// A hardlinked file rewritten (old mtime restored) while the plan walk is
/// between its two links: the walk saw one link stale and the other changed.
#[test]
fn expired_hardlink_rewritten_mid_walk_is_kept() {
    let fx = Fx::new("hardlink-mid-walk");
    let probe = fx.root.join("atime-probe");
    fs::create_dir(&probe).unwrap();
    set_mtime(&probe, now_ns() - 10_000_000_000);
    let at = |p: &Path| {
        fs::metadata(p)
            .map(|m| (m.atime(), m.atime_nsec()))
            .unwrap()
    };
    let before = at(&probe);
    fs::read_dir(&probe).unwrap().for_each(drop);
    if at(&probe) == before {
        return; // directory reads leave no atime (noatime, APFS): no sync point
    }
    fs::remove_dir(&probe).unwrap();
    let u = fx.root.join("u");
    fs::create_dir(&u).unwrap();
    // Names whose directory order puts the slow subdirectory between the links.
    let (a, q, b) = (0..)
        .map(|i| {
            (
                u.join(format!("a{i}")),
                u.join(format!("q{i}")),
                u.join(format!("b{i}")),
            )
        })
        .find(|(a, q, b)| {
            fs::write(a, b"x").unwrap();
            fs::hard_link(a, b).unwrap();
            fs::create_dir(q).unwrap();
            let order: Vec<_> = fs::read_dir(&u)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            let at = |p: &PathBuf| order.iter().position(|o| o == p).unwrap();
            let fit = (at(a) < at(q)) == (at(q) < at(b));
            if !fit {
                for p in [a, b] {
                    fs::remove_file(p).unwrap();
                }
                fs::remove_dir(q).unwrap();
            }
            fit
        })
        .unwrap();
    for i in 0..20_000 {
        fs::write(q.join(i.to_string()), b"x").unwrap();
    }
    let cutoff = age();
    set_mtime(&q, cutoff - 10_000_000_000); // old atime: the walk's read_dir renews it
    let (old, link, dir) = (mtime_of(&a), a.clone(), q.clone());
    let writer = std::thread::spawn(move || {
        let (before, until) = (at(&dir), Instant::now() + Duration::from_secs(60));
        while at(&dir) == before {
            assert!(
                Instant::now() < until,
                "the walk never read the subdirectory"
            );
        }
        fs::write(&link, b"rewritten").unwrap();
        set_mtime(&link, old);
    });
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    writer.join().unwrap();
    let report = apply(&run, &planned).unwrap();
    assert_eq!(fs::read(&b).unwrap(), b"rewritten", "{:?}", report.deferred);
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_clean_skips_vanished_candidate_and_removes_siblings() {
    let fx = Fx::new("vanished");
    let vanish_before = fx
        .file("vanish-before/payload")
        .parent()
        .unwrap()
        .to_path_buf();
    let vanish_open = fx
        .file("vanish-open/payload")
        .parent()
        .unwrap()
        .to_path_buf();
    let vanish_file = fx.file("vanish-file");
    let keep = fx.file("keep/payload").parent().unwrap().to_path_buf();
    let cutoff = age();

    // 1. Vanishing after plan() and vanishing mid-stage_unit() (inside hooks.open)
    let mut run = clean_run(&fx, cutoff);
    let target_dir = vanish_open.clone();
    let target_file = vanish_file.clone();
    run.hooks.open = Box::new(move |paths, _timeout| {
        if paths == [target_dir.as_path()] {
            let _ = fs::remove_dir_all(&target_dir);
        } else if paths == [target_file.as_path()] {
            let _ = fs::remove_file(&target_file);
        }
        Ok(false)
    });
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals.len(), 4);
    fs::remove_dir_all(&vanish_before).unwrap();

    let report = apply(&run, &planned).unwrap();
    assert!(report.complete(), "{:?}", report.deferred);
    assert!(!keep.exists());
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].0, keep);
    for gone in [&vanish_before, &vanish_open, &vanish_file] {
        assert!(
            report
                .deferred
                .iter()
                .any(|(path, reason)| path == gone && reason == "deferred:vanished"),
            "missing deferred:vanished for {}: {:?}",
            gone.display(),
            report.deferred
        );
    }

    // 2. Full sweep() when a candidate vanishes right before rename/stat in hooks.open
    let fx2 = Fx::new("vanished-sweep");
    let sweep_gone = fx2.file("gone/payload").parent().unwrap().to_path_buf();
    let sweep_keep = fx2.file("keep/payload").parent().unwrap().to_path_buf();
    let mut run2 = clean_run(&fx2, age());
    let gone_clone = sweep_gone.clone();
    run2.hooks.open = Box::new(move |paths, _timeout| {
        if paths == [gone_clone.as_path()] {
            let _ = fs::remove_dir_all(&gone_clone);
        }
        Ok(false)
    });
    let report2 = sweep(&run2).unwrap();
    assert!(report2.complete(), "{:?}", report2.deferred);
    assert!(!sweep_keep.exists());
    assert_eq!(report2.removed.len(), 1);
    assert_eq!(report2.removed[0].0, sweep_keep);
    assert_eq!(
        report2.deferred,
        vec![(sweep_gone, "deferred:vanished".to_string())]
    );
}

#[test]
fn deadline_on_slow_unit_still_evicts_clean_siblings_largest_first() {
    let fx = Fx::new("deadline-streaming-evict");
    fx.file("slow/payload");
    fs::write(fx.file("small/payload"), vec![b's'; 128]).unwrap();
    fs::write(fx.file("large/payload"), vec![b'l'; 8192]).unwrap();
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.deadline = Instant::now() + Duration::from_secs(11);
    run.hooks.before_observe = Some(|path| {
        if path.file_name().is_some_and(|n| n == "slow") {
            std::thread::sleep(Duration::from_millis(6200));
        }
    });
    let report = sweep(&run).unwrap();
    assert!(report.timed_out && !report.complete());
    assert!(
        report
            .unreadable_sources
            .iter()
            .any(|s| s.ends_with(": deadline")),
        "{:?}",
        report.unreadable_sources
    );
    assert!(fx.root.join("slow").exists());
    assert!(!fx.root.join("large").exists());
    assert!(!fx.root.join("small").exists());
    let removed: Vec<PathBuf> = report.removed.into_iter().map(|(p, _)| p).collect();
    assert_eq!(removed, vec![fx.root.join("large"), fx.root.join("small")]);
}

#[test]
fn only_eperm_on_temporary_items_is_an_expected_denial() {
    use diskm_shadow::scratch_expired::expected_denial;
    let eperm = std::io::Error::from_raw_os_error(1);
    let eacces = std::io::Error::from_raw_os_error(13);
    assert!(expected_denial(
        Path::new("/var/folders/x/T/TemporaryItems"),
        &eperm
    ));
    assert!(expected_denial(
        Path::new("/var/folders/x/T/heard/TemporaryItems"),
        &eperm
    ));
    assert!(!expected_denial(
        Path::new("/var/folders/x/T/TemporaryItems"),
        &eacces
    ));
    assert!(!expected_denial(
        Path::new("/var/folders/x/T/other"),
        &eperm
    ));
}

#[test]
fn trash_keeps_direct_store_directories_and_restore_records() {
    for layout in [TrashLayout::Linux, TrashLayout::Mac] {
        let fx = Fx::new("trash-direct-store");
        let (_, files, info) = trash_paths(&fx, layout);
        fs::create_dir_all(&files).unwrap();
        let linux = matches!(layout, TrashLayout::Linux);
        if linux {
            fs::create_dir_all(&info).unwrap();
        }
        let stores = [
            ".codex/sessions",
            ".codex/sessions_archive",
            ".claude/projects",
            ".gemini/antigravity-cli/brain",
            ".hermes/sessions",
            ".pi/agent/sessions",
            ".codex/log",
            ".gemini/antigravity-cli/conversations",
        ];
        let targets = stores.map(|store| {
            (
                store,
                match store {
                    ".hermes/sessions" => "sessions.1",
                    ".pi/agent/sessions" => "sessions.2",
                    _ => store.rsplit('/').next().unwrap(),
                },
            )
        });
        for (store, leaf) in targets {
            let dest = files.join(leaf);
            fs::create_dir_all(&dest).unwrap();
            fs::write(dest.join("record.jsonl"), b"session").unwrap();
            if linux {
                fs::write(
                    info.join(format!("{leaf}.trashinfo")),
                    format!("[Trash Info]\nPath={store}\n"),
                )
                .unwrap();
            }
        }
        let ordinary = files.join("ordinary");
        fs::write(&ordinary, b"remove").unwrap();
        past_session_floor(&ordinary);
        let run = clean_run(&fx, age());
        sweep(&run).unwrap();
        assert!(!ordinary.exists());
        for (_, leaf) in targets {
            assert!(files.join(leaf).join("record.jsonl").exists());
            if linux {
                assert!(info.join(format!("{leaf}.trashinfo")).exists());
            }
        }
        let original = files.join("sessions.2");
        let rel = original.strip_prefix(&fx.root).unwrap().to_str().unwrap();
        let (item, id) = stage(&fx, dead_pid(), "deleting", rel, true);
        let intent = fx.root.join(".diskm-expired").join(format!("{id}.intent"));
        let mut i: Intent = serde_json::from_slice(&fs::read(&intent).unwrap()).unwrap();
        let m = fs::metadata(&files).unwrap();
        i.parent_identity = Some((m.dev(), m.ino()));
        fs::write(&intent, serde_json::to_vec(&i).unwrap()).unwrap();
        fs::rename(&original, fx.root.join(".previous")).unwrap();
        fs::write(item.join("record.jsonl"), b"restore").unwrap();
        apply(&run, &Default::default()).unwrap();
        assert_eq!(fs::read(original.join("record.jsonl")).unwrap(), b"restore");
        if linux {
            assert!(info.join("sessions.2.trashinfo").exists());
        }
    }
}

#[test]
fn trash_losing_search_permission_after_plan_does_not_block_siblings() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fx = Fx::new("trash-lost-search");
    let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(&files).unwrap();
    let protected = files.join("lost-access");
    fs::write(&protected, vec![1u8; 32768]).unwrap();
    past_session_floor(&protected);
    let other = fx.file("ordinary/payload");
    let run = clean_run(&fx, age());
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals.first(), Some(&protected));
    fs::set_permissions(&files, fs::Permissions::from_mode(0o400)).unwrap();
    let result = apply(&run, &planned);
    fs::set_permissions(&files, fs::Permissions::from_mode(0o700)).unwrap();
    let report = result.unwrap();
    assert!(!report.complete());
    assert!(protected.exists() && !other.exists());
}

#[test]
fn trash_losing_search_permission_during_judgment_is_partial() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fx = Fx::new("trash-lost-search-judgment");
    let (_, files, _) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(files.join("a-first")).unwrap();
    let second = files.join("b-second");
    fs::write(&second, b"retained").unwrap();
    past_session_floor(&second);
    let other = fx.file("ordinary/payload");
    let mut run = clean_run(&fx, age());
    let parent = files.clone();
    run.hooks.lease = Box::new(move |_, original, _| {
        if original.ends_with("a-first") {
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o400)).unwrap();
            return Some("kept:live-or-unknown-owner");
        }
        None
    });
    let result = sweep(&run);
    fs::set_permissions(&files, fs::Permissions::from_mode(0o700)).unwrap();
    let report = result.unwrap();
    assert!(!report.complete());
    assert!(second.exists() && !other.exists());
}

#[test]
fn trash_restore_origin_protects_individual_session_descendants_and_memory() {
    let fx = Fx::new("trash-origin");
    let (_, files, info) = trash_paths(&fx, TrashLayout::Linux);
    fs::create_dir_all(&files).unwrap();
    fs::create_dir_all(&info).unwrap();
    let cases = [
        (
            "project-alpha",
            ".claude/projects/project-alpha",
            "transcript.jsonl",
        ),
        (
            "memory.1",
            ".claude/projects/project-alpha/memory",
            "notes.md",
        ),
        (
            "december",
            "/home/example/%2Ecodex/sessions/2026/12",
            "history.txt",
        ),
        (
            "branch",
            ".gemini/antigravity-cli/brain/branch",
            "notes.txt",
        ),
        (
            "conversation",
            "/home/me/.gemini/antigravity-cli/conversations/one",
            "text",
        ),
        ("independent", ".hermes/sessions/some-session", "notes.txt"),
        ("archived", ".codex/sessions_archive/old", "text"),
        ("personal", ".pi/agent/sessions/some-project", "text"),
        ("unrelated-name", "/home/example/repo/memory/sub", "text"),
    ];
    let record = |leaf: &str| info.join(format!("{leaf}.trashinfo"));
    for (leaf, origin, name) in cases {
        fs::create_dir(files.join(leaf)).unwrap();
        fs::write(files.join(leaf).join(name), b"keep").unwrap();
        fs::write(
            record(leaf),
            format!("[Trash Info]\nPath={origin}\nDeletionDate=2026-01-01T00:00:00\n"),
        )
        .unwrap();
    }
    let ordinary = files.join("old-build");
    fs::write(&ordinary, b"eligible").unwrap();
    fs::write(
        record("old-build"),
        b"[Trash Info]\nPath=runs/tool/build\nDeletionDate=2026-01-01T00:00:00\n",
    )
    .unwrap();
    let run = clean_run(&fx, age());
    sweep(&run).unwrap();
    assert!(!ordinary.exists());
    for (leaf, _, name) in cases {
        let path = files.join(leaf);
        assert!(
            path.join(name).is_file() && record(leaf).is_file(),
            "{leaf}"
        );
        let relative = path.strip_prefix(&fx.root).unwrap().to_str().unwrap();
        let (item, id) = stage(&fx, dead_pid(), "deleting", relative, true);
        let receipt = fx.root.join(".diskm-expired").join(format!("{id}.intent"));
        let mut intent: Intent = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        let meta = fs::metadata(&files).unwrap();
        intent.parent_identity = Some((meta.dev(), meta.ino()));
        fs::write(&receipt, serde_json::to_vec(&intent).unwrap()).unwrap();
        fs::rename(path.join(name), item.join(name)).unwrap();
        fs::remove_dir(&path).unwrap();
        apply(&run, &Default::default()).unwrap();
        assert!(
            path.join(name).is_file() && record(leaf).is_file(),
            "recovery {leaf}"
        );
    }
}

#[test]
fn trash_memory_collision_without_metadata_is_retained() {
    let fx = Fx::new("trash-memory-suffix");
    let (_, files, _) = trash_paths(&fx, TrashLayout::Mac);
    fs::create_dir_all(files.join("memory.1")).unwrap();
    let note = files.join("memory.1/notes.md");
    fs::write(&note, b"protected").unwrap();
    let transcript = files.join("rollout.jsonl");
    fs::write(&transcript, b"protected").unwrap();
    let control = files.join("old-build.txt");
    fs::write(&control, b"eligible").unwrap();
    past_session_floor(&control);
    sweep(&clean_run(&fx, age())).unwrap();
    assert!(note.is_file() && transcript.is_file() && !control.exists());
}

#[test]
fn trash_without_metadata_preserves_nested_transcripts_through_recovery() {
    check_unknown_origin("project-alpha", "transcript.jsonl");
}

#[test]
fn trash_unknown_origin_preserves_recent_non_jsonl_through_recovery() {
    check_unknown_origin("branch", "notes.txt");
}

fn check_unknown_origin(folder: &str, leaf: &str) {
    for layout in [TrashLayout::Linux, TrashLayout::Mac] {
        let fx = Fx::new(&format!("trash-no-restore-path-{folder}"));
        let (_, files, _) = trash_paths(&fx, layout);
        let project = files.join(folder);
        fs::create_dir_all(&project).unwrap();
        let session = project.join(leaf);
        fs::write(&session, b"keep").unwrap();
        let other = files.join("build.log");
        fs::write(&other, b"expire").unwrap();
        past_session_floor(&other);
        let run = clean_run(&fx, age());
        sweep(&run).unwrap();
        assert!(session.exists() && !other.exists());
        let rel = project.strip_prefix(&fx.root).unwrap().to_str().unwrap();
        let (item, id) = stage(&fx, dead_pid(), "deleting", rel, true);
        let receipt = fx.root.join(".diskm-expired").join(format!("{id}.intent"));
        let mut intent: Intent = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        let m = fs::metadata(&files).unwrap();
        intent.parent_identity = Some((m.dev(), m.ino()));
        fs::write(&receipt, serde_json::to_vec(&intent).unwrap()).unwrap();
        past_session_floor(item.join("f"));
        fs::rename(&session, item.join(leaf)).unwrap();
        fs::remove_dir(&project).unwrap();
        apply(&run, &Default::default()).unwrap();
        assert_eq!(fs::read(&session).unwrap(), b"keep");
    }
}

#[test]
fn stale_auto_held_pr_evidence_stays_local() {
    let fx = Fx::new("held-auto-evidence");
    let file = fx.file("evidence/old-run/report.png");
    let unit = fx.root.join("evidence/old-run");
    let old_ns = now_ns() - 13 * 3600 * 1_000_000_000;
    set_mtime(&file, old_ns);
    let cutoff = age();

    let mut run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({ unit.to_str().unwrap(): "auto:https://github.com/org/repo/pull/1" })
            .to_string(),
    )
    .unwrap();
    let report = sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(unit.is_dir(), "a backup does not release a held unit");
    assert!(file.is_file());
    assert!(report.removed.is_empty());
    assert!(rows(&fx).is_empty());
    let summary = report.summary();
    let entry = summary["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["path"] == unit.to_string_lossy().as_ref())
        .unwrap();
    assert_eq!(entry["disposition"], "kept:protected-subtree:pr-evidence");
}

#[test]
fn manual_and_auto_holds_stay_local() {
    let fx = Fx::new("held-evidence-kinds");
    let manual_file = fx.file("evidence/manual-old/report.png");
    let fresh_file = fx.file("evidence/auto-fresh/report.png");
    let mixed_keep = fx.file("evidence/mixed-old/keep.png");
    let mixed_auto = fx.file("evidence/mixed-old/auto.png");
    let old_ns = now_ns() - 13 * 3600 * 1_000_000_000;
    let fresh_ns = now_ns() - 3600 * 1_000_000_000;
    set_mtime(&manual_file, old_ns);
    set_mtime(&mixed_keep, old_ns);
    set_mtime(&mixed_auto, old_ns);
    set_mtime(&fresh_file, fresh_ns);
    let cutoff = age();

    let manual_unit = fx.root.join("evidence/manual-old");
    let fresh_unit = fx.root.join("evidence/auto-fresh");
    let mixed_unit = fx.root.join("evidence/mixed-old");
    let mut run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({
            manual_unit.to_str().unwrap(): "manual:operator",
            fresh_unit.to_str().unwrap(): "auto:https://github.com/org/repo/pull/3",
            mixed_unit.to_str().unwrap(): "auto:https://github.com/org/repo/pull/4",
            mixed_keep.to_str().unwrap(): "manual:pin",
        })
        .to_string(),
    )
    .unwrap();
    let report = sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(report.removed.is_empty());
    assert!(manual_file.exists() && fresh_file.exists() && mixed_keep.exists());
    assert_eq!(
        report.kept.get("kept:protected-subtree:pr-evidence"),
        Some(&3)
    );
}

#[test]
fn held_live_owner_and_open_file_evidence_stay_local() {
    let fx = Fx::new("held-owner-open-evidence");
    let live_file = fx.file("runs/2026-12-25/repo/live-run/report.png");
    let open_file = fx.file("evidence/open-run/report.png");
    let old_ns = now_ns() - 13 * 3600 * 1_000_000_000;
    set_mtime(&live_file, old_ns);
    set_mtime(&open_file, old_ns);
    let cutoff = age();

    let live_unit = fx.root.join("runs/2026-12-25/repo/live-run");
    let open_unit = fx.root.join("evidence/open-run");
    let mut run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({
            live_unit.to_str().unwrap(): "auto:https://github.com/org/repo/pull/5",
            open_unit.to_str().unwrap(): "auto:https://github.com/org/repo/pull/6",
        })
        .to_string(),
    )
    .unwrap();
    run.hooks.lease = Box::new(|_, path, _| {
        path.ends_with("live-run")
            .then_some("kept:live-or-unknown-owner")
    });
    let open_target = open_unit.clone();
    run.hooks.open = Box::new(move |paths, _| Ok(paths.contains(&open_target.as_path())));
    let report = sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(live_file.exists() && open_file.exists());
    // Automatic evidence holds veto removal before any staging or open-file probe.
    assert!(report.removed.is_empty());
    assert!(
        report
            .kept
            .get("kept:protected-subtree:pr-evidence")
            .copied()
            .unwrap_or_default()
            >= 1
    );
}

#[test]
fn cargo_db_hash_artifacts_are_not_protected_data() {
    let fx = Fx::new("cargo-db-hash");
    let mut macho = [0u8; 32];
    macho[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
    macho[12..16].copy_from_slice(&1u32.to_le_bytes());

    let cargo_artifacts = [
        "rules_movement-5afee9c3db039173.dbcfe30a3q98woolk8pez98z4.1wcvwnu.rcgu.o",
        "foo.dbm0e5j5.rcgu.o",
        "foo.db123.o",
        "foo.dbcfe.d",
        "foo.dbcfe.rmeta",
        "foo.db3abc.rcgu.o",
    ];
    let target = fx.root.join("cargo-target");
    for name in cargo_artifacts {
        let p = target.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let bytes: &[u8] = if name.ends_with(".rcgu.o") {
            &macho
        } else {
            b"artifact"
        };
        fs::write(&p, bytes).unwrap();
    }

    let (_, trash_files, _) = trash_paths(&fx, TrashLayout::Mac);
    let trash_unit = trash_files.join("cargo-trash");
    for name in cargo_artifacts {
        let p = trash_unit.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"artifact").unwrap();
        past_session_floor(&p);
    }

    let protected = [
        "app.db",
        "app.db-wal",
        "app.db-shm",
        "app.db-journal",
        "app.db.bak",
        "app.db3",
        "app.db3-wal",
        "app.db3.bak",
        "state.sqlite",
        "state.sqlite3",
        "state.sqlite-wal",
        "state.sqlite-shm",
        "state.sqlite-journal",
        "state.sqlite.bak",
        "MEMORY.md",
        "foo.dbx.db-wal",
    ];
    for name in protected {
        let p = trash_files.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"protected").unwrap();
        past_session_floor(&p);
    }

    let cutoff = age();
    let mut run = Run::new(&fx.root, fx.device(), cutoff);
    run.paths = vec![target.clone()];
    let target_report = sweep(&run).unwrap();
    assert_eq!(
        target_report.would_remove,
        vec![target.clone()],
        "kept={:?}",
        target_report.kept
    );

    let trash_report = sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(
        !trash_unit.exists(),
        "trash cargo dir kept: {:?}",
        trash_report.kept
    );
    for name in protected {
        assert!(trash_files.join(name).exists(), "must preserve {name}");
    }
}

#[test]
fn held_and_vanished_units_do_not_hide_scan_gaps() {
    for reason in ["kept:protected-subtree:protected-data", "deferred:vanished"] {
        let mut report = diskm_shadow::scratch_expired::Report::default();
        report.kept.insert(reason.into(), 1);
        assert!(report.complete());
        report
            .unreadable_sources
            .push("fixture: permission denied".into());
        assert!(!report.complete(), "{reason}");
    }
}

#[test]
fn pressure_inventory_outlives_receipt_truncation() {
    let mut report = diskm_shadow::scratch_expired::Report::default();
    report.units = (0..501)
        .map(|i| serde_json::json!({"path":format!("/scratch/runs/{i}"),"bytes":i,"gaps":[]}))
        .collect();
    let (receipt, inventory) = report.into_summary_and_units();
    assert_eq!(receipt["units"].as_array().unwrap().len(), 500);
    assert_eq!(receipt["truncated"]["units"], 1);
    assert_eq!(receipt["totals"]["units"], 501);
    assert_eq!(receipt["totals"]["bytes"], 125250);
    assert_eq!(inventory[500]["bytes"], 500);
}

#[test]
fn interrupted_owner_removal_never_restores_a_partial_tree_as_complete() {
    let fx = Fx::new("interrupted-handoff");
    let original = "runs/2026-11-22/repo/run1";
    fs::create_dir_all(fx.root.join(original).parent().unwrap()).unwrap();
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", original, true);
    let record = fx.root.join(format!(".diskm-expired/{nonce}.intent"));
    let mut intent: Intent = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    intent.backup_digest = Some("a".repeat(64));
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    fs::write(item.join("partial"), b"x").unwrap();
    fs::remove_file(item.join("partial")).unwrap();
    let report = sweep(&clean_run(&fx, age())).unwrap();
    assert!(report
        .deferred
        .iter()
        .any(|(_, why)| why == "deferred:partial-handoff-recovery"));
    assert!(item.join("f").exists() && record.exists());
    assert!(!fx.root.join(original).exists() && rows(&fx).is_empty());
}

#[test]
fn verified_handoff_reclaims_exited_run_with_repo_jsonl_and_symlink() {
    handoff_fixture(
        false,
        "verified_handoff_reclaims_exited_run_with_repo_jsonl_and_symlink",
    )
}

#[test]
fn automatic_handoff_reclaims_completed_approved_inventory() {
    handoff_fixture(
        true,
        "automatic_handoff_reclaims_completed_approved_inventory",
    )
}

#[test]
fn automatic_handoff_accepts_cleared_exited_evidence_without_finish() {
    handoff_fixture(
        true,
        "automatic_handoff_accepts_cleared_exited_evidence_without_finish",
    )
}

fn handoff_fixture(automatic: bool, test: &str) {
    use sha2::{Digest, Sha256};
    if let Some(child_run) = std::env::var_os("DISKM_TEST_HANDOFF_RUN") {
        let manifest_env = PathBuf::from(std::env::var_os("DISKM_TEST_HANDOFF_MANIFEST").unwrap());
        let root_env = PathBuf::from(std::env::var_os("DISKM_TEST_HANDOFF_ROOT").unwrap());
        let state_env = PathBuf::from(std::env::var_os("DISKM_TEST_HANDOFF_STATE").unwrap());
        let log_env = PathBuf::from(std::env::var_os("DISKM_TEST_HANDOFF_LOG").unwrap());
        let dev = fs::metadata(&root_env).unwrap().dev();
        let mut run = Run::new(&root_env, dev, age());
        run.clean = true;
        run.log = log_env;
        run.holds = state_env.join("evidence-holds.json");
        run.paths = vec![PathBuf::from(&child_run)];
        run.hooks.open = Box::new(|_, _| Ok(false));
        if automatic {
            run.clean = false;
            run.discover_handoffs().unwrap();
            assert_eq!(sweep(&run).unwrap().would_remove, run.paths);
            run.clean = true;
            run.paths.clear();
            run.discover_handoffs().unwrap();
        } else {
            run.load_handoff(&manifest_env).unwrap();
        }
        let report = sweep(&run).unwrap();
        let removed_paths: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(
            removed_paths,
            vec![PathBuf::from(&child_run)],
            "kept={:?} deferred={:?}",
            report.kept,
            report.deferred
        );
        return;
    }

    let fx = Fx::new(test);
    let outside = Fx::new(&format!("{test}-out"));
    let run_dir = fx.root.join("runs/20261229/demo/run-exited-1");
    fs::create_dir_all(run_dir.join("assets/repository.git")).unwrap();
    let head = b"ref: refs/heads/main\n";
    let counts = b"{\"ok\":true}\n";
    fs::write(run_dir.join("assets/repository.git/HEAD"), head).unwrap();
    fs::write(run_dir.join("counts.jsonl"), counts).unwrap();

    // External symlink target outside Scratch must never be touched.
    let ext_dir = outside.root.join("ext-assets");
    fs::create_dir_all(&ext_dir).unwrap();
    let ext_file = ext_dir.join("keep.txt");
    fs::write(&ext_file, b"keep").unwrap();
    std::os::unix::fs::symlink(&ext_dir, run_dir.join("asset-link")).unwrap();

    // Private local backup outside Scratch.
    let bak_dir = outside.root.join("private-bak");
    fs::create_dir_all(&bak_dir).unwrap();
    fs::set_permissions(&bak_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let bak_file = bak_dir.join("counts.jsonl");
    fs::write(&bak_file, counts).unwrap();
    fs::set_permissions(&bak_file, fs::Permissions::from_mode(0o600)).unwrap();

    // Write exited evidence lease matching the run directory.
    let state = outside.root.join(".disk_magician_state");
    let lease_dir = state.join("scratch-runs");
    fs::create_dir_all(&lease_dir).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&lease_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let meta = fs::symlink_metadata(&run_dir).unwrap();
    let bundle_id = "run-exited-1";
    let old_ns = now_ns() - 72 * 3600 * 1_000_000_000;
    let lease_json = serde_json::json!({
        "schema_version": 1,
        "bundle_id": bundle_id,
        "kind": "evidence",
        "root": fx.root.canonicalize().unwrap(),
        "filepath": run_dir.canonicalize().unwrap(),
        "repository": "/tmp/repo",
        "device": meta.dev(),
        "inode": meta.ino(),
        "created_epoch_nanos": old_ns,
        "filesystem_created_epoch_nanos": null,
        "filesystem_modified_epoch_nanos": null,
        "filesystem_times_observed_epoch_nanos": now_ns(),
        "owner": { "pid": dead_pid(), "uid": unsafe { libc::geteuid() }, "command": "bash", "started": "test", "host_boot_id": null },
        "creator": { "label": "bash", "cwd": "/tmp/repo", "hints": {} }
    });
    let lease_digest = format!(
        "{:x}",
        Sha256::digest(
            run_dir
                .canonicalize()
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
        )
    );
    fs::write(
        lease_dir.join(format!("{lease_digest}.json")),
        serde_json::to_vec(&lease_json).unwrap(),
    )
    .unwrap();

    // Normal sweep WITHOUT handoff must refuse protected-data / protected-repository.
    set_mtime(&run_dir.join("counts.jsonl"), old_ns);
    set_mtime(&run_dir.join("assets/repository.git/HEAD"), old_ns);
    set_mtime(&run_dir, old_ns);
    let mut normal = clean_run(&fx, age());
    normal.paths = vec![run_dir.clone()];
    normal.hooks.lease = Box::new(|_, _, _| None);
    let r_normal = sweep(&normal).unwrap();
    assert!(r_normal.removed.is_empty());
    assert!(run_dir.exists());

    // Build exact owner-approved handoff manifest and clearance digest.
    let manifest_path = outside.root.join("handoff-exited-1.json");
    let manifest_bytes = serde_json::to_vec(&serde_json::json!({
        "run": run_dir.canonicalize().unwrap(),
        "run_key": bundle_id,
        "owner_clearance": "owner:CLEAR-test",
        "approved_repos": ["assets/repository.git"],
        "symlinks": { "asset-link": ext_dir.to_string_lossy() },
        "files": {
            "counts.jsonl": {
                "sha256": format!("{:x}", Sha256::digest(counts)),
                "recovery": format!("local:{}", bak_file.canonicalize().unwrap().display())
            },
            "assets/repository.git/HEAD": {
                "sha256": format!("{:x}", Sha256::digest(head)),
                "recovery": "discard"
            }
        }
    }))
    .unwrap();
    let manifest_sha = format!("{:x}", Sha256::digest(&manifest_bytes));
    fs::write(&manifest_path, &manifest_bytes).unwrap();
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600)).unwrap();

    let clear_dir = state.join("owner-clearances");
    fs::create_dir_all(&clear_dir).unwrap();
    let ack = clear_dir.join(format!("{bundle_id}.sha256"));
    fs::write(&ack, format!("APPROVED {manifest_sha}\n")).unwrap();
    fs::set_permissions(&ack, fs::Permissions::from_mode(0o600)).unwrap();

    if automatic {
        if test == "automatic_handoff_reclaims_completed_approved_inventory" {
            fs::write(lease_dir.join(format!("{lease_digest}.finished.json")),serde_json::to_vec(&serde_json::json!({
                "bundle_id":bundle_id,"filepath":run_dir,"owner":lease_json["owner"],"outcome":"completed","finished_epoch_nanos":old_ns
            })).unwrap()).unwrap();
        }
        fs::copy(&manifest_path, clear_dir.join(format!("{bundle_id}.json"))).unwrap();
    }
    let canon_run = run_dir.canonicalize().unwrap();
    let canon_root = fx.root.canonicalize().unwrap();
    let log_path = outside.root.join("deletions.jsonl");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env("HOME", &outside.root)
        .env("DISK_MAGICIAN_STATE_DIR", &state)
        .env("DISKM_TEST_HANDOFF_RUN", &canon_run)
        .env(
            "DISKM_TEST_HANDOFF_MANIFEST",
            manifest_path.canonicalize().unwrap(),
        )
        .env("DISKM_TEST_HANDOFF_ROOT", &canon_root)
        .env("DISKM_TEST_HANDOFF_STATE", state.canonicalize().unwrap())
        .env("DISKM_TEST_HANDOFF_LOG", &log_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!run_dir.exists(), "handoff run must be removed");
    assert!(
        ext_file.exists(),
        "symlink target outside Scratch must be preserved"
    );
    assert!(bak_file.exists(), "private local backup must be preserved");
}

#[test]
fn verified_handoff_reclaims_xcode_build_db_and_node_modules_fixture_env() {
    use sha2::{Digest, Sha256};
    if let Some(child_run) = std::env::var_os("DISKM_TEST_XCODE_RUN") {
        let manifest_env = PathBuf::from(std::env::var_os("DISKM_TEST_XCODE_MANIFEST").unwrap());
        let root_env = PathBuf::from(std::env::var_os("DISKM_TEST_XCODE_ROOT").unwrap());
        let state_env = PathBuf::from(std::env::var_os("DISKM_TEST_XCODE_STATE").unwrap());
        let log_env = PathBuf::from(std::env::var_os("DISKM_TEST_XCODE_LOG").unwrap());
        let dev = fs::metadata(&root_env).unwrap().dev();
        let mut run = Run::new(&root_env, dev, age());
        run.clean = true;
        run.log = log_env;
        run.holds = state_env.join("evidence-holds.json");
        run.paths = vec![PathBuf::from(&child_run)];
        run.hooks.open = Box::new(|_, _| Ok(false));
        run.load_handoff(&manifest_env).unwrap();
        let report = sweep(&run).unwrap();
        let removed_paths: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(
            removed_paths,
            vec![PathBuf::from(&child_run)],
            "kept={:?} deferred={:?}",
            report.kept,
            report.deferred
        );
        return;
    }

    let fx = Fx::new("handoff-xcode-nm-env");
    let outside = Fx::new("handoff-xcode-outside");
    let run_dir = fx.root.join("runs/20261229/demo/run-xcode-1");
    let db_rel = "dd-ipad/Build/Intermediates.noindex/XCBuildData/build.db";
    let env_rel = "app/node_modules/expo-updates/e2e/fixtures/project_files/.env";
    let mem_rel =
        "app/node_modules/react-native/ReactCommon/react/test_utils/ios/Memory/RCTMemoryUtils.h";
    fs::create_dir_all(run_dir.join(db_rel).parent().unwrap()).unwrap();
    fs::create_dir_all(run_dir.join(env_rel).parent().unwrap()).unwrap();
    fs::create_dir_all(run_dir.join(mem_rel).parent().unwrap()).unwrap();
    let db_bytes = b"llbuild-cache";
    let env_bytes = b"FIXTURE=1\n";
    let mem_bytes = b"#pragma once\n";
    fs::write(run_dir.join(db_rel), db_bytes).unwrap();
    fs::write(run_dir.join(env_rel), env_bytes).unwrap();
    fs::write(run_dir.join(mem_rel), mem_bytes).unwrap();

    let state = outside.root.join(".disk_magician_state");
    let lease_dir = state.join("scratch-runs");
    fs::create_dir_all(&lease_dir).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&lease_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let meta = fs::symlink_metadata(&run_dir).unwrap();
    let bundle_id = "run-xcode-1";
    let old_ns = now_ns() - 72 * 3600 * 1_000_000_000;
    let lease_json = serde_json::json!({
        "schema_version": 1,
        "bundle_id": bundle_id,
        "kind": "evidence",
        "root": fx.root.canonicalize().unwrap(),
        "filepath": run_dir.canonicalize().unwrap(),
        "repository": "/tmp/repo",
        "device": meta.dev(),
        "inode": meta.ino(),
        "created_epoch_nanos": old_ns,
        "filesystem_created_epoch_nanos": null,
        "filesystem_modified_epoch_nanos": null,
        "filesystem_times_observed_epoch_nanos": now_ns(),
        "owner": { "pid": dead_pid(), "uid": unsafe { libc::geteuid() }, "command": "bash", "started": "test", "host_boot_id": null },
        "creator": { "label": "bash", "cwd": "/tmp/repo", "hints": {} }
    });
    let lease_digest = format!(
        "{:x}",
        Sha256::digest(
            run_dir
                .canonicalize()
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
        )
    );
    fs::write(
        lease_dir.join(format!("{lease_digest}.json")),
        serde_json::to_vec(&lease_json).unwrap(),
    )
    .unwrap();

    // Normal sweep WITHOUT handoff must STILL protect Xcode build.db and node_modules Memory dir.
    set_mtime(&run_dir.join(db_rel), old_ns);
    set_mtime(&run_dir.join(env_rel), old_ns);
    set_mtime(&run_dir.join(mem_rel), old_ns);
    set_mtime(&run_dir, old_ns);
    let mut normal = clean_run(&fx, age());
    normal.paths = vec![run_dir.clone()];
    normal.hooks.lease = Box::new(|_, _, _| None);
    let r_normal = sweep(&normal).unwrap();
    assert!(r_normal.removed.is_empty());
    assert!(run_dir.exists());

    // Approved discard-only handoff reclaims the run cleanly.
    let manifest_path = outside.root.join("handoff-xcode-1.json");
    let manifest_bytes = serde_json::to_vec(&serde_json::json!({
        "run": run_dir.canonicalize().unwrap(),
        "run_key": bundle_id,
        "owner_clearance": "owner:CLEAR-xcode",
        "allow_discard_only": true,
        "files": {
            db_rel: { "sha256": format!("{:x}", Sha256::digest(db_bytes)), "recovery": "discard" },
            env_rel: { "sha256": format!("{:x}", Sha256::digest(env_bytes)), "recovery": "discard" },
            mem_rel: { "sha256": format!("{:x}", Sha256::digest(mem_bytes)), "recovery": "discard" }
        }
    }))
    .unwrap();
    let manifest_sha = format!("{:x}", Sha256::digest(&manifest_bytes));
    fs::write(&manifest_path, &manifest_bytes).unwrap();
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600)).unwrap();

    let clear_dir = state.join("owner-clearances");
    fs::create_dir_all(&clear_dir).unwrap();
    let ack = clear_dir.join(format!("{bundle_id}.sha256"));
    fs::write(&ack, format!("APPROVED {manifest_sha}\n")).unwrap();
    fs::set_permissions(&ack, fs::Permissions::from_mode(0o600)).unwrap();

    let canon_run = run_dir.canonicalize().unwrap();
    let canon_root = fx.root.canonicalize().unwrap();
    let log_path = outside.root.join("deletions.jsonl");
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "verified_handoff_reclaims_xcode_build_db_and_node_modules_fixture_env",
        ])
        .env("HOME", &outside.root)
        .env("DISK_MAGICIAN_STATE_DIR", &state)
        .env("DISKM_TEST_XCODE_RUN", &canon_run)
        .env(
            "DISKM_TEST_XCODE_MANIFEST",
            manifest_path.canonicalize().unwrap(),
        )
        .env("DISKM_TEST_XCODE_ROOT", &canon_root)
        .env("DISKM_TEST_XCODE_STATE", state.canonicalize().unwrap())
        .env("DISKM_TEST_XCODE_LOG", &log_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!run_dir.exists(), "handoff run must be removed");
}

#[test]
fn disposable_marker_distinguishes_empty_cache_from_gitfile() {
    let fx = Fx::new("disposable-marker");
    let sentinel = fx.file("wheel/sdists-v9/.git");
    fs::write(&sentinel, b"").unwrap();
    fx.file("wheel/sdists-v9/cache");
    fs::write(fx.file("checkout/.git"), b"gitdir: ../other").unwrap();
    fs::create_dir_all(fx.root.join("real/.git")).unwrap();
    let linked = fx.file("linked/.git");
    fs::write(&linked, b"").unwrap();
    fs::hard_link(&linked, fx.root.join("linked/second")).unwrap();
    let r = sweep(&clean_run(&fx, age())).unwrap();
    assert_eq!(
        r.removed.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
        vec![fx.root.join("wheel")]
    );
    for name in ["checkout", "real", "linked"] {
        assert!(fx.root.join(name).exists());
    }
}

#[test]
fn mach_object_requires_old_completed_exited_build() {
    use sha2::{Digest, Sha256};
    if let Some(base) = std::env::var_os("DISKM_OBJECT_FIXTURE") {
        let base = PathBuf::from(base);
        let scratch = base.join("scratch");
        let cutoff = age();
        let mut run = Run::new(&scratch, fs::metadata(&scratch).unwrap().dev(), cutoff);
        run.observed_now = cutoff + 5 * 3600 * 1_000_000_000;
        run.build_cutoff = Some(cutoff);
        run.holds = base.join("state/evidence-holds.json");
        run.hooks.open = Box::new(|_, _| Ok(false));
        run.log = base.join("deletions.log");
        run.clean = true;
        let report = sweep(&run).unwrap();
        assert_eq!(
            report
                .removed
                .iter()
                .map(|x| x.0.clone())
                .collect::<Vec<_>>(),
            [scratch.join("runs/20261230/app/completed")],
            "{:?} {:?}",
            report.kept,
            report.deferred
        );
        for name in [
            "abandoned",
            "database",
            "truncated",
            "live",
            "fresh",
            "sqlite",
        ] {
            assert!(scratch.join("runs/20261230/app").join(name).exists());
        }
        return;
    }
    let fx = Fx::new("mach-object");
    let scratch = fx.root.join("scratch");
    let state = fx.root.join("state");
    let leases = state.join("scratch-runs");
    fs::create_dir_all(&leases).unwrap();
    for p in [&leases, &state] {
        fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
    }
    for name in [
        "completed",
        "abandoned",
        "database",
        "truncated",
        "live",
        "fresh",
        "sqlite",
    ] {
        let run = scratch.join("runs/20261230/app").join(name);
        fs::create_dir_all(&run).unwrap();
        let mut bytes = vec![0; 104];
        for (at, word) in [
            (0, 0xfeedfacfu32),
            (4, 0x0100000c),
            (12, 1),
            (16, 1),
            (20, 72),
            (32, 0x19),
            (36, 72),
        ] {
            bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        if name == "database" {
            bytes = b"SQLite format 3\0".to_vec();
        }
        if name == "truncated" {
            bytes.truncate(16);
        }
        fs::write(
            run.join(if name == "sqlite" {
                "state.sqlite.db.rcgu.o"
            } else {
                "crate.db.rcgu.o"
            }),
            bytes,
        )
        .unwrap();
        let meta = fs::metadata(&run).unwrap();
        let old = now_ns() - 3600 * 1_000_000_000;
        let owner = serde_json::json!({"pid":if name=="live"{std::process::id()}else{dead_pid()},"uid":unsafe{libc::geteuid()},"command":"bash","started":"test","host_boot_id":null});
        let key = format!("{:x}", Sha256::digest(run.as_os_str().as_encoded_bytes()));
        let lease = serde_json::json!({"schema_version":1,"bundle_id":name,"kind":"build","root":scratch,"filepath":run,"repository":fx.root,"device":meta.dev(),"inode":meta.ino(),"created_epoch_nanos":old,"filesystem_created_epoch_nanos":null,"filesystem_modified_epoch_nanos":null,"filesystem_times_observed_epoch_nanos":now_ns(),"owner":owner,"creator":{"label":"bash","cwd":fx.root,"hints":{}}});
        let finish = serde_json::json!({"bundle_id":name,"filepath":run,"owner":owner,"outcome":if name=="abandoned"{"abandoned"}else{"completed"},"finished_epoch_nanos":if name=="fresh"{now_ns()+3*3600*1_000_000_000}else{old}});
        fs::write(leases.join(format!("{key}.json")), lease.to_string()).unwrap();
        fs::write(
            leases.join(format!("{key}.finished.json")),
            finish.to_string(),
        )
        .unwrap();
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "mach_object_requires_old_completed_exited_build"])
        .env("DISK_MAGICIAN_STATE_DIR", state)
        .env("DISKM_OBJECT_FIXTURE", &fx.root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn configurable_recovery_window_on_real_cli() {
    let (base, stale) = user_tmp_fixture("configured-age");
    let config = base.join("windows.json");
    let file = stale.join("payload");
    fs::write(&file, b"unique result").unwrap();
    let old = SystemTime::now() - Duration::from_secs(5 * 3600);
    for p in [&file, &stale] {
        fs::File::open(p).unwrap().set_modified(old).unwrap();
    }
    let run = |floor: u32, backup: u32, clean: bool| {
        fs::write(
            &config,
            serde_json::json!({"content_floor_hours":floor,"evidence_backup_hours":backup})
                .to_string(),
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args([
                "scratch-sweep",
                "--expired",
                "--root",
                "system-tmp",
                "--path",
            ])
            .arg(&stale)
            .args(clean.then_some("--clean"))
            .env("DISK_MAGICIAN_DELETION_LOG", base.join("deletions.log"))
            .env("HOME", &base)
            .env("DISK_MAGICIAN_STATE_DIR", &base)
            .env("DISK_MAGICIAN_CONFIG", &config)
            .env_remove("DISK_MAGICIAN_CONTENT_FLOOR_HOURS")
            .env_remove("DISK_MAGICIAN_EVIDENCE_BACKUP_HOURS")
            .env(
                "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
                base.join("user-tmp"),
            )
            .output()
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        body["report"].clone()
    };
    assert_eq!(run(6, 12, true)["kept"]["kept:fresh"], 1);
    assert_eq!(
        run(4, 12, true)["kept"]["kept:protected-subtree:backup-required"],
        1
    );
    assert_eq!(fs::read(&file).unwrap(), b"unique result");
    assert_eq!(run(4, 4, false)["would_remove"][0], stale.to_str().unwrap());
    assert_eq!(run(4, 4, true)["removed"][0][0], stale.to_str().unwrap());
    assert!(!stale.exists());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn backup_boundary_is_inclusive_and_applies_to_the_whole_unit() {
    let fx = Fx::new("backup-boundary");
    let p = fx.file("mixed/old");
    let recent = fx.file("mixed/new");
    fs::File::open(&p)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1000))
        .unwrap();
    fs::File::open(&recent)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(2000))
        .unwrap();
    let mut run = run_for(&fx, 2_000_000_000_000);
    run.hooks.open = Box::new(|_, _| Ok(false));
    run.backup_cutoff = Some(2_000_000_000_000);
    assert!(sweep(&run).unwrap().would_remove.is_empty());
    run.backup_cutoff = Some(2_000_000_000_001);
    run.cutoff += 1;
    assert_eq!(
        sweep(&run).unwrap().would_remove,
        vec![fx.root.join("mixed")]
    );
    assert!(p.exists() && recent.exists());
}
