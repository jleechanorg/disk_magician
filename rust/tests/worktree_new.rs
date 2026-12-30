use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::var_os("DISKM_SCRATCH")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "diskm-worktree-new-{nonce}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
        fs::create_dir(&path).unwrap();
        fs::create_dir_all(path.join("home/.config/disk-magician")).unwrap();
        fs::write(path.join("home/.gitconfig"), "").unwrap();
        fs::write(
            path.join("home/.config/disk-magician/config.json"),
            r#"{"worktree_sparse_excludes":{"demo":["large"]}}"#,
        )
        .unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn repo(&self) -> PathBuf {
        let repo = self.0.join("repos/demo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("README.md"), "main\n").unwrap();
        fs::create_dir(repo.join("large")).unwrap();
        fs::write(repo.join("large/data.bin"), "large\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        repo
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(DISKM)
            .args(args)
            .env("HOME", self.0.join("home"))
            .env("GIT_CONFIG_GLOBAL", self.0.join("home/.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("WORKTREE_ADMIT_MIN_GB", "0")
            .env("DISK_MAGICIAN_STATE_DIR", self.0.join("state"))
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn success(output: Output) -> PathBuf {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.ends_with('\n'));
    assert_eq!(
        stdout.lines().count(),
        1,
        "stdout must contain only the worktree path"
    );
    PathBuf::from(stdout.trim())
}

#[cfg(unix)]
#[test]
fn creates_named_branch_from_explicit_base_and_records_lease() {
    use std::os::unix::fs::MetadataExt;

    let fx = Fixture::new();
    let repo = fx.repo();
    fs::write(repo.join("later.txt"), "later\n").unwrap();
    git(&repo, &["add", "later.txt"]);
    git(&repo, &["commit", "-q", "-m", "later"]);
    let base = git(&repo, &["rev-parse", "HEAD~1"]).trim().to_owned();
    let path = success(fx.run(&[
        "worktree-new",
        repo.to_str().unwrap(),
        "feature/cli",
        "--base",
        &base,
        "--name",
        "chosen",
    ]));

    assert_eq!(path, fx.0.join("home/.worktrees/demo/chosen"));
    assert_eq!(
        git(&path, &["branch", "--show-current"]).trim(),
        "feature/cli"
    );
    assert!(!path.join("later.txt").exists());
    assert!(path.join("README.md").exists());
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).trim(), base);
    assert!(
        !path.join("large/data.bin").exists(),
        "configured sparse exclusion should be applied"
    );
    let leases = fx.0.join("state/worktree_leases");
    let entries: Vec<_> = fs::read_dir(leases).unwrap().map(Result::unwrap).collect();
    assert_eq!(entries.len(), 1);
    let lease: Value = serde_json::from_slice(&fs::read(entries[0].path()).unwrap()).unwrap();
    assert_eq!(lease["path"], path.to_string_lossy().as_ref());
    assert_eq!(lease["checkout_dev"], fs::metadata(&path).unwrap().dev());
    assert_eq!(lease["checkout_ino"], fs::metadata(&path).unwrap().ino());
    assert!(lease["owners"].is_array());
}

#[cfg(unix)]
#[test]
fn accepts_linked_checkout_and_rejects_traversal_symlinks_and_existing_targets() {
    use std::os::unix::fs::symlink;

    let fx = Fixture::new();
    let repo = fx.repo();
    let linked = fx.0.join("linked-input");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "input",
            linked.to_str().unwrap(),
        ],
    );
    let created = success(fx.run(&["worktree-new", linked.to_str().unwrap(), "feature/linked"]));
    assert_eq!(created, fx.0.join("home/.worktrees/demo/feature-linked"));

    let traversal = fx.run(&[
        "worktree-new",
        repo.to_str().unwrap(),
        "feature/bad",
        "--name",
        "../outside",
    ]);
    assert!(!traversal.status.success());
    assert!(!fx.0.join("home/.worktrees/outside").exists());

    let outside = fx.0.join("outside");
    fs::create_dir(&outside).unwrap();
    let alias = fx.0.join("home/.worktrees/demo/alias");
    symlink(&outside, &alias).unwrap();
    let linked_target = fx.run(&[
        "worktree-new",
        repo.to_str().unwrap(),
        "feature/alias",
        "--name",
        "alias",
    ]);
    assert!(!linked_target.status.success());
    assert!(outside.read_dir().unwrap().next().is_none());

    let existing = fx.0.join("home/.worktrees/demo/kept");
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
    assert_eq!(fs::read(existing.join("marker")).unwrap(), b"keep");
}

#[test]
fn local_remote_and_default_base_without_sparse_config() {
    let fx = Fixture::new();
    let repo = fx.repo();
    let r = repo.to_str().unwrap();
    fs::write(fx.0.join("home/.config/disk-magician/config.json"), "{}").unwrap();
    git(&repo, &["branch", "existing"]);
    git(&repo, &["remote", "add", "origin", r]);
    git(&repo, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/topic",
        ],
    );
    git(&repo, &["commit", "--allow-empty", "-qm", "second"]);
    let rejected = fx.run(&["worktree-new", r, "existing", "--base=main"]);
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    for branch in ["existing", "topic", "fresh"] {
        let mut args = vec!["worktree-new", r, branch];
        if branch == "topic" {
            args.push("--base=main");
        }
        let path = success(fx.run(&args));
        assert_eq!(git(&path, &["branch", "--show-current"]).trim(), branch);
        assert_eq!(
            git(&path, &["rev-parse", "HEAD"]),
            git(&repo, &["rev-parse", "HEAD~1"])
        );
        assert!(path.join("large/data.bin").is_file());
        if branch == "topic" {
            assert_eq!(
                git(&path, &["rev-parse", "--abbrev-ref", "@{u}"]).trim(),
                "origin/topic"
            );
        }
    }
}

#[test]
fn refuses_low_space_before_making_branch_or_checkout() {
    let fx = Fixture::new();
    let repo = fx.repo();
    let result = Command::new(DISKM)
        .arg("worktree-new")
        .arg(&repo)
        .arg("refused")
        .env("HOME", fx.0.join("home"))
        .env("WORKTREE_ADMIT_MIN_GB", u64::MAX.to_string())
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(75));
    assert!(result.stdout.is_empty());
    assert!(!fx.0.join("home/.worktrees/demo/refused").exists());
    assert!(git(&repo, &["branch", "--list", "refused"]).is_empty());
}

#[test]
fn bash_command_substitution_keeps_the_calling_shell_as_an_owner() {
    check_shell("/bin/bash");
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_command_substitution_keeps_the_calling_shell_as_an_owner() {
    check_shell("/bin/zsh");
}

fn check_shell(shell: &str) {
    let fx = Fixture::new();
    let repo = fx.repo();
    let result = Command::new(shell)
        .arg("-c")
        .arg(r#"p=$("$1" worktree-new "$2" shell-test && :) && test -d "$p" && echo "$$""#)
        .arg("test")
        .arg(DISKM)
        .arg(repo)
        .env("HOME", fx.0.join("home"))
        .env("DISK_MAGICIAN_STATE_DIR", fx.0.join("state"))
        .env("WORKTREE_ADMIT_MIN_GB", "0")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let shell: u32 = String::from_utf8(result.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let file = fs::read_dir(fx.0.join("state/worktree_leases"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lease: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert!(
        lease["owners"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["pid"] == shell),
        "{lease}"
    );
}

#[test]
fn broken_lease_store_does_not_create_an_unprotected_checkout() {
    let fx = Fixture::new();
    let repo = fx.repo();
    fs::write(fx.0.join("state"), "keep").unwrap();
    let result = fx.run(&["worktree-new", repo.to_str().unwrap(), "no-lease"]);
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(!fx.0.join("home/.worktrees/demo/no-lease").exists());
    assert!(git(&repo, &["branch", "--list", "no-lease"]).is_empty());
}

#[test]
fn rejects_redirected_parent_and_invalid_base_without_claiming_path() {
    let fx = Fixture::new();
    let repo = fx.repo();
    let r = repo.to_str().unwrap();
    let invalid = fx.run(&["worktree-new", r, "bad-base", "--base=no-such-ref"]);
    assert!(!invalid.status.success() && invalid.stdout.is_empty());
    let parent = fx.0.join("home/.worktrees/demo");
    assert!(!parent.join("bad-base").exists());
    fs::remove_dir(&parent).unwrap();
    std::os::unix::fs::symlink(&repo, &parent).unwrap();
    let escaped = fx.run(&["worktree-new", r, "escape"]);
    assert!(!escaped.status.success() && escaped.stdout.is_empty());
    assert!(!repo.join("escape").exists());
}

#[test]
fn rejects_a_branch_already_checked_out_and_keeps_the_original() {
    let fx = Fixture::new();
    let repo = fx.repo();
    let r = repo.to_str().unwrap();
    let first = success(fx.run(&["worktree-new", r, "feature", "--name=first"]));
    fs::write(first.join("mine"), "preserve").unwrap();
    let result = fx.run(&["worktree-new", r, "feature", "--name=second"]);
    assert!(!result.status.success() && result.stdout.is_empty());
    assert_eq!(fs::read(first.join("mine")).unwrap(), b"preserve");
    assert!(!first.parent().unwrap().join("second").exists());
}

#[test]
fn archive_honors_a_live_owner_even_after_an_older_lease_for_the_same_identity() {
    let fx = Fixture::new();
    let repo = fx.repo();
    let path = success(fx.run(&["worktree-new", repo.to_str().unwrap(), "protected"]));
    let dir = fx.0.join("state/worktree_leases");
    let original = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let live = fs::read(&original).unwrap();
    let mut dead: Value = serde_json::from_slice(&live).unwrap();
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    dead["owners"] = serde_json::json!([{"pid":pid}]);
    dead["owner"] = serde_json::json!({"pid":pid});
    fs::write(dir.join("older.json"), &live).unwrap();
    // Give the first directory entry the dead owner regardless of filesystem ordering.
    let first = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    fs::write(first, serde_json::to_vec(&dead).unwrap()).unwrap();
    let report = fx.run(&["worktree-archive", "--root", path.to_str().unwrap()]);
    assert!(report.status.success(), "{report:?}");
    let rows: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(rows["worktrees"][0]["reason"], "held", "{rows}");
}

#[cfg(target_os = "macos")]
fn physical_offset(path: &Path) -> i64 {
    use std::os::fd::AsRawFd;
    let file = fs::File::open(path).unwrap();
    file.sync_all().unwrap();
    let mut at: libc::log2phys = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS, &mut at) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    at.l2p_devoffset
}

#[cfg(target_os = "macos")]
#[test]
fn shares_unchanged_files_but_never_a_siblings_local_changes() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    let repo = fx.repo();
    fs::create_dir(repo.join("art")).unwrap();
    for name in ["same", "edited", "older", "tool"] {
        fs::write(repo.join("art").join(name), name.repeat(20_000)).unwrap();
    }
    fs::set_permissions(repo.join("art/tool"), PermissionsExt::from_mode(0o755)).unwrap();
    fs::write(repo.join("large/data.bin"), "large".repeat(20_000)).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "art"]);
    let base = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    fs::write(repo.join("art/older"), "newer".repeat(20_000)).unwrap();
    git(&repo, &["commit", "-qam", "newer art"]);
    fs::write(repo.join("art/edited"), "local".repeat(20_000)).unwrap();
    fs::write(repo.join("untracked"), "private".repeat(20_000)).unwrap();

    let started = SystemTime::now();
    let path = success(fx.run(&[
        "worktree-new",
        repo.to_str().unwrap(),
        "shared",
        "--base",
        &base,
    ]));

    assert_eq!(git(&path, &["status", "--porcelain"]), "");
    for name in ["same", "edited", "older", "tool"] {
        let text = fs::read_to_string(path.join("art").join(name)).unwrap();
        assert!(text == name.repeat(20_000), "{name} must match the commit");
    }
    assert!(!path.join("untracked").exists());
    assert!(!path.join("large/data.bin").exists(), "sparse exclusion");
    let same = path.join("art/same");
    assert_eq!(
        physical_offset(&same),
        physical_offset(&repo.join("art/same"))
    );
    assert!(fs::metadata(&same).unwrap().modified().unwrap() >= started);
    fs::write(&same, "mine").unwrap();
    assert!(fs::read_to_string(repo.join("art/same")).unwrap() == "same".repeat(20_000));
}

#[test]
fn worktree_new_lease_uses_the_canonical_hash_name() {
    let fx = Fixture::new();
    let repo = fx.repo();
    let wt = success(fx.run(&["worktree-new", repo.to_str().unwrap(), "lease-name"]));
    let real = fs::canonicalize(&wt).unwrap();
    let mut hasher = Sha256::new();
    hasher.update(real.as_os_str().as_encoded_bytes());
    let expected = format!("{}.json", &format!("{:x}", hasher.finalize())[..16]);
    let leases = fx.0.join("state/worktree_leases");
    let names: Vec<String> = fs::read_dir(&leases)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.contains(&expected),
        "expected canonical lease {expected}, got {names:?}"
    );
    assert!(
        names.iter().all(|n| !n.starts_with("native-")),
        "legacy native- lease name recurred: {names:?}"
    );
}
