use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_root(name: &str) -> TempRoot {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = base.join(format!("diskm-wt-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    TempRoot(path)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn init_origin_and_repo(base: &Path, name: &str) -> (PathBuf, PathBuf) {
    let origin = base.join(format!("{name}-origin.git"));
    let repo = base.join("repos").join(name);
    fs::create_dir_all(&origin).unwrap();
    fs::create_dir_all(&repo).unwrap();
    git(&origin, &["init", "--bare", "-q", "-b", "main"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    (origin, repo)
}

fn add_worktree(repo: &Path, wt: &Path, branch: &str) {
    fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        repo,
        &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
    );
}

fn age_files(dir: &Path, days: u64) {
    age_files_ago(dir, Duration::from_secs(days * 86_400));
}

fn age_files_ago(dir: &Path, age: Duration) {
    let cutoff = SystemTime::now() - age;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(cutoff)
                    .unwrap();
            }
        }
    }
}

#[test]
fn archive_scans_both_roots_without_following_a_root_link() {
    let root = temp_root("multiple-roots");
    let state = root.0.join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let (_, repo) = init_origin_and_repo(&root.0, "dual");
    for name in ["managed", "scratch", "outside"] {
        add_worktree(&repo, &root.0.join(name), name);
    }
    std::os::unix::fs::symlink(root.0.join("outside"), root.0.join("alias")).unwrap();
    let report = run_diskm(
        &[
            "worktree-archive",
            "--root",
            "managed",
            "--root",
            "scratch",
            "--root",
            "alias",
            "--root",
            "alias/",
            "--root",
            "alias/.",
            "--root",
            "absent",
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[],
        Some(&root.0),
    );
    let names: Vec<_> = report["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["managed", "scratch"]);
}

#[test]
fn archive_supports_the_twelve_hour_content_floor() {
    let root = temp_root("archive-hours");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    let deletion_log = root.0.join("deletions.log");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (origin, repo) = init_origin_and_repo(&root.0, "archive-hours");
    let wt_old = wt_root.join("archive-hours/wt-old");
    add_worktree(&repo, &wt_old, "b-old");
    age_files_ago(&wt_old, Duration::from_secs(13 * 3600));
    let old_sha = git(&wt_old, &["rev-parse", "HEAD"]).trim().to_owned();
    let wt_recent = wt_root.join("archive-hours/wt-recent");
    add_worktree(&repo, &wt_recent, "b-recent");
    age_files_ago(&wt_recent, Duration::from_secs(11 * 3600));

    let dry = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--min-hours",
            "12",
        ],
        &[
            ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
            ("DISK_MAGICIAN_CONTENT_FLOOR_HOURS", "24"),
        ],
        None,
    );
    assert_eq!(dry["min_hours"], 12);
    assert!(dry.get("min_days").is_none());
    assert_eq!(find_wt(&dry, &wt_old)["status"], "candidate");
    assert_eq!(find_wt(&dry, &wt_recent)["reason"], "too_recent");

    let central_default = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[
            ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
            ("DISK_MAGICIAN_CONTENT_FLOOR_HOURS", "1"),
        ],
        None,
    );
    assert_eq!(central_default["min_hours"], 12);
    assert_eq!(find_wt(&central_default, &wt_old)["status"], "candidate");
    assert_eq!(
        find_wt(&central_default, &wt_recent)["reason"],
        "too_recent"
    );

    let longer_default = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[
            ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
            ("DISK_MAGICIAN_CONTENT_FLOOR_HOURS", "24"),
        ],
        None,
    );
    assert_eq!(longer_default["min_hours"], 24);
    assert_eq!(find_wt(&longer_default, &wt_old)["reason"], "too_recent");

    let days = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--min-days",
            "1",
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        None,
    );
    assert_eq!(days["min_days"], 1);
    assert!(days.get("min_hours").is_none());
    assert_eq!(find_wt(&days, &wt_old)["reason"], "too_recent");

    let bin = Command::new(DISKM)
        .args([
            "worktree-archive",
            "--min-hours",
            "11",
            "--root",
            wt_root.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bin.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bin.stderr).contains("age floor"));

    let conflicting = Command::new(DISKM)
        .args([
            "worktree-archive",
            "--min-days",
            "1",
            "--min-hours",
            "12",
            "--root",
            wt_root.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(conflicting.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&conflicting.stderr).contains("mixed age units"));

    let clean = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--min-hours",
            "12",
            "--clean",
        ],
        &[
            ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
            ("DISK_MAGICIAN_DELETION_LOG", deletion_log.to_str().unwrap()),
            ("WORKTREE_APPROVED", "1"),
        ],
        None,
    );
    assert_eq!(find_wt(&clean, &wt_old)["status"], "archived");
    assert_eq!(find_wt(&clean, &wt_recent)["reason"], "too_recent");
    assert!(!wt_old.exists());
    assert!(wt_recent.exists());
    assert!(git(&origin, &["ls-remote", ".", "refs/heads/archive/wt-old"]).contains(&old_sha));
    let deletion = fs::read_to_string(deletion_log).unwrap();
    assert!(deletion.contains("diskm\tworktree_remove\t0\t"));
    assert!(deletion.contains(wt_old.to_str().unwrap()));
    assert!(deletion.contains("refs/heads/archive/wt-old"));
}

fn run_diskm(args: &[&str], envs: &[(&str, &str)], cwd: Option<&Path>) -> Value {
    let mut cmd = Command::new(DISKM);
    cmd.args(args);
    cmd.env_remove("WORKTREE_APPROVED");
    cmd.env_remove("DISK_MAGICIAN_CONTENT_FLOOR_HOURS");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "diskm {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn find_wt<'a>(report: &'a Value, wt: &Path) -> &'a Value {
    let canon = fs::canonicalize(wt).unwrap_or_else(|_| wt.to_path_buf());
    report["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| {
            let p = Path::new(item["path"].as_str().unwrap());
            fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) == canon
        })
        .unwrap_or_else(|| panic!("missing {} in report: {report}", wt.display()))
}

#[test]
fn slim_skips_missing_worktree_config_and_dirty_trees() {
    let root = temp_root("slim");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (_orig1, repo_no_cfg) = init_origin_and_repo(&root.0, "no_cfg");
    let wt_no_cfg = wt_root.join("no_cfg/wt1");
    add_worktree(&repo_no_cfg, &wt_no_cfg, "b-nocfg");

    let (_orig2, roadmap) = init_origin_and_repo(&root.0, "roadmap");
    git(&roadmap, &["config", "extensions.worktreeConfig", "true"]);
    fs::create_dir_all(roadmap.join("dashboards/prw/telemetry")).unwrap();
    fs::write(
        roadmap.join("dashboards/prw/telemetry/big.bin"),
        vec![b'a'; 4096],
    )
    .unwrap();
    git(&roadmap, &["add", "."]);
    git(&roadmap, &["commit", "-q", "-m", "add telemetry"]);

    let wt_dirty = wt_root.join("roadmap/wt-dirty");
    add_worktree(&roadmap, &wt_dirty, "b-dirty");
    fs::write(wt_dirty.join("README.md"), "modified\n").unwrap();

    let wt_clean = wt_root.join("roadmap/wt-clean");
    add_worktree(&roadmap, &wt_clean, "b-clean");

    let cfg = root.0.join("config.json");
    fs::write(
        &cfg,
        serde_json::to_vec(&json!({
            "worktree_sparse_excludes": {
                "no_cfg": ["dashboards"],
                "roadmap": ["dashboards/prw/telemetry"]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dry = run_diskm(
        &[
            "worktree-slim",
            "--root",
            wt_root.to_str().unwrap(),
            "--config",
            cfg.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert_eq!(
        find_wt(&dry, &wt_no_cfg)["reason"],
        "missing_worktree_config"
    );
    assert_eq!(find_wt(&dry, &wt_dirty)["reason"], "dirty");
    assert_eq!(find_wt(&dry, &wt_clean)["status"], "candidate");
    assert!(wt_clean.join("dashboards/prw/telemetry/big.bin").exists());

    let clean = run_diskm(
        &[
            "worktree-slim",
            "--root",
            wt_root.to_str().unwrap(),
            "--config",
            cfg.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--clean",
        ],
        &[],
        None,
    );
    assert_eq!(find_wt(&clean, &wt_clean)["status"], "slimmed");
    assert!(
        find_wt(&clean, &wt_clean)["apparent_delta_bytes"]
            .as_u64()
            .unwrap()
            >= 4096
    );
    assert!(!wt_clean.join("dashboards/prw/telemetry/big.bin").exists());
    assert!(wt_clean.join("README.md").exists());
    assert!(git(&wt_clean, &["status", "--porcelain"]).trim().is_empty());
    assert!(state.join("receipts/worktree-slim").exists());
}

#[test]
fn archive_refuses_without_approval_and_on_holds() {
    let root = temp_root("archive-holds");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (origin, repo) = init_origin_and_repo(&root.0, "app");

    let wt_recent = wt_root.join("app/wt-recent");
    add_worktree(&repo, &wt_recent, "b-recent");

    let wt_dirty = wt_root.join("app/wt-dirty");
    add_worktree(&repo, &wt_dirty, "b-dirty");
    age_files(&wt_dirty, 10);
    fs::write(wt_dirty.join("untracked.txt"), "dirty\n").unwrap();

    let wt_locked = wt_root.join("app/wt-locked");
    add_worktree(&repo, &wt_locked, "b-locked");
    age_files(&wt_locked, 10);
    git(&repo, &["worktree", "lock", wt_locked.to_str().unwrap()]);

    let wt_env = wt_root.join("app/wt-env");
    add_worktree(&repo, &wt_env, "b-env");
    fs::write(wt_env.join(".gitignore"), ".env*\n").unwrap();
    git(&wt_env, &["add", ".gitignore"]);
    git(&wt_env, &["commit", "-q", "-m", "gitignore"]);
    fs::write(wt_env.join(".env.local"), "SECRET=1\n").unwrap();
    age_files(&wt_env, 10);

    let wt_ao_marker = wt_root.join("app/wt-ao-marker");
    add_worktree(&repo, &wt_ao_marker, "b-ao-m");
    fs::write(wt_ao_marker.join(".ao-owner"), "ao\n").unwrap();
    age_files(&wt_ao_marker, 10);

    let wt_ao_path = wt_root.join(".ao/wt-ao-path");
    add_worktree(&repo, &wt_ao_path, "b-ao-p");
    age_files(&wt_ao_path, 10);

    let wt_ev = wt_root.join("app/wt-ev-hold");
    add_worktree(&repo, &wt_ev, "b-ev");
    age_files(&wt_ev, 10);
    fs::write(
        state.join("evidence-holds.json"),
        serde_json::to_vec(&json!({
            wt_ev.to_string_lossy().to_string(): "auto:https://github.com/o/r/pull/1"
        }))
        .unwrap(),
    )
    .unwrap();

    let wt_lease = wt_root.join("app/wt-lease");
    add_worktree(&repo, &wt_lease, "b-lease");
    age_files(&wt_lease, 10);
    let lease_meta = fs::metadata(&wt_lease).unwrap();
    fs::write(
        state.join("worktree_leases/wt-lease.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "path": wt_lease,
            "kind": "build",
            "owner": {"pid": std::process::id()},
            "owners": [{"pid": std::process::id()}],
            "checkout_dev": lease_meta.dev(),
            "checkout_ino": lease_meta.ino(),
        }))
        .unwrap(),
    )
    .unwrap();

    let wt_cwd = wt_root.join("app/wt-cwd");
    add_worktree(&repo, &wt_cwd, "b-cwd");
    age_files(&wt_cwd, 10);

    let wt_ready = wt_root.join("app/wt-ready");
    add_worktree(&repo, &wt_ready, "b-ready");
    fs::write(wt_ready.join("work.txt"), "unpushed\n").unwrap();
    git(&wt_ready, &["add", "work.txt"]);
    git(&wt_ready, &["commit", "-q", "-m", "ready commit"]);
    age_files(&wt_ready, 10);

    // An aborted dot-prefixed temp lease file and an exited-owner worktree lease
    // must NOT block archiving wt_ready.
    fs::write(state.join("worktree_leases/.lease-aborted.json"), "").unwrap();
    let mut dead_child = Command::new("true").spawn().unwrap();
    let dead_pid = dead_child.id();
    dead_child.wait().unwrap();
    let ready_meta = fs::metadata(&wt_ready).unwrap();
    fs::write(
        state.join("worktree_leases/wt-ready-exited.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "path": wt_ready,
            "kind": "worktree",
            "owner": {"pid": dead_pid},
            "owners": [{"pid": dead_pid}],
            "checkout_dev": ready_meta.dev(),
            "checkout_ino": ready_meta.ino(),
        }))
        .unwrap(),
    )
    .unwrap();

    // A worktree lease with null/empty owner (unknown owner) MUST remain held.
    let wt_null_owner = wt_root.join("app/wt-null-owner");
    add_worktree(&repo, &wt_null_owner, "b-null-owner");
    age_files(&wt_null_owner, 10);
    let null_meta = fs::metadata(&wt_null_owner).unwrap();
    fs::write(
        state.join("worktree_leases/wt-null-owner.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "path": wt_null_owner,
            "kind": "worktree",
            "owner": null,
            "owners": [],
            "checkout_dev": null_meta.dev(),
            "checkout_ino": null_meta.ino(),
        }))
        .unwrap(),
    )
    .unwrap();

    // An ownerless adopt/birth-audit ledger entry (pending: false) is non-blocking.
    let wt_adopt = wt_root.join("app/wt-adopt-ownerless");
    add_worktree(&repo, &wt_adopt, "b-adopt-ownerless");
    age_files(&wt_adopt, 10);
    let adopt_meta = fs::metadata(&wt_adopt).unwrap();
    fs::write(
        state.join("worktree_leases/wt-adopt-ownerless.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "path": wt_adopt,
            "kind": "worktree",
            "creator": "adopt",
            "pending": false,
            "owner": null,
            "owners": [],
            "checkout_dev": adopt_meta.dev(),
            "checkout_ino": adopt_meta.ino(),
        }))
        .unwrap(),
    )
    .unwrap();

    // A pending adopt entry MUST remain held.
    let wt_adopt_pending = wt_root.join("app/wt-adopt-pending");
    add_worktree(&repo, &wt_adopt_pending, "b-adopt-pending");
    age_files(&wt_adopt_pending, 10);
    let adopt_pending_meta = fs::metadata(&wt_adopt_pending).unwrap();
    fs::write(
        state.join("worktree_leases/wt-adopt-pending.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "path": wt_adopt_pending,
            "kind": "worktree",
            "creator": "adopt",
            "pending": true,
            "owner": null,
            "owners": [],
            "checkout_dev": adopt_pending_meta.dev(),
            "checkout_ino": adopt_pending_meta.ino(),
        }))
        .unwrap(),
    )
    .unwrap();

    // An adopt entry missing the "owner" key MUST fail closed (held).
    let wt_adopt_no_owner_key = wt_root.join("app/wt-adopt-no-owner-key");
    add_worktree(&repo, &wt_adopt_no_owner_key, "b-adopt-no-owner-key");
    age_files(&wt_adopt_no_owner_key, 10);
    let no_owner_meta = fs::metadata(&wt_adopt_no_owner_key).unwrap();
    fs::write(
        state.join("worktree_leases/wt-adopt-no-owner-key.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "path": wt_adopt_no_owner_key,
            "kind": "worktree",
            "creator": "adopt",
            "pending": false,
            "owners": [],
            "checkout_dev": no_owner_meta.dev(),
            "checkout_ino": no_owner_meta.ino(),
        }))
        .unwrap(),
    )
    .unwrap();

    // A birth-audit ownerless entry (pending: false) is also non-blocking.
    let wt_birth = wt_root.join("app/wt-birth-audit");
    add_worktree(&repo, &wt_birth, "b-birth-audit");
    age_files(&wt_birth, 10);
    let birth_meta = fs::metadata(&wt_birth).unwrap();
    fs::write(
        state.join("worktree_leases/wt-birth-audit.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "path": wt_birth,
            "kind": "worktree",
            "creator": "birth-audit",
            "pending": false,
            "owner": null,
            "owners": [],
            "checkout_dev": birth_meta.dev(),
            "checkout_ino": birth_meta.ino(),
        }))
        .unwrap(),
    )
    .unwrap();

    let dry = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        Some(&wt_cwd),
    );
    assert_eq!(dry["min_hours"], 12);
    assert!(dry.get("min_days").is_none());
    assert_eq!(find_wt(&dry, &wt_recent)["reason"], "too_recent");
    assert_eq!(find_wt(&dry, &wt_dirty)["reason"], "too_recent");
    assert_eq!(find_wt(&dry, &wt_locked)["reason"], "locked");
    assert_eq!(find_wt(&dry, &wt_env)["reason"], "secret_env");
    assert_eq!(find_wt(&dry, &wt_ao_marker)["reason"], "ao_owned");
    assert_eq!(find_wt(&dry, &wt_ao_path)["reason"], "ao_owned");
    assert_eq!(find_wt(&dry, &wt_ev)["reason"], "held");
    assert_eq!(find_wt(&dry, &wt_lease)["reason"], "held");
    assert_eq!(find_wt(&dry, &wt_null_owner)["reason"], "held");
    assert_eq!(find_wt(&dry, &wt_adopt_pending)["reason"], "held");
    assert_eq!(find_wt(&dry, &wt_adopt_no_owner_key)["reason"], "held");
    assert_eq!(find_wt(&dry, &wt_adopt)["status"], "candidate");
    assert_eq!(find_wt(&dry, &wt_birth)["status"], "candidate");
    assert_eq!(find_wt(&dry, &wt_cwd)["reason"], "open_files");
    assert_eq!(find_wt(&dry, &wt_ready)["status"], "candidate");
    assert!(
        git(&origin, &["ls-remote", ".", "refs/heads/archive/wt-ready"])
            .trim()
            .is_empty()
    );

    let no_approval = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--clean",
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        None,
    );
    assert_eq!(
        find_wt(&no_approval, &wt_ready)["reason"],
        "missing_approval"
    );
    assert!(wt_ready.exists());

    let push_only = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--push-only",
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        None,
    );
    assert_eq!(find_wt(&push_only, &wt_ready)["status"], "pushed");
    assert!(wt_ready.exists());
    assert!(
        !git(&origin, &["ls-remote", ".", "refs/heads/archive/wt-ready"])
            .trim()
            .is_empty()
    );
}

#[test]
fn archive_pushes_detached_head_checks_collision_and_removes() {
    let root = temp_root("archive-clean");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    let del_log = root.0.join("deletions.log");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (origin, repo) = init_origin_and_repo(&root.0, "proj");

    let wt_det = wt_root.join("proj/wt-detached");
    add_worktree(&repo, &wt_det, "b-det");
    git(&wt_det, &["checkout", "-q", "--detach"]);
    fs::write(wt_det.join("det.txt"), "detached work\n").unwrap();
    git(&wt_det, &["add", "det.txt"]);
    git(&wt_det, &["commit", "-q", "-m", "detached commit"]);
    let det_sha = git(&wt_det, &["rev-parse", "HEAD"]).trim().to_owned();
    age_files(&wt_det, 10);

    // Pre-populate unrelated commit on origin/archive/wt-collide
    let wt_other = wt_root.join("proj/wt-helper");
    add_worktree(&repo, &wt_other, "b-other");
    git(&wt_other, &["checkout", "-q", "--orphan", "orphan-b"]);
    fs::write(wt_other.join("other.txt"), "unrelated\n").unwrap();
    git(&wt_other, &["add", "other.txt"]);
    git(&wt_other, &["commit", "-q", "-m", "unrelated"]);
    let other_sha = git(&wt_other, &["rev-parse", "HEAD"]).trim().to_owned();
    git(
        &wt_other,
        &["push", "-q", "origin", "HEAD:refs/heads/archive/wt-collide"],
    );
    git(&repo, &["worktree", "remove", wt_other.to_str().unwrap()]);

    let wt_collide = wt_root.join("proj/wt-collide");
    add_worktree(&repo, &wt_collide, "b-collide");
    fs::write(wt_collide.join("c.txt"), "local\n").unwrap();
    git(&wt_collide, &["add", "c.txt"]);
    git(&wt_collide, &["commit", "-q", "-m", "local"]);
    age_files(&wt_collide, 10);

    let res = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--clean",
        ],
        &[
            ("WORKTREE_APPROVED", "1"),
            ("DISK_MAGICIAN_DELETION_LOG", del_log.to_str().unwrap()),
            ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
        ],
        None,
    );
    assert_eq!(find_wt(&res, &wt_det)["status"], "archived");
    assert!(!wt_det.exists());
    assert_eq!(
        git(&origin, &["rev-parse", "refs/heads/archive/wt-detached"]).trim(),
        det_sha
    );

    assert_eq!(find_wt(&res, &wt_collide)["reason"], "ref_collision");
    assert!(wt_collide.exists());
    assert_eq!(
        git(&origin, &["rev-parse", "refs/heads/archive/wt-collide"]).trim(),
        other_sha
    );

    let log_text = fs::read_to_string(&del_log).unwrap();
    assert!(log_text.contains("wt-detached"));
    assert!(state.join("receipts/worktree-archive").exists());

    let suffixed = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--archive-suffix",
            "v2",
            "--clean",
        ],
        &[
            ("WORKTREE_APPROVED", "1"),
            ("DISK_MAGICIAN_DELETION_LOG", del_log.to_str().unwrap()),
            ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
        ],
        None,
    );
    assert_eq!(find_wt(&suffixed, &wt_collide)["status"], "archived");
    assert!(!wt_collide.exists());
    assert!(!git(
        &origin,
        &["ls-remote", ".", "refs/heads/archive/wt-collide-v2"]
    )
    .trim()
    .is_empty());
}

#[test]
fn slim_falls_back_to_template_excludes_when_config_omits_them() {
    let root = temp_root("slim-fallback");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    let fake_home = root.0.join("home");
    let empty_cwd = root.0.join("empty_cwd");
    fs::create_dir_all(fake_home.join(".config/disk-magician")).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&empty_cwd).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    // User config exists but omits `worktree_sparse_excludes`.
    fs::write(
        fake_home.join(".config/disk-magician/config.json"),
        serde_json::to_vec(&json!({ "library_frontier_enabled": true })).unwrap(),
    )
    .unwrap();

    let (_orig, roadmap) = init_origin_and_repo(&root.0, "roadmap");
    git(&roadmap, &["config", "extensions.worktreeConfig", "true"]);
    fs::create_dir_all(roadmap.join("dashboards/prw/telemetry")).unwrap();
    fs::write(
        roadmap.join("dashboards/prw/telemetry/big.bin"),
        vec![b'a'; 4096],
    )
    .unwrap();
    git(&roadmap, &["add", "."]);
    git(&roadmap, &["commit", "-q", "-m", "add telemetry"]);

    let wt_clean = wt_root.join("roadmap/wt-clean");
    add_worktree(&roadmap, &wt_clean, "b-clean");

    let dry = run_diskm(
        &[
            "worktree-slim",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[("HOME", fake_home.to_str().unwrap())],
        Some(&empty_cwd),
    );
    assert_eq!(find_wt(&dry, &wt_clean)["status"], "candidate");
    let excludes = find_wt(&dry, &wt_clean)["excludes"].as_array().unwrap();
    assert!(excludes.iter().any(|v| v == "dashboards/prw/telemetry"));
}

#[test]
fn archive_allows_env_templates_and_tracked_env_and_ignores_unrelated_corrupt_lease() {
    let root = temp_root("archive-env-lease");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (_origin, repo) = init_origin_and_repo(&root.0, "app");

    // 1. Safe template .env files + tracked .env.ci should NOT block archival.
    let wt_safe = wt_root.join("app/wt-safe-env");
    add_worktree(&repo, &wt_safe, "b-safe-env");
    fs::write(wt_safe.join(".env.example"), "FOO=bar\n").unwrap();
    fs::write(wt_safe.join(".env.sample"), "FOO=bar\n").unwrap();
    fs::write(wt_safe.join(".env.template"), "FOO=bar\n").unwrap();
    fs::write(wt_safe.join(".env.test"), "FOO=test\n").unwrap();
    fs::write(wt_safe.join(".env.ci"), "CI=1\n").unwrap();
    git(&wt_safe, &["add", "."]);
    git(
        &wt_safe,
        &["commit", "-q", "-m", "add env templates and tracked ci"],
    );
    age_files(&wt_safe, 10);

    // 2. Untracked .env.local MUST still block archival with secret_env.
    let wt_secret = wt_root.join("app/wt-real-secret");
    add_worktree(&repo, &wt_secret, "b-real-secret");
    fs::write(wt_secret.join(".gitignore"), ".env.local\n").unwrap();
    git(&wt_secret, &["add", ".gitignore"]);
    git(&wt_secret, &["commit", "-q", "-m", "gitignore"]);
    fs::write(wt_secret.join(".env.local"), "API_KEY=secret\n").unwrap();
    age_files(&wt_secret, 10);

    // 3. An unrelated corrupt JSON file in worktree_leases must NOT poison other worktrees.
    fs::write(
        state.join("worktree_leases/corrupt.json"),
        b"{not valid json",
    )
    .unwrap();

    let dry = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        None,
    );
    assert_eq!(find_wt(&dry, &wt_safe)["status"], "candidate");
    assert_eq!(find_wt(&dry, &wt_secret)["reason"], "secret_env");
}

#[test]
fn archive_pushes_dirty_worktree_snapshot_and_handles_collision() {
    let root = temp_root("archive-dirty-push");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    let del_log = root.0.join("deletions.log");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (origin, repo) = init_origin_and_repo(&root.0, "dirtyproj");

    let wt_push = wt_root.join("dirtyproj/wt-dirty-push");
    add_worktree(&repo, &wt_push, "b-dirty-push");
    let push_head = git(&wt_push, &["rev-parse", "HEAD"]).trim().to_owned();
    fs::write(wt_push.join("README.md"), "tracked edit push\n").unwrap();
    fs::create_dir_all(wt_push.join("notes")).unwrap();
    fs::write(wt_push.join("notes/todo.txt"), "untracked push\n").unwrap();
    age_files(&wt_push, 10);

    let wt_clean = wt_root.join("dirtyproj/wt-dirty-clean");
    add_worktree(&repo, &wt_clean, "b-dirty-clean");
    fs::write(wt_clean.join("README.md"), "tracked edit clean\n").unwrap();
    fs::create_dir_all(wt_clean.join("notes")).unwrap();
    fs::write(wt_clean.join("notes/todo.txt"), "untracked clean\n").unwrap();
    age_files(&wt_clean, 10);

    let wt_helper = wt_root.join("dirtyproj/wt-helper");
    add_worktree(&repo, &wt_helper, "b-helper");
    git(&wt_helper, &["checkout", "-q", "--orphan", "orphan-dirty"]);
    fs::write(wt_helper.join("other.txt"), "unrelated\n").unwrap();
    git(&wt_helper, &["add", "other.txt"]);
    git(&wt_helper, &["commit", "-q", "-m", "unrelated"]);
    let other_sha = git(&wt_helper, &["rev-parse", "HEAD"]).trim().to_owned();
    git(
        &wt_helper,
        &[
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/archive/wt-dirty-collide",
        ],
    );
    git(&repo, &["worktree", "remove", wt_helper.to_str().unwrap()]);

    let wt_collide = wt_root.join("dirtyproj/wt-dirty-collide");
    add_worktree(&repo, &wt_collide, "b-dirty-collide");
    fs::write(wt_collide.join("README.md"), "tracked edit collide\n").unwrap();
    fs::write(wt_collide.join("extra.txt"), "untracked collide\n").unwrap();
    age_files(&wt_collide, 10);

    let push_only = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_push.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--push-only",
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        None,
    );
    let push_row = find_wt(&push_only, &wt_push);
    assert_eq!(push_row["status"], "pushed");
    assert_eq!(push_row["ref"], "refs/heads/archive/wt-dirty-push");
    assert!(wt_push.exists());
    assert_eq!(
        git(&wt_push, &["rev-parse", "HEAD"]).trim(),
        push_head,
        "local HEAD must not be mutated"
    );
    assert_eq!(
        fs::read_to_string(wt_push.join("README.md")).unwrap(),
        "tracked edit push\n"
    );
    assert_eq!(
        fs::read_to_string(wt_push.join("notes/todo.txt")).unwrap(),
        "untracked push\n"
    );
    assert_eq!(
        git(
            &origin,
            &["show", "refs/heads/archive/wt-dirty-push:README.md"]
        ),
        "tracked edit push\n"
    );
    assert_eq!(
        git(
            &origin,
            &["show", "refs/heads/archive/wt-dirty-push:notes/todo.txt"]
        ),
        "untracked push\n"
    );

    let clean = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--clean",
        ],
        &[
            ("WORKTREE_APPROVED", "1"),
            ("DISK_MAGICIAN_DELETION_LOG", del_log.to_str().unwrap()),
            ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
        ],
        None,
    );
    let clean_row = find_wt(&clean, &wt_clean);
    assert_eq!(clean_row["status"], "archived");
    assert_eq!(clean_row["ref"], "refs/heads/archive/wt-dirty-clean");
    assert!(!wt_clean.exists());
    assert_eq!(
        git(
            &origin,
            &["show", "refs/heads/archive/wt-dirty-clean:README.md"]
        ),
        "tracked edit clean\n"
    );
    assert_eq!(
        git(
            &origin,
            &["show", "refs/heads/archive/wt-dirty-clean:notes/todo.txt"]
        ),
        "untracked clean\n"
    );

    let collide_row = find_wt(&clean, &wt_collide);
    assert_eq!(collide_row["status"], "archived");
    let collide_ref = collide_row["ref"].as_str().unwrap();
    assert!(
        collide_ref.starts_with("refs/heads/archive/wt-dirty-collide-wip-"),
        "expected wip suffix ref, got {collide_ref}"
    );
    assert!(!wt_collide.exists());
    assert_eq!(
        git(
            &origin,
            &["rev-parse", "refs/heads/archive/wt-dirty-collide"]
        )
        .trim(),
        other_sha
    );
    assert_eq!(
        git(&origin, &["show", &format!("{collide_ref}:README.md")]),
        "tracked edit collide\n"
    );
    assert_eq!(
        git(&origin, &["show", &format!("{collide_ref}:extra.txt")]),
        "untracked collide\n"
    );

    let log_text = fs::read_to_string(&del_log).unwrap();
    assert!(log_text.contains("refs/heads/archive/wt-dirty-clean"));
    assert!(log_text.contains(collide_ref));
}

#[test]
fn archive_dirty_fails_closed_on_missing_or_broken_remote() {
    let root = temp_root("archive-dirty-broken-remote");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (_orig1, repo_missing) = init_origin_and_repo(&root.0, "noremote");
    git(&repo_missing, &["remote", "remove", "origin"]);
    let wt_missing = wt_root.join("noremote/wt-missing");
    add_worktree(&repo_missing, &wt_missing, "b-missing");
    let missing_head = git(&wt_missing, &["rev-parse", "HEAD"]).trim().to_owned();
    fs::write(wt_missing.join("README.md"), "edit missing\n").unwrap();
    fs::write(wt_missing.join("keep.txt"), "keep missing\n").unwrap();
    age_files(&wt_missing, 10);

    let (_orig2, repo_broken) = init_origin_and_repo(&root.0, "brokenremote");
    let bad_url = root.0.join("does-not-exist.git");
    git(
        &repo_broken,
        &["remote", "set-url", "origin", bad_url.to_str().unwrap()],
    );
    let wt_broken = wt_root.join("brokenremote/wt-broken");
    add_worktree(&repo_broken, &wt_broken, "b-broken");
    let broken_head = git(&wt_broken, &["rev-parse", "HEAD"]).trim().to_owned();
    fs::write(wt_broken.join("README.md"), "edit broken\n").unwrap();
    fs::write(wt_broken.join("keep.txt"), "keep broken\n").unwrap();
    age_files(&wt_broken, 10);

    for extra in ["--push-only", "--clean"] {
        let rep = run_diskm(
            &[
                "worktree-archive",
                "--root",
                wt_root.to_str().unwrap(),
                "--state-dir",
                state.to_str().unwrap(),
                extra,
            ],
            &[
                ("WORKTREE_APPROVED", "1"),
                ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
            ],
            None,
        );
        assert_eq!(find_wt(&rep, &wt_missing)["reason"], "push_failed");
        assert_eq!(find_wt(&rep, &wt_broken)["reason"], "push_failed");
    }

    for (wt, head, tag) in [
        (&wt_missing, missing_head, "missing"),
        (&wt_broken, broken_head, "broken"),
    ] {
        assert!(wt.exists());
        assert_eq!(git(wt, &["rev-parse", "HEAD"]).trim(), head);
        assert_eq!(
            fs::read_to_string(wt.join("README.md")).unwrap(),
            format!("edit {tag}\n")
        );
        assert_eq!(
            fs::read_to_string(wt.join("keep.txt")).unwrap(),
            format!("keep {tag}\n")
        );
    }
}

#[test]
fn archive_dirty_fails_closed_on_secret_files() {
    let root = temp_root("archive-dirty-secret");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (origin, repo) = init_origin_and_repo(&root.0, "secretproj");
    let cases = [
        ("wt-env", ".env", "API_KEY=1\n"),
        ("wt-env-upper", ".ENV", "API_KEY=1\n"),
        ("wt-env-local", ".env.local", "SECRET=2\n"),
        ("wt-pem", "certs/server.pem", "PEM\n"),
        ("wt-key", "private.key", "KEY\n"),
        ("wt-creds", "credentials.json", "{}\n"),
    ];
    let mut wts = Vec::new();
    for (name, rel, body) in cases {
        let wt = wt_root.join("secretproj").join(name);
        add_worktree(&repo, &wt, name);
        let path = wt.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        age_files(&wt, 10);
        wts.push((name, wt));
    }

    for flag in [None, Some("--push-only"), Some("--clean")] {
        let mut args = vec![
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ];
        if let Some(f) = flag {
            args.push(f);
        }
        let rep = run_diskm(
            &args,
            &[
                ("WORKTREE_APPROVED", "1"),
                ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
            ],
            None,
        );
        for (name, wt) in &wts {
            assert_eq!(find_wt(&rep, wt)["reason"], "dirty_secret");
            assert!(wt.exists());
            assert!(git(
                &origin,
                &["ls-remote", ".", &format!("refs/heads/archive/{name}")]
            )
            .trim()
            .is_empty());
        }
    }
}

#[test]
fn archive_dirty_fails_closed_on_nested_repo_and_submodule() {
    let root = temp_root("archive-nested-repo");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let (origin, repo) = init_origin_and_repo(&root.0, "nestproj");
    let wt_embedded = wt_root.join("nestproj/wt-embedded");
    add_worktree(&repo, &wt_embedded, "b-embedded");
    let nested = wt_embedded.join("sub");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    git(&nested, &["config", "user.email", "t@example.com"]);
    git(&nested, &["config", "user.name", "t"]);
    fs::write(nested.join("inner.txt"), "precious\n").unwrap();
    git(&nested, &["add", "inner.txt"]);
    git(&nested, &["commit", "-q", "-m", "inner"]);
    age_files(&wt_embedded, 10);

    let wt_submod = wt_root.join("nestproj/wt-submod");
    add_worktree(&repo, &wt_submod, "b-submod");
    let (sub_origin, _) = init_origin_and_repo(&root.0, "suborigin");
    git(
        &wt_submod,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_origin.to_str().unwrap(),
            "deps/sub",
        ],
    );
    git(&wt_submod, &["commit", "-q", "-m", "add submodule"]);
    fs::write(wt_submod.join("deps/sub/local.txt"), "dirty-sub\n").unwrap();
    age_files(&wt_submod, 10);

    for flag in [None, Some("--push-only"), Some("--clean")] {
        let mut args = vec![
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ];
        if let Some(f) = flag {
            args.push(f);
        }
        let rep = run_diskm(
            &args,
            &[
                ("WORKTREE_APPROVED", "1"),
                ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
            ],
            None,
        );
        for (name, wt) in [("b-embedded", &wt_embedded), ("b-submod", &wt_submod)] {
            assert_eq!(find_wt(&rep, wt)["reason"], "nested_repo");
            assert!(wt.exists());
            assert!(git(
                &origin,
                &["ls-remote", ".", &format!("refs/heads/archive/{name}")]
            )
            .trim()
            .is_empty());
        }
    }
    assert!(wt_embedded.join("sub/inner.txt").exists());
    assert!(wt_submod.join("deps/sub/local.txt").exists());
}

#[test]
fn explicit_worktree_release_is_scoped_and_keeps_vetoes() {
    let root = temp_root("explicit-release");
    let base = fs::canonicalize(&root.0).unwrap();
    let (origin, repo) = init_origin_and_repo(&base, "app");
    let wt = base.join("done");
    add_worktree(&repo, &wt, "topic");
    git(&wt, &["switch", "--detach"]);
    let state = base.join("state");
    let leases = state.join("worktree_leases");
    fs::create_dir_all(&leases).unwrap();
    let meta = fs::metadata(&wt).unwrap();
    let owner = std::process::id();
    let record = json!({"path":wt,"kind":"worktree","pending":false,
        "checkout_dev":meta.dev(),"checkout_ino":meta.ino(),
        "owner":{"pid":owner},"owners":[{"pid":owner}]});
    let lease = leases.join("one.json");
    fs::write(&lease, record.to_string()).unwrap();
    let log = base.join("deletions.tsv");
    let envs = [
        ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
        ("DISK_MAGICIAN_DELETION_LOG", log.to_str().unwrap()),
        ("WORKTREE_APPROVED", "1"),
    ];
    let path = wt.to_str().unwrap();
    let pid = owner.to_string();
    let args = [
        "worktree-archive",
        "--root",
        path,
        "--release-worktree",
        "DELETION APPROVED",
        "--owner-pid",
        &pid,
    ];
    let mut clean = args.to_vec();
    clean.push("--clean");
    let reason = |args: &[&str], cwd: Option<&Path>| {
        find_wt(&run_diskm(args, &envs, cwd), &wt)["reason"].clone()
    };
    assert_eq!(reason(&args[..3], None), "held");
    for invalid in [
        vec!["--root", path],
        vec!["--push-only"],
        vec!["--min-days", "1"],
    ] {
        assert!(!Command::new(DISKM)
            .args(args)
            .args(invalid)
            .output()
            .unwrap()
            .status
            .success());
    }
    let mut parent = args;
    parent[2] = base.to_str().unwrap();
    assert!(!Command::new(DISKM)
        .args(parent)
        .output()
        .unwrap()
        .status
        .success());
    git(&wt, &["switch", "topic"]);
    assert_eq!(reason(&clean, None), "attached");
    git(&wt, &["switch", "--detach"]);
    git(&wt, &["commit", "--allow-empty", "-m", "unmerged"]);
    assert_eq!(reason(&clean, None), "not_merged");
    git(&wt, &["switch", "--detach", "main"]);
    let mut replaced = record.clone();
    replaced["checkout_ino"] = json!(meta.ino() + 1);
    fs::write(&lease, replaced.to_string()).unwrap();
    assert_eq!(reason(&clean, None), "held");
    fs::write(&lease, record.to_string()).unwrap();
    let mut wrong = args;
    wrong[4] = "yes";
    assert!(!Command::new(DISKM)
        .args(wrong)
        .output()
        .unwrap()
        .status
        .success());
    wrong[4] = args[4];
    wrong[6] = "999999";
    assert_eq!(reason(&wrong, None), "held");
    let mut group = record.clone();
    group["owners"] = json!([{"pid":owner},{"pid":1}]);
    fs::write(&lease, group.to_string()).unwrap();
    assert_eq!(reason(&clean, None), "held");
    fs::write(&lease, record.to_string()).unwrap();
    assert_eq!(reason(&clean, Some(&wt)), "open_files");
    let holds = state.join("evidence-holds.json");
    fs::write(&holds, json!({(path):"preserve"}).to_string()).unwrap();
    assert_eq!(reason(&clean, None), "held");
    fs::write(&holds, "{}").unwrap();
    fs::write(wt.join("README.md"), "edits\n").unwrap();
    assert_eq!(reason(&clean, None), "dirty");
    fs::write(wt.join("README.md"), "base\n").unwrap();
    let report = run_diskm(&args, &envs, None);
    assert_eq!(find_wt(&report, &wt)["status"], "candidate");
    assert_eq!(report["release"]["owner_pid"], owner);
    assert!(wt.exists());
    assert_eq!(reason(&args[..3], None), "held");
    // A remote hook simulates an evidence hold arriving during backup.
    use std::os::unix::fs::PermissionsExt;
    let hook = origin.join("hooks/post-receive");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\nprintf '%s' '{}' > '{}'\n",
            json!({(path):"late"}),
            holds.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(reason(&clean, None), "held");
    assert!(wt.exists());
    fs::write(&holds, "{}").unwrap();
    let mut routed = envs.to_vec();
    routed.push(("GIT_DIR", "/nonexistent-diskm-git-dir"));
    assert_eq!(
        find_wt(&run_diskm(&args, &routed, None), &wt)["status"],
        "candidate"
    );
    let result = run_diskm(&clean, &envs, None);
    assert_eq!(find_wt(&result, &wt)["status"], "archived");
    assert!(!wt.exists());
    assert!(git(&origin, &["ls-remote", ".", "refs/heads/archive/done"])
        .contains(git(&repo, &["rev-parse", "HEAD"]).trim()));
    assert!(fs::read_to_string(&log).unwrap().contains(path));
}

#[test]
fn explicit_worktree_release_rejects_assume_unchanged_edits() {
    let root = temp_root("release-assume-unchanged");
    let base = fs::canonicalize(&root.0).unwrap();
    let (_, repo) = init_origin_and_repo(&base, "app");
    let wt = base.join("done");
    add_worktree(&repo, &wt, "topic");
    git(&wt, &["switch", "--detach"]);
    let state = base.join("state");
    let leases = state.join("worktree_leases");
    fs::create_dir_all(&leases).unwrap();
    let meta = fs::metadata(&wt).unwrap();
    let owner = std::process::id();
    fs::write(
        leases.join("one.json"),
        json!({"path":wt,"kind":"worktree","pending":false,
            "checkout_dev":meta.dev(),"checkout_ino":meta.ino(),
            "owner":{"pid":owner},"owners":[{"pid":owner}]})
        .to_string(),
    )
    .unwrap();
    let envs = [
        ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
        ("WORKTREE_APPROVED", "1"),
    ];
    let args = [
        "worktree-archive",
        "--root",
        wt.to_str().unwrap(),
        "--release-worktree",
        "DELETION APPROVED",
        "--owner-pid",
        &owner.to_string(),
        "--clean",
    ];
    git(&wt, &["update-index", "--assume-unchanged", "README.md"]);
    fs::write(wt.join("README.md"), "unrecorded tracked edit\n").unwrap();
    let result = run_diskm(&args, &envs, None);
    assert_eq!(find_wt(&result, &wt)["reason"], "dirty");
    assert!(wt.is_dir(), "a local edit must never be discarded");
    assert_eq!(
        fs::read_to_string(wt.join("README.md")).unwrap(),
        "unrecorded tracked edit\n"
    );
}

#[test]
fn explicit_worktree_release_does_not_accept_a_suffix_matching_branch() {
    let root = temp_root("release-main-suffix");
    let base = fs::canonicalize(&root.0).unwrap();
    let (origin, repo) = init_origin_and_repo(&base, "app");
    let wt = base.join("done");
    add_worktree(&repo, &wt, "topic");
    git(&wt, &["switch", "--detach"]);
    let state = base.join("state");
    let leases = state.join("worktree_leases");
    fs::create_dir_all(&leases).unwrap();
    let meta = fs::metadata(&wt).unwrap();
    let owner = std::process::id();
    fs::write(
        leases.join("one.json"),
        json!({"path":wt,"kind":"worktree","pending":false,
            "checkout_dev":meta.dev(),"checkout_ino":meta.ino(),
            "owner":{"pid":owner},"owners":[{"pid":owner}]})
        .to_string(),
    )
    .unwrap();
    let envs = [
        ("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap()),
        ("WORKTREE_APPROVED", "1"),
    ];
    let args = [
        "worktree-archive",
        "--root",
        wt.to_str().unwrap(),
        "--release-worktree",
        "DELETION APPROVED",
        "--owner-pid",
        &owner.to_string(),
        "--clean",
    ];
    git(&wt, &["commit", "--allow-empty", "-m", "candidate"]);
    let candidate = git(&wt, &["rev-parse", "HEAD"]).trim().to_owned();
    git(
        &wt,
        &[
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/aaa/refs/heads/main",
        ],
    );
    let result = run_diskm(&args, &envs, None);
    assert_eq!(find_wt(&result, &wt)["reason"], "not_merged");
    assert!(wt.is_dir());
    assert_eq!(
        git(&origin, &["rev-parse", "refs/heads/aaa/refs/heads/main"]).trim(),
        candidate
    );
}

#[test]
fn archive_pushes_dirty_sparse_worktree_snapshot() {
    let root = temp_root("archive-sparse-dirty");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let (origin, repo) = init_origin_and_repo(&root.0, "sparseproj");
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(repo.join("docs/kept.md"), "kept\n").unwrap();
    git(&repo, &["add", "docs/kept.md"]);
    git(&repo, &["commit", "-q", "-m", "docs"]);
    git(&repo, &["push", "-q", "origin", "main"]);

    let wt = wt_root.join("sparseproj/wt-sparse");
    add_worktree(&repo, &wt, "b-sparse");
    git(
        &wt,
        &["sparse-checkout", "set", "--no-cone", "/*", "!/docs/"],
    );
    fs::write(wt.join("README.md"), "staged sparse\n").unwrap();
    git(&wt, &["add", "README.md"]);
    fs::write(wt.join("README.md"), "tracked edit sparse\n").unwrap();
    fs::create_dir_all(wt.join("docs")).unwrap();
    fs::write(wt.join("docs/new-note.md"), "untracked in sparse dir\n").unwrap();
    age_files(&wt, 10);

    let rep = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--push-only",
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        None,
    );
    let row = find_wt(&rep, &wt);
    assert_eq!(row["status"], "pushed", "row: {row}");
    assert_eq!(
        git(
            &origin,
            &["show", "refs/heads/archive/wt-sparse:docs/new-note.md"]
        ),
        "untracked in sparse dir\n"
    );
    assert_eq!(
        git(&origin, &["show", "refs/heads/archive/wt-sparse:README.md"]),
        "tracked edit sparse\n"
    );
    assert_eq!(
        git(
            &origin,
            &["show", "refs/heads/archive/wt-sparse^:README.md"]
        ),
        "staged sparse\n"
    );
    assert_eq!(
        git(
            &origin,
            &["show", "refs/heads/archive/wt-sparse:docs/kept.md"]
        ),
        "kept\n"
    );
    assert_eq!(git(&wt, &["show", ":README.md"]), "staged sparse\n");
    assert!(wt.exists());
}

#[test]
fn archive_does_not_treat_vendored_node_modules_env_as_secret() {
    let root = temp_root("archive-vendor-env");
    let wt_root = root.0.join("worktrees");
    let state = root.0.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let (_origin, repo) = init_origin_and_repo(&root.0, "vendorproj");
    fs::write(repo.join(".gitignore"), "node_modules\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore node_modules"]);

    let wt_vendor = wt_root.join("vendorproj/wt-vendor");
    add_worktree(&repo, &wt_vendor, "b-vendor");
    fs::create_dir_all(wt_vendor.join("node_modules/expo/fixtures")).unwrap();
    fs::write(
        wt_vendor.join("node_modules/expo/fixtures/.env"),
        "FIXTURE=1\n",
    )
    .unwrap();

    age_files(&wt_vendor, 10);

    let wt_real = wt_root.join("vendorproj/wt-real");
    add_worktree(&repo, &wt_real, "b-real");
    fs::write(wt_real.join(".env.local"), "SECRET=1\n").unwrap();
    age_files(&wt_real, 10);

    let dry = run_diskm(
        &[
            "worktree-archive",
            "--root",
            wt_root.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
        ],
        &[("DISK_MAGICIAN_STATE_DIR", state.to_str().unwrap())],
        None,
    );
    assert_eq!(
        find_wt(&dry, &wt_vendor)["status"],
        "candidate",
        "vendor row: {}",
        find_wt(&dry, &wt_vendor)
    );
    assert_eq!(find_wt(&dry, &wt_real)["reason"], "dirty_secret");
}
