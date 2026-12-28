//! Native Scratch pressure pass: one run qualifies every batch it can check
//! before its deadline, and the persisted discovery queue fits its checkpoint
//! without starving paths behind a held prefix.
use diskm_shadow::{preview, scan, scratch_manifest, scratch_sweep, scratch_target};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, FileTimes};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn test_root() -> PathBuf {
    std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

#[test]
fn large_output_requires_a_recognizable_non_protected_file_type_and_size() {
    let threshold = scratch_sweep::LARGE_OUTPUT_MIN_BYTES;
    assert!(scratch_sweep::large_output(
        Path::new("renders/shot.MP4"),
        threshold
    ));
    assert!(scratch_sweep::large_output(
        Path::new("build/object.o"),
        threshold
    ));
    assert!(!scratch_sweep::large_output(
        Path::new("renders/shot.mp4"),
        threshold - 1
    ));
    for path in [
        ".cache/render.mp4",
        "evidence/render.mp4",
        "memory/render.mp4",
        "renders/secret-token.mp4",
        "renders/source.rs",
        "renders/archive.tar.zst",
        "objects/pack-abc.pack",
        "data.sqlite.log",
        "file.db-wal.png",
        "data.sqlite",
        "data.db",
        "unknown",
    ] {
        assert!(
            !scratch_sweep::large_output(Path::new(path), threshold),
            "{path}"
        );
    }
}

#[test]
fn disposable_output_uses_the_same_types_without_a_size_floor() {
    assert!(scratch_sweep::disposable_output(Path::new(
        "renders/shot.MP4"
    )));
    assert!(scratch_sweep::disposable_output(Path::new(
        "build/object.o"
    )));
    for path in [
        "target/deps/rules_movement-5afee9c3db039173.dbcfe30a3q98woolk8pez98z4.1wcvwnu.rcgu.o",
        "target/deps/foo.dbm0e5j5.rcgu.o",
        "target/deps/foo.db123.o",
    ] {
        assert!(scratch_sweep::disposable_output(Path::new(path)), "{path}");
    }
    for path in [
        ".cache/render.mp4",
        "evidence/render.mp4",
        "memory/render.mp4",
        "renders/secret-token.mp4",
        "renders/source.rs",
        "renders/archive.tar.zst",
        "objects/pack-abc.pack",
        "data.sqlite.log",
        "file.db-wal.png",
        "data.sqlite",
        "data.db",
        "data.db3",
        "data.db3-wal.o",
        "data.db.bak.o",
        "unknown",
    ] {
        assert!(!scratch_sweep::disposable_output(Path::new(path)), "{path}");
    }
}

#[test]
fn prioritize_outputs_orders_only_large_single_link_regular_outputs() {
    let base = test_root().join(format!("diskm-output-order-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let large = base.join("large.mp4");
    let small = base.join("small.png");
    let source = base.join("source.rs");
    let shared = base.join("shared.mp4");
    let shared_link = base.join("shared-link.mp4");
    fs::write(&large, vec![1u8; 12 * 1024 * 1024]).unwrap();
    fs::write(&small, vec![1u8; 1024]).unwrap();
    fs::write(&source, vec![1u8; 12 * 1024 * 1024]).unwrap();
    fs::write(&shared, vec![1u8; 12 * 1024 * 1024]).unwrap();
    fs::hard_link(&shared, &shared_link).unwrap();
    let link = base.join("link.mp4");
    std::os::unix::fs::symlink(&large, &link).unwrap();
    let mut paths = vec![
        source.clone(),
        small.clone(),
        link,
        shared,
        shared_link,
        large.clone(),
    ];

    scratch_sweep::prioritize_outputs(&mut paths);

    assert_eq!(paths[0], large);
    assert_eq!(
        &paths[1..],
        &[
            source,
            small,
            base.join("link.mp4"),
            base.join("shared.mp4"),
            base.join("shared-link.mp4"),
        ]
    );
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn host_pressure_reduces_the_effective_scratch_ceiling() {
    let quota = 200 * (1 << 30);
    let used = 35 * (1 << 30);
    let available = 11 * (1 << 30);
    let effective = scratch_sweep::effective_capacity(quota, used, available);
    assert_eq!(
        scratch_sweep::pressure_target(effective, used, 70, 50),
        Some(23 * (1 << 30))
    );
    assert_eq!(scratch_sweep::pressure_target(quota, used, 70, 50), None);
}

/// Qualification reads the process-wide state-dir variable.
static STATE_ENV: Mutex<()> = Mutex::new(());

struct Fixture {
    _guard: MutexGuard<'static, ()>,
    base: PathBuf,
    root: PathBuf,
    paths: Vec<PathBuf>,
    cutoff: i64,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// `files` stale files in a completed legacy build run whose owner exited.
fn fixture(name: &str, files: usize) -> Fixture {
    let guard = STATE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let base = fs::canonicalize(test_root())
        .unwrap()
        .join(format!("diskm-sweep-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (root, state) = (base.join("scratch"), base.join("state"));
    let run = root.join("runs/20261101/repo/build-done");
    fs::create_dir_all(&run).unwrap();
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let paths: Vec<PathBuf> = (0..files)
        .map(|index| {
            let path = run.join(format!("file-{index}"));
            fs::write(&path, b"x").unwrap();
            path
        })
        .collect();
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let metadata = fs::metadata(&run).unwrap();
    let owner = json!({"pid": pid, "start_epoch": 1, "comm": "codex"});
    let record = json!({"schema_version": 1, "path": run, "creator": "scratch-new",
        "kind": "build", "owner": owner, "owners": [owner], "checkout_dev": metadata.dev(),
        "checkout_ino": metadata.ino(), "released_at": null});
    let lease = state.join("worktree_leases/build-done.json");
    fs::write(lease, serde_json::to_vec(&record).unwrap()).unwrap();
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &state);
    std::thread::sleep(Duration::from_secs(2));
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 1;
    Fixture {
        _guard: guard,
        base,
        root,
        paths,
        cutoff,
    }
}

/// Qualifies `paths` in batches of two and returns each verdict.
fn verdicts(fixture: &Fixture, paths: &[PathBuf], single_batch: bool) -> Vec<String> {
    let options = scan::ScanOptions {
        deadline: Duration::from_secs(60),
        max_entries: usize::MAX,
    };
    let report = scratch_sweep::qualify_queue(
        paths,
        &fixture.root,
        fixture.cutoff,
        options,
        2,
        single_batch,
    );
    let report = report.unwrap().unwrap();
    report.entries.into_iter().map(|row| row.verdict).collect()
}

fn queue_bytes(paths: &[PathBuf]) -> u64 {
    (paths.iter())
        .map(|path| serde_json::to_string(path).unwrap().len() as u64 + 1)
        .sum()
}

fn set_modified(path: &Path, modified: SystemTime) {
    let file = fs::File::open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(modified))
        .unwrap();
}

#[test]
fn one_run_qualifies_every_batch_within_its_deadline() {
    let (fixture, _config) = independent_fixture("batches", 5);
    assert_eq!(verdicts(&fixture, &fixture.paths, false), ["remove"; 5]);
}

#[test]
fn explicit_paths_stay_one_batch() {
    let (fixture, _config) = independent_fixture("explicit", 5);
    assert_eq!(verdicts(&fixture, &fixture.paths, true), ["remove"; 2]);
}

#[test]
fn expired_qualification_budget_does_not_start_another_batch() {
    let fixture = fixture("zero-budget", 2);
    let options = scan::ScanOptions {
        deadline: Duration::ZERO,
        max_entries: usize::MAX,
    };
    let report = scratch_sweep::qualify_queue(
        &fixture.paths,
        &fixture.root,
        fixture.cutoff,
        options,
        1,
        false,
    )
    .unwrap();
    assert!(report.is_none());
}

/// The two oldest files are hardlinked, so qualification keeps them. They fill
/// the bounded queue on the first discovery; after that queue drains, the next
/// rescan must resume past them so the younger removable file is qualified,
/// and the held files are still kept whenever they come round again.
#[test]
fn rescan_resumes_past_a_held_prefix() {
    let (fixture, _config) = independent_fixture("held-prefix", 3);
    let links = fixture.base.join("links");
    fs::create_dir_all(&links).unwrap();
    for (index, path) in fixture.paths[..2].iter().enumerate() {
        fs::hard_link(path, links.join(index.to_string())).unwrap();
    }
    let budget = queue_bytes(&fixture.paths[..2]);
    let (mut saved, mut seen) = (Vec::new(), Vec::new());
    for _cycle in 0..3 {
        let (mut queue, mut gaps) = (fixture.paths.clone(), Vec::new());
        assert!(scratch_sweep::bound_queue(
            &mut queue, &saved, &mut gaps, budget
        ));
        assert!(queue_bytes(&queue) <= budget);
        let verdicts = verdicts(&fixture, &queue, false);
        seen.extend(queue.into_iter().zip(verdicts));
        saved = gaps;
    }
    let tail = &fixture.paths[2];
    assert!(
        seen.contains(&(tail.clone(), "remove".to_string())),
        "{seen:?}"
    );
    for (path, verdict) in &seen {
        if path != tail {
            assert_eq!(verdict, "kept:hardlink", "{}", path.display());
        }
    }
    assert!(
        seen.iter()
            .filter(|(path, _)| path == &fixture.paths[0])
            .count()
            >= 2
    );
}

#[test]
fn discovery_queue_fits_the_resume_checkpoint() {
    let runs = PathBuf::from("/scratch/runs");
    let name = "x".repeat(240);
    let all: Vec<PathBuf> = (0..300_000)
        .map(|index| runs.join(format!("{index:06}-{name}")))
        .collect();
    let (mut paths, mut gaps) = (all.clone(), Vec::new());
    let budget = preview::CHECKPOINT_MAX_BYTES / 2;
    assert!(scratch_sweep::bound_queue(
        &mut paths,
        &[],
        &mut gaps,
        budget
    ));
    let bytes = serde_json::to_vec(&((0u64, 0u64), &gaps, &paths)).unwrap();
    assert!(bytes.len() as u64 <= preview::CHECKPOINT_MAX_BYTES);
    assert!(!paths.is_empty() && all.starts_with(&paths));
    let next = Path::new(&gaps[0].path);
    assert_eq!(gaps[0].kind, scan::ScanGapKind::EntryLimit);
    assert_eq!(next, all[paths.len()]);
}

#[test]
fn small_discovery_queue_is_kept_whole() {
    let runs = PathBuf::from("/scratch/runs");
    let all: Vec<_> = (0..3).map(|index| runs.join(format!("f{index}"))).collect();
    let (mut paths, mut gaps) = (all.clone(), Vec::new());
    assert!(!scratch_sweep::bound_queue(
        &mut paths,
        &[],
        &mut gaps,
        1 << 20
    ));
    assert_eq!(paths, all);
    assert!(gaps.is_empty());
}

/// A persisted queue whose head names files a later sweep already removed, or
/// files inside a repository, must not starve the removable tail: each run
/// qualifies one deadline-bounded batch, so pruning those first lets that batch
/// reach the removable file.
#[test]
fn stale_queue_head_cannot_starve_qualification() {
    let (fixture, _config) = independent_fixture("stale-head", 1);
    let run = fixture.paths[0].parent().unwrap();
    let repo = run.join("checkout");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let held = repo.join("held");
    fs::write(&held, b"x").unwrap();
    let gone = fixture.root.join("runs/20261101/repo/removed/file");
    let readonly = run.join("read-only");
    fs::create_dir(&readonly).unwrap();
    let blocked = readonly.join("blocked");
    fs::write(&blocked, b"x").unwrap();
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
    let mut queue = vec![gone, held, blocked.clone(), fixture.paths[0].clone()];
    let device = fs::metadata(&fixture.root).unwrap().dev();
    let mut holds = BTreeMap::new();
    scratch_sweep::prune_queue(&fixture.root, device, &mut queue, &mut holds);
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(blocked.exists());
    assert_eq!(verdicts(&fixture, &queue, true), ["remove"]);
    let expected = [
        ("kept:repository-use-worktree-route", 1),
        ("missing", 1),
        ("kept:read-only-parent", 1),
    ];
    assert_eq!(holds, BTreeMap::from(expected));
}

struct EnvRestore(&'static str, Option<std::ffi::OsString>);

impl EnvRestore {
    fn set(key: &'static str, value: &Path) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self(key, prev)
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match &self.1 {
            Some(prev) => std::env::set_var(self.0, prev),
            None => std::env::remove_var(self.0),
        }
    }
}

/// File-level tests use a declared loose-media root, never a child of a build.
fn independent_fixture(name: &str, files: usize) -> (Fixture, EnvRestore) {
    let mut fixture = fixture(name, 0);
    let media = fixture.root.join("media");
    fs::create_dir_all(&media).unwrap();
    fixture.paths = (0..files)
        .map(|index| {
            let path = media.join(format!("file-{index}.png"));
            fs::write(&path, b"old media").unwrap();
            path
        })
        .collect();
    fixture.cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 1;
    let config = fixture.base.join("config.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({"scratch_independent_media_roots": ["media"]})).unwrap(),
    )
    .unwrap();
    let restore = EnvRestore::set("DISK_MAGICIAN_CONFIG", &config);
    (fixture, restore)
}

#[test]
fn pressure_sweep_skips_vanished_files_without_crashing() {
    let _guard = STATE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let base = fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("diskm-pressure-vanish-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let user_tmp = fs::canonicalize({
        let dir = base.join("user-tmp");
        fs::create_dir_all(&dir).unwrap();
        dir
    })
    .unwrap();
    // Match a private user temp directory even with a group-writable umask.
    fs::set_permissions(&user_tmp, fs::Permissions::from_mode(0o700)).unwrap();
    let state = base.join("state");
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let _e1 = EnvRestore::set("DISK_MAGICIAN_STATE_DIR", &state);
    let _e2 = EnvRestore::set("DISK_MAGICIAN_DELETION_LOG", &base.join("deletions.log"));
    let _e3 = EnvRestore::set("DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE", &user_tmp);

    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let add_temp = |name: &str| {
        let path = user_tmp.join(name);
        fs::write(&path, b"stale").unwrap();
        set_modified(&path, SystemTime::now() - Duration::from_secs(5 * 3600));
        let meta = fs::metadata(&path).unwrap();
        let owner = json!({"pid": pid, "start_epoch": 1, "comm": "codex"});
        let record = json!({"schema_version": 1, "path": path, "creator": "scratch-new",
            "kind": "build", "owner": owner, "owners": [owner], "checkout_dev": meta.dev(),
            "checkout_ino": meta.ino(), "released_at": null});
        fs::write(
            state.join(format!("worktree_leases/{name}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        path
    };

    let gone_early = user_tmp.join("diskm-temp-gone-early");
    let vanish_before_apply = add_temp("diskm-temp-vanish-apply");
    let survivor = add_temp("diskm-temp-survivor");
    let auto_sweep = add_temp("diskm-temp-auto");
    std::thread::sleep(Duration::from_secs(2));
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 1;

    // 1. All nominated paths missing => create_available_in returns Ok(None) and sweep finishes cleanly.
    assert!(
        scratch_manifest::create_available_in(std::slice::from_ref(&gone_early), cutoff, true)
            .unwrap()
            .is_none()
    );
    let (body, complete) = scratch_sweep::run(&scratch_sweep::Options {
        clean: true,
        system_tmp: true,
        tmp_root: Some(user_tmp.clone()),
        min_hours: 4,
        paths: vec![gone_early.clone()],
        ..scratch_sweep::Options::default()
    })
    .unwrap();
    assert!(!complete, "{body}");
    assert_eq!(body["status"], "age_pass");
    assert_eq!(body["removed"], 0);

    // 2. One nominated path vanished before manifest creation; manifest still builds for live siblings.
    let partial = scratch_manifest::create_available_in(
        &[gone_early, vanish_before_apply.clone(), survivor.clone()],
        cutoff,
        true,
    )
    .unwrap()
    .expect("remaining entries should build manifest");

    // 3. One entry in the built manifest vanishes before scratch_target::apply runs.
    let manifest_path = base.join("manifest.json");
    let resume_path = base.join("resume.json");
    let bytes = serde_json::to_vec(&partial).unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    fs::write(&manifest_path, &bytes).unwrap();
    fs::remove_file(&vanish_before_apply).unwrap();

    let report =
        scratch_target::apply(&manifest_path, &digest, &resume_path, 1, &[], true, None).unwrap();
    assert!(report.complete, "{}", report.status);
    assert!(!survivor.exists());
    assert!(
        report
            .receipts
            .iter()
            .any(|r| r.path == "diskm-temp-vanish-apply" && r.result == "already-absent"),
        "{:?}",
        report.receipts
    );
    assert!(
        report
            .receipts
            .iter()
            .any(|r| r.path == "diskm-temp-survivor" && r.result == "removed"),
        "{:?}",
        report.receipts
    );

    // 4. Full scratch_sweep::run discovery + --clean path still cleans remaining stale temp file.
    let (body, complete) = scratch_sweep::run(&scratch_sweep::Options {
        clean: true,
        system_tmp: true,
        tmp_root: Some(user_tmp),
        min_hours: 4,
        ..scratch_sweep::Options::default()
    })
    .unwrap();
    assert!(complete, "{body}");
    assert!(!auto_sweep.exists(), "{body}");
    assert_eq!(body["removed"], 1, "{body}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn independent_evidence_backup_window_includes_four_and_48_hours_only() {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, SystemTime};

    let root = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("diskm-evidence-age-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("capture.png");
    fs::write(&path, b"capture").unwrap();
    let now = SystemTime::now();
    for (hours, expected) in [(3, false), (4, true), (24, true), (48, true), (49, false)] {
        File::open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(now - Duration::from_secs(hours * 3600)))
            .unwrap();
        assert_eq!(
            scratch_sweep::independent_evidence_backup_window(&fs::metadata(&path).unwrap(), now),
            expected,
            "age {hours}h"
        );
    }
}

#[test]
fn stale_loose_media_obeys_file_holds_and_individual_mtime() {
    let (mut f, _config) = independent_fixture("mixed-outputs", 2);
    let old = f.paths[0].clone();
    let held = f.paths[1].clone();
    let recent = f.root.join("media/recent.png");
    let code = f.root.join("media/source.rs");
    let bytes = vec![7u8; 11 * 1024 * 1024];
    for p in [&old, &held, &code] {
        fs::write(p, &bytes).unwrap();
    }
    let now = SystemTime::now();
    f.cutoff = now.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 12 * 60 * 60;
    set_modified(&old, now - Duration::from_secs(49 * 60 * 60));
    set_modified(&held, now - Duration::from_secs(24 * 60 * 60));
    fs::write(&recent, &bytes).unwrap();
    set_modified(&recent, now);
    fs::write(
        f.base.join("state/evidence-holds.json"),
        serde_json::to_vec(&json!({held.to_str().unwrap(): "manual:test"})).unwrap(),
    )
    .unwrap();
    let mut paths = vec![code.clone(), old.clone(), held.clone(), recent.clone()];
    scratch_sweep::prioritize_outputs(&mut paths);
    assert_eq!(paths.last(), Some(&code));
    assert_eq!(
        verdicts(&f, &paths[..3], false),
        ["remove", "kept:pr-evidence", "kept:recent-activity"]
    );
}
#[test]
fn large_files_cannot_select_directory_expiration_or_temp() {
    for arg in ["--expired", "--root=system-tmp"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskm"));
        cmd.args(["scratch-sweep", "--large-files"])
            .args(arg.split('='));
        let result = cmd.output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--large-files requires"));
    }
}

#[test]
fn outputs_mode_cannot_select_expiration_large_only_or_temp() {
    for args in [
        vec!["--expired"],
        vec!["--large-files"],
        vec!["--root", "system-tmp"],
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskm"));
        cmd.args(["scratch-sweep", "--outputs"]).args(args);
        let result = cmd.output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--outputs"));
    }
}

#[test]
fn persisted_priority_survives_a_held_head_and_resumes_at_the_tail() {
    let (f, _config) = independent_fixture("priority-resume", 0);
    let run = f.root.join("media");
    let held = run.join("z-held.png");
    let second = run.join("a-ready.png");
    fs::write(&held, vec![9u8; 12 * 1024 * 1024]).unwrap();
    fs::write(&second, vec![8u8; 11 * 1024 * 1024]).unwrap();
    let now = SystemTime::now();
    set_modified(&held, now - Duration::from_secs(24 * 60 * 60));
    set_modified(&second, now - Duration::from_secs(24 * 60 * 60));
    let cutoff = now.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 12 * 60 * 60;
    for options in [scratch_sweep::Options {
        outputs: true,
        ..scratch_sweep::Options::default()
    }] {
        let large = options.large_files;
        let cp = f
            .base
            .join(format!("state/queue-{large}-{}.json", options.outputs));
        let read = || {
            scratch_sweep::discover(
                &f.root,
                fs::metadata(&f.root).unwrap().dev(),
                cutoff,
                scan::ScanOptions {
                    deadline: Duration::from_secs(20),
                    max_entries: usize::MAX,
                },
                &mut BTreeMap::new(),
                Some(&cp),
                &options,
            )
            .unwrap()
            .0
        };
        let first = read();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0], held);
        assert_eq!(first[1], second);
        scratch_sweep::advance_queue(Some(&cp), &first, 1, std::iter::once(held.clone())).unwrap();
        let resumed = read();
        assert_eq!(resumed.first(), Some(&second));
        assert_eq!(resumed.last(), Some(&held));
    }
}

#[test]
fn output_selection_never_splits_a_build_run() {
    let (f, _config) = independent_fixture("individual-outputs", 1);
    let image = f.paths[0].clone();
    let build_image = f.root.join("runs/20261101/repo/build-done/old-build.png");
    fs::write(&build_image, b"old build media").unwrap();
    let cutoff = f.cutoff;
    let cp = f.base.join("state/queue-outputs.json");
    let options = scratch_sweep::Options {
        outputs: true,
        ..scratch_sweep::Options::default()
    };
    let mut holds = BTreeMap::new();
    let paths = scratch_sweep::discover(
        &f.root,
        fs::metadata(&f.root).unwrap().dev(),
        cutoff,
        scan::ScanOptions {
            deadline: Duration::from_secs(20),
            max_entries: usize::MAX,
        },
        &mut holds,
        Some(&cp),
        &options,
    )
    .unwrap()
    .0;
    assert_eq!(paths, vec![image]);
    assert!(!paths.contains(&build_image));
    assert!(holds.get("kept:atomic-build").is_some());
    assert!(scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        ..options
    }));
}

#[test]
fn independent_media_root_selects_old_files_by_own_mtime_and_respects_holds() {
    let (f, _config) = independent_fixture("independent-media", 0);
    let media = f.root.join("media");
    fs::create_dir_all(&media).unwrap();
    let old = media.join("old.jpg");
    let held = media.join("held.png");
    let code = media.join("source.rs");
    let fresh = media.join("fresh.jpg");
    fs::write(&old, vec![1u8; 256 * 1024]).unwrap();
    fs::write(&held, vec![2u8; 512 * 1024]).unwrap();
    fs::write(&code, b"source must stay").unwrap();
    let build_image = f.root.join("runs/20261101/repo/build-done/old-build.png");
    fs::write(&build_image, b"finished build output").unwrap();
    let now = SystemTime::now();
    set_modified(&old, now - Duration::from_secs(49 * 60 * 60));
    set_modified(&held, now - Duration::from_secs(24 * 60 * 60));
    set_modified(&build_image, now - Duration::from_secs(24 * 60 * 60));
    let cutoff = now.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 12 * 60 * 60;
    fs::write(&fresh, vec![3u8; 128 * 1024]).unwrap();
    set_modified(&fresh, now);
    fs::write(
        f.base.join("state/evidence-holds.json"),
        serde_json::to_vec(&json!({held.to_str().unwrap(): "manual:test"})).unwrap(),
    )
    .unwrap();
    let config = f.base.join("config.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({"scratch_independent_media_roots": ["media"]})).unwrap(),
    )
    .unwrap();
    let _config = EnvRestore::set("DISK_MAGICIAN_CONFIG", &config);
    let cp = f.base.join("state/queue-independent-media.json");
    let options = scratch_sweep::Options {
        outputs: true,
        ..scratch_sweep::Options::default()
    };
    let mut holds = BTreeMap::new();
    let paths = scratch_sweep::discover(
        &f.root,
        fs::metadata(&f.root).unwrap().dev(),
        cutoff,
        scan::ScanOptions {
            deadline: Duration::from_secs(20),
            max_entries: usize::MAX,
        },
        &mut holds,
        Some(&cp),
        &options,
    )
    .unwrap()
    .0;

    assert_eq!(paths, vec![old]);
    assert!(!paths.contains(&held));
    assert!(!paths.contains(&fresh));
    assert!(!paths.contains(&code));
    assert!(holds.get("kept:atomic-build").is_some());
    assert!(holds.get("kept:pr-evidence").is_some());
}

#[test]
fn outputs_followup_is_limited_to_unscoped_registered_scratch_expiration() {
    let defaults = scratch_sweep::Options::default();
    assert!(!scratch_sweep::output_followup(&defaults));
    assert!(scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        ..defaults.clone()
    }));
    assert!(scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        clean: true,
        ..defaults.clone()
    }));
    assert!(!scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        paths: vec![PathBuf::from("/registered-scratch/runs/one/output.mp4")],
        ..defaults.clone()
    }));
    assert!(!scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        system_tmp: true,
        ..defaults.clone()
    }));
    assert!(!scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        home_godot_cache: true,
        ..defaults
    }));
}

#[test]
fn early_build_release_requires_exact_scoped_approval() {
    for args in [
        vec!["--expired", "--release-build", "DELETION APPROVED"],
        vec!["--expired", "--release-build", "yes", "--path", "/unused"],
        vec!["--release-build", "DELETION APPROVED", "--path", "/unused"],
        vec![
            "--expired",
            "--release-build",
            "DELETION APPROVED",
            "--root",
            "system-tmp",
            "--path",
            "/unused",
        ],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .arg("scratch-sweep")
            .args(args)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--release-build requires"));
    }
}

#[test]
fn directory_timeout_reserves_time_for_independent_file_expiry() {
    let mut opts = scratch_sweep::Options {
        expired: true,
        deadline: Duration::from_millis(300),
        ..Default::default()
    };
    assert_eq!(
        opts.deadline - scratch_sweep::directory_budget(&opts),
        Duration::from_millis(100)
    );
    opts.paths.push(PathBuf::from("/exact"));
    assert_eq!(scratch_sweep::directory_budget(&opts), opts.deadline);
    opts.paths.clear();
    opts.system_tmp = true;
    assert_eq!(scratch_sweep::directory_budget(&opts), opts.deadline);
}

#[test]
fn qualification_checks_every_member_of_a_mixed_open_batch() {
    let (f, _config) = independent_fixture("mixed-open", 4);
    let held = fs::File::open(&f.paths[1]).unwrap();
    assert_eq!(
        verdicts(&f, &f.paths, false),
        ["remove", "deferred:open-file", "remove", "remove"]
    );
    drop(held);
    assert_eq!(verdicts(&f, &f.paths, false), ["remove"; 4]);
}

#[test]
fn clear_batch_does_not_override_a_hardlink_or_recent_file() {
    let (mut f, _config) = independent_fixture("mixed-protection", 4);
    fs::hard_link(&f.paths[1], f.base.join("held-link")).unwrap();
    let now = SystemTime::now();
    f.cutoff = now.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 12 * 60 * 60;
    for path in &f.paths[..3] {
        set_modified(path, now - Duration::from_secs(49 * 60 * 60));
    }
    fs::write(&f.paths[3], b"fresh").unwrap();
    set_modified(&f.paths[3], now);
    assert_eq!(
        verdicts(&f, &f.paths, false),
        ["remove", "kept:hardlink", "remove", "kept:recent-activity"]
    );
}

#[test]
fn media_keeps_live_cwd_and_legacy_lease() {
    let (f, _config) = independent_fixture("cwd-lease", 1);
    let dir = f.root.join("media");
    let mut child = Command::new("sleep")
        .arg("60")
        .current_dir(&dir)
        .spawn()
        .unwrap();
    let result = verdicts(&f, &f.paths, true);
    let _ = child.kill();
    child.wait().unwrap();
    assert_eq!(result, ["kept:live-working-directory"]);
    let m = fs::metadata(&dir).unwrap();
    let lease = f.base.join("state/worktree_leases/media.json");
    fs::write(&lease,json!({"path":dir,"kind":"build","checkout_dev":m.dev(),"checkout_ino":m.ino(),"owners":[{"pid":std::process::id()}]}).to_string()).unwrap();
    assert_ne!(verdicts(&f, &f.paths, true), ["remove"]);
    fs::write(&lease, json!({"path":dir,"kind":"build"}).to_string()).unwrap();
    assert_ne!(verdicts(&f, &f.paths, true), ["remove"]);
}

#[test]
fn relocated_native_build_keeps_nested_media_and_allows_loose_sibling() {
    let (f, _config) = independent_fixture("moved-build", 1);
    let run = f.root.join("runs/20261101/repo/native");
    fs::create_dir_all(run.join("images")).unwrap();
    fs::write(run.join("images/render.png"), b"build").unwrap();
    let m = fs::metadata(&run).unwrap();
    let leases = f.base.join("state/scratch-runs");
    fs::create_dir(&leases).unwrap();
    fs::set_permissions(&leases, fs::Permissions::from_mode(0o700)).unwrap();
    let record = json!({"schema_version":1,"bundle_id":"native","kind":"build",
        "filepath":run,"root":f.root,"repository":f.base,"owner":{"pid":1,"uid":m.uid(),"started":"old","command":"test"},
        "created_epoch_nanos":1,"device":m.dev() + 1,"inode":m.ino(),"filesystem_times_observed_epoch_nanos":1});
    fs::write(leases.join("native.json"), record.to_string()).unwrap();
    let moved = f.root.join("media/moved");
    fs::rename(&run, &moved).unwrap();
    let capture = moved.join("images/render.png");
    assert_eq!(
        verdicts(&f, &[capture.clone(), f.paths[0].clone()], false),
        ["kept:atomic-build", "remove"]
    );
    assert_eq!(fs::read(capture).unwrap(), b"build");
}

#[test]
fn deadline_restarts_each_media_frontier_without_replaying_completed_roots() {
    let (f, _config) = independent_fixture("media-frontiers", 1);
    let other = f.root.join("other");
    fs::create_dir_all(other.join("pending")).unwrap();
    let pending = other.join("pending/image.png");
    fs::write(&pending, b"pending").unwrap();
    fs::write(
        f.base.join("config.json"),
        br#"{"scratch_independent_media_roots":["media","other"]}"#,
    )
    .unwrap();
    let cp = f.base.join("state/checkpoint.json");
    let m = fs::metadata(f.root.join("runs")).unwrap();
    let discover = |deadline| {
        scratch_sweep::discover(
            &f.root,
            m.dev(),
            i64::MAX,
            scan::ScanOptions {
                deadline,
                max_entries: usize::MAX,
            },
            &mut BTreeMap::new(),
            Some(&cp),
            &scratch_sweep::Options {
                outputs: true,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let (_, complete, mut gaps) = discover(Duration::ZERO);
    assert!(!complete);
    assert_eq!(gaps.len(), 3);
    let (paths, complete, gaps2) = discover(Duration::from_secs(30));
    assert!(complete, "{gaps2:?}");
    assert!(paths.contains(&pending) && paths.contains(&f.paths[0]));
    // Simulate a later interruption after runs and the first root completed.
    gaps.retain(|g| Path::new(&g.path) == other);
    gaps[0].path = other.join("pending").display().to_string();
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&cp).unwrap()).unwrap();
    saved[1] = json!(gaps);
    saved[2] = json!([]);
    fs::write(&cp, saved.to_string()).unwrap();
    let (paths, complete, gaps) = discover(Duration::from_secs(30));
    assert!(complete, "{gaps:?}");
    assert_eq!(paths, [pending.clone()]);
    // A lasting read error elsewhere must not force a restart from the first root.
    let mut mixed: Vec<scan::ScanGap> = serde_json::from_value(saved[1].clone()).unwrap();
    mixed.push(scan::ScanGap {
        path: f.root.join("media/unreadable").display().to_string(),
        path_bytes_hex: None,
        kind: scan::ScanGapKind::ReadDirectory,
        message: "denied".into(),
    });
    saved[1] = json!(mixed);
    fs::write(&cp, saved.to_string()).unwrap();
    let (paths, complete, carried) = discover(Duration::from_secs(30));
    assert!(!complete);
    assert_eq!(paths, [pending]);
    assert!(carried
        .iter()
        .any(|g| g.kind == scan::ScanGapKind::ReadDirectory));
    // A replacement at a completed root needs fresh discovery.
    fs::rename(f.root.join("media"), f.root.join("previous")).unwrap();
    fs::create_dir(f.root.join("media")).unwrap();
    let new = f.root.join("media/new.png");
    fs::write(&new, b"new").unwrap();
    fs::write(&cp, saved.to_string()).unwrap();
    assert!(discover(Duration::from_secs(30)).0.contains(&new));
}
