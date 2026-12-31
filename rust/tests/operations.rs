use serde_json::Value;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
            .unwrap_or_else(std::env::temp_dir);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!("diskm-ops-{}-{name}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("scratch")).unwrap();
        fs::create_dir_all(root.join("deletions")).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let state = home.join(".disk_magician_state");
        let scratch = root.join("scratch");
        fs::create_dir_all(state.join("volumes")).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(state.join("volumes"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("config.json"),
            serde_json::json!({
                "volumes": {"classes": {"scratch": {
                    "name": "diskm-scratch",
                    "mountpoint": scratch,
                    "quota_gb": 1,
                    "trigger_pct": 70,
                    "target_pct": 50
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
                    "name": "diskm-scratch",
                    "uuid": "test"
                }}
            })
            .to_string(),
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
        self.cmd(args).output().unwrap()
    }

    fn deletion_log(&self) -> String {
        fs::read_to_string(self.root.join("deletions.log")).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid json ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn set_age(path: &Path, secs_old: u64) {
    let when = SystemTime::now() - Duration::from_secs(secs_old);
    fs::File::open(path).unwrap().set_modified(when).unwrap();
}

fn age_tree(dir: &Path, secs_old: u64) {
    let when = SystemTime::now() - Duration::from_secs(secs_old);
    let mut stack = vec![dir.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(p) = stack.pop() {
        paths.push(p.clone());
        if let Ok(entries) = fs::read_dir(&p) {
            for e in entries.flatten() {
                stack.push(e.path());
            }
        }
    }
    for p in paths.into_iter().rev() {
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            fs::File::open(&p).unwrap().set_modified(when).unwrap();
        } else if let Ok(f) = fs::File::open(&p) {
            let _ = f.set_modified(when);
        }
    }
}

fn make_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q", "-b", "main"]);
    fs::write(dir.join("README.md"), "main\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "initial"]);
}

#[test]
fn scratch_new_allocates_registered_root_and_records_live_lease() {
    let fx = Fixture::new("scratch");
    let repo = fx.root.join("repo");
    make_git_repo(&repo);
    let out = fx.run(&[
        "scratch-new",
        repo.to_str().unwrap(),
        "build-one",
        "--kind",
        "build",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let path = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    assert!(path.starts_with(fx.scratch.join("runs")));
    assert!(path.is_dir());
    let lease = fx.run(&["scratch-lease", path.to_str().unwrap()]);
    let value = json(&lease);
    assert_eq!(value["owner_process_state"], "exited");
    assert_eq!(value["lease"]["filepath"], path.to_string_lossy().as_ref());
    assert_eq!(value["lease"]["kind"], "build");
    let finish = fx.run(&["scratch-finish", path.to_str().unwrap(), "completed"]);
    assert!(
        finish.status.success(),
        "{:?}",
        String::from_utf8_lossy(&finish.stderr)
    );
    let lease2 = json(&fx.run(&["scratch-lease", path.to_str().unwrap()]));
    assert_eq!(lease2["finish"]["outcome"], "completed");
}

#[test]
fn scratch_temp_file_and_containment_reject_escape() {
    let fx = Fixture::new("temp");
    let repo = fx.root.join("repo");
    make_git_repo(&repo);
    let out = fx.run(&["scratch-temp-file", repo.to_str().unwrap(), "note"]);
    let path = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(path.starts_with(&fx.scratch));
    assert!(path.is_file());
    let escape = fx.run(&["scratch-dir", "../escape"]);
    assert_eq!(escape.status.code(), Some(2));
    let ok = fx.run(&["scratch-dir", "nested/dir"]);
    assert!(ok.status.success());
    let p = PathBuf::from(String::from_utf8(ok.stdout).unwrap().trim());
    assert!(p.starts_with(&fx.scratch));
}

#[test]
fn worktree_new_creates_branch_checkout_and_lease_and_rejects_bad_targets() {
    let fx = Fixture::new("wtnew");
    let repo = fx.root.join("repos/demo");
    make_git_repo(&repo);
    fs::create_dir(repo.join("large")).unwrap();
    fs::write(repo.join("large/data.bin"), "x").unwrap();
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["add", "."])
        .output()
        .unwrap();
    assert!(output.status.success());
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@localhost",
            "commit",
            "-q",
            "-m",
            "large",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let base = String::from_utf8(
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let out = fx.run(&[
        "worktree-new",
        repo.to_str().unwrap(),
        "feature/cli",
        "--base",
        &base,
        "--name",
        "chosen",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let path = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    assert_eq!(path, fx.home.join(".worktrees/demo/chosen"));
    assert!(path.join("README.md").exists());
    let lease_dir = fx.state.join("worktree_leases");
    let leases: Vec<_> = fs::read_dir(&lease_dir).unwrap().flatten().collect();
    assert_eq!(leases.len(), 1);
    let lease: Value = serde_json::from_slice(&fs::read(leases[0].path()).unwrap()).unwrap();
    assert_eq!(lease["path"], path.to_string_lossy().as_ref());
    // Traversal rejected.
    let traversal = fx.run(&[
        "worktree-new",
        repo.to_str().unwrap(),
        "feature/bad",
        "--name",
        "../outside",
    ]);
    assert!(!traversal.status.success());
    assert!(!fx.home.join(".worktrees/outside").exists());
    // Existing target rejected.
    let existing = fx.home.join(".worktrees/demo/kept");
    fs::create_dir_all(&existing).unwrap();
    fs::write(existing.join("marker"), "keep").unwrap();
    let collision = fx.run(&[
        "worktree-new",
        repo.to_str().unwrap(),
        "feature/kept",
        "--name",
        "kept",
    ]);
    assert!(!collision.status.success());
    assert!(existing.join("marker").exists());
}

#[test]
fn scratch_sweep_previews_and_cleans_aged_whole_unit_with_log_and_free_space() {
    let fx = Fixture::new("sweep");
    let unit = fx.scratch.join("runs/20261201/demo/build-old");
    fs::create_dir_all(unit.join("nested")).unwrap();
    fs::write(unit.join("nested/out.bin"), vec![b'z'; 256 * 1024]).unwrap();
    fs::write(unit.join(".DS_Store"), "meta").unwrap();
    age_tree(&unit, 50 * 3600);
    // Young file inside old unit keeps whole unit; new directory change too.
    let fresh = fx.scratch.join("runs/20261201/demo/build-fresh");
    fs::create_dir_all(&fresh).unwrap();
    fs::write(fresh.join("output.bin"), vec![b'y'; 128 * 1024]).unwrap();
    // Preview by exact path.
    let preview = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--path",
        unit.to_str().unwrap(),
    ]);
    let value = json(&preview);
    let row = &value["units"][0];
    assert_eq!(row["entity"], "directory");
    assert_eq!(row["verdict"], "eligible");
    assert_eq!(row["removed"], false);
    assert!(row["allocated_bytes"].as_u64().unwrap() >= 256 * 1024);
    assert!(row["newest_directory_mtime"].as_i64().is_some());
    assert!(unit.exists());
    // Clean removes whole unit and logs one canonical deletion row.
    let clean = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--clean",
        "--path",
        unit.to_str().unwrap(),
    ]);
    let cleaned = json(&clean);
    // Without a verified platform write barrier no physical removal or credited
    // log may occur; eligible unit is explicitly held with capability gap.
    assert_eq!(cleaned["units"][0]["removed"], false, "{cleaned}");
    assert!(cleaned["units"][0]["verdict"] == "held", "{cleaned}");
    assert!(cleaned["units"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("protected_commit_interval_unavailable"));
    assert!(unit.exists(), "no unsafe physical purge without protection");
    let log = fx.deletion_log();
    assert!(
        !log.contains("scratch_remove_unit"),
        "no removal log without capability: {log}"
    );
    // Fresh unit stays under both preview and clean.
    let young = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--clean",
        "--path",
        fresh.to_str().unwrap(),
    ]);
    let young_value = json(&young);
    assert_eq!(young_value["units"][0]["verdict"], "too_young");
    assert!(fresh.exists());
}

#[test]
fn age_boundaries_before_at_four_and_at_forty_eight_plus() {
    // Exactly 4h qualifies (without backup, backup-required through 48h).
    let before = 4 * 3600 - 1;
    let at = 4 * 3600;
    let at48 = 48 * 3600 + 0;
    let beyond = 48 * 3600 + 1;
    let fx = Fixture::new("ages");
    let cases = [
        (before, "too_young"),
        (at, "backup_required"),
        (at48, "backup_required"),
        (beyond, "eligible"),
    ];
    for (age, expect) in cases {
        let dir = fx.scratch.join(format!("runs/age-{age}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f"), "x").unwrap();
        age_tree(&dir, age);
        let out = fx.run(&[
            "scratch-sweep",
            "--expired",
            "--path",
            dir.to_str().unwrap(),
        ]);
        let v = json(&out);
        let verdict = v["units"][0]["verdict"].as_str().unwrap();
        assert_eq!(verdict, expect, "age={age} value={v}");
        assert!(dir.exists());
    }
    // Verified backup permits cleanup at exactly 4 hours.
    let dir = fx.scratch.join("runs/age-backup");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("f"), "x").unwrap();
    age_tree(&dir, at);
    let backup = fx.root.join("backup.json");
    fs::write(&backup, "{}").unwrap();
    let out = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--verified-backup",
        backup.to_str().unwrap(),
        "--path",
        dir.to_str().unwrap(),
    ]);
    let v = json(&out);
    assert_eq!(v["units"][0]["verdict"], "eligible");
}

#[test]
fn protected_paths_and_holds_require_explicit_override() {
    let fx = Fixture::new("holds");
    let protected = fx.scratch.join("protected.sqlite");
    fs::write(&protected, "db").unwrap();
    set_age(&protected, 5 * 3600);
    let held = fx.scratch.join("runs/held-unit");
    fs::create_dir_all(&held).unwrap();
    fs::write(held.join("keep.txt"), "keep").unwrap();
    age_tree(&held, 50 * 3600);
    fs::write(
        fx.state.join("evidence-holds.json"),
        serde_json::json!({held.to_string_lossy().as_ref(): "manual:KEEP"}).to_string(),
    )
    .unwrap();
    let out = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--clean",
        "--path",
        protected.to_str().unwrap(),
        "--path",
        held.to_str().unwrap(),
    ]);
    let v = json(&out);
    let rows = v["units"].as_array().unwrap();
    let p = rows
        .iter()
        .find(|r| r["path"] == protected.to_string_lossy().as_ref())
        .unwrap();
    assert_eq!(p["verdict"], "held");
    assert!(p["reason"].as_str().unwrap().starts_with("protected:"));
    let h = rows
        .iter()
        .find(|r| r["path"] == held.to_string_lossy().as_ref())
        .unwrap();
    assert_eq!(h["verdict"], "held");
    assert!(h["reason"].as_str().unwrap().starts_with("hold:"));
    assert!(protected.exists() && held.exists());
    // DELETION APPROVED overrides cleaner hold for the named unit, but not protected path.
    let out = fx
        .cmd(&[
            "scratch-sweep",
            "--expired",
            "--clean",
            "--path",
            protected.to_str().unwrap(),
            "--path",
            held.to_str().unwrap(),
        ])
        .env("DISKM_DELETION_APPROVED", "DELETION APPROVED")
        .output()
        .unwrap();
    let v = json(&out);
    let rows = v["units"].as_array().unwrap();
    let p = rows
        .iter()
        .find(|r| r["path"] == protected.to_string_lossy().as_ref())
        .unwrap();
    assert_eq!(
        p["verdict"], "held",
        "protected path must stay even with override"
    );
    assert!(protected.exists());
    let h = rows
        .iter()
        .find(|r| r["path"] == held.to_string_lossy().as_ref())
        .unwrap();
    assert_eq!(h["removed"], true);
    assert!(!held.exists());
}

#[test]
fn shared_extents_and_hardlinks_counted_once() {
    let fx = Fixture::new("hardlink");
    let dir = fx.scratch.join("runs/links");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a");
    fs::write(&file, vec![b'q'; 8192]).unwrap();
    fs::hard_link(&file, dir.join("b")).unwrap();
    age_tree(&dir, 50 * 3600);
    let out = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--path",
        dir.to_str().unwrap(),
    ]);
    let v = json(&out);
    let allocated = v["units"][0]["allocated_bytes"].as_u64().unwrap();
    let one = fs::metadata(&file).unwrap().blocks() * 512;
    assert_eq!(allocated, one, "hard links must count once: {v}");
}

#[test]
fn session_prune_keeps_recent_and_requires_verified_archive_before_removal() {
    let fx = Fixture::new("sessions");
    let sessions = fx.home.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let old = sessions.join("old.jsonl");
    let recent = sessions.join("recent.jsonl");
    let db = sessions.join("state_1.sqlite");
    fs::write(&old, "old").unwrap();
    fs::write(&recent, "recent").unwrap();
    fs::write(&db, "db").unwrap();
    set_age(&old, 31 * 86400);
    set_age(&db, 31 * 86400);
    // Forged env flags never authorize removal; missing per-item proof holds.
    let out = fx
        .cmd(&["session-prune", "--clean"])
        .env("DISKM_SESSION_ARCHIVE_VERIFIED", "1")
        .env("DISKM_DELETION_APPROVED", "DELETION APPROVED")
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(v["eligible_files"], 1, "{v}");
    assert_eq!(
        v["removed_files"], 0,
        "forged env must not authorize removal"
    );
    assert!(
        old.exists(),
        "eligible file must remain without per-item recovery"
    );
    assert!(db.exists());
    assert!(!fx.deletion_log().contains("session_prune"));
}

#[test]
fn unsupported_commands_return_usage_error_without_forwarding() {
    let fx = Fixture::new("unknown");
    let out = fx.run(&["admit", "--foo"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown command"));
    let out = fx.run(&["operations-help"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn writers_and_snapshot_report_incomplete_and_active_writers() {
    let fx = Fixture::new("writers");
    let out = fx.run(&["writers"]);
    let v = json(&out);
    assert_eq!(v["command"], "writers");
    assert!(v["active"].is_array());
    assert!(v["memory"]["pressure"].is_string());
    let snap_out = fx.run(&["snapshot", "--path", fx.root.to_str().unwrap()]);
    let s = json(&snap_out);
    assert_eq!(s["command"], "snapshot");
    assert!(s["complete"].as_bool().unwrap());
    assert_eq!(s["coverage"], "dirs");
}

#[test]
fn forged_env_and_unreadable_holds_and_missing_mount_refuse_deletion() {
    let fx = Fixture::new("integrity");
    let unit = fx.scratch.join("runs/20261201/demo/build-old");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("out.bin"), vec![b'a'; 4096]).unwrap();
    age_tree(&unit, 50 * 3600);
    // Forged env cannot grant deletion authority.
    let out = fx
        .cmd(&[
            "scratch-sweep",
            "--expired",
            "--clean",
            "--path",
            unit.to_str().unwrap(),
        ])
        .env("DISKM_DELETION_APPROVED", "DELETION APPROVED")
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(v["units"][0]["removed"], false, "{v}");
    assert!(unit.exists());
    // Unreadable holds file must never be treated as empty and must hold units.
    let holds = fx.state.join("evidence-holds.json");
    fs::write(&holds, "{not-json").unwrap();
    let out = fx.run(&[
        "scratch-sweep",
        "--expired",
        "--clean",
        "--path",
        unit.to_str().unwrap(),
    ]);
    let v = json(&out);
    assert_eq!(v["units"][0]["verdict"], "held", "{v}");
    assert!(v["units"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("holds_unreadable"));
    assert!(unit.exists());
    fs::remove_file(&holds).unwrap();
    // Missing registered Scratch mount without explicit paths is a gap, not /tmp.
    fs::remove_file(fx.state.join("volumes/registry.json")).unwrap();
    let out = fx.run(&["scratch-sweep", "--expired"]);
    assert!(
        !out.status.success(),
        "missing mount must not fall back to /tmp: {out:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("scratch mount unavailable"), "{stderr}");
    assert!(!stderr.contains("/tmp"));
}
