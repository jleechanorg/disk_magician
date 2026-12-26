use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File, FileTimes};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    base: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let purpose = format!(
            "git-temp-packs-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let parent = std::env::var_os("OUTPUT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let base = parent.join(purpose);
        fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let repo = base.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        fs::create_dir_all(repo.join(".git/objects/pack")).unwrap();
        Self { base, repo }
    }

    fn pack(&self) -> PathBuf {
        self.repo.join(".git/objects/pack")
    }

    fn temp_pack(&self, name: &str, bytes: &[u8], age: Duration) -> PathBuf {
        let path = self.pack().join(name);
        let mut file = File::create(&path).unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
        file.set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
        path
    }

    fn preview(&self) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
        isolate_git(&mut command)
            .env("DISK_MAGICIAN_DELETION_LOG", self.base.join("audit.log"))
            .args(["git-temp-packs", "--repo", self.repo.to_str().unwrap()])
            .output()
            .unwrap()
    }

    fn clean(&self, manifest: &Path) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
        isolate_git(&mut command)
            .env("DISK_MAGICIAN_DELETION_LOG", self.base.join("audit.log"))
            .args([
                "git-temp-packs",
                "--repo",
                self.repo.to_str().unwrap(),
                "--clean",
                "--backup-manifest",
                manifest.to_str().unwrap(),
            ])
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn isolate_git(command: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.as_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
}

fn git(repo: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    let output = isolate_git(&mut command)
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn digest(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "diskm failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn preview_reports_stale_temp_packs_only_and_leaves_repository_unchanged() {
    let fixture = Fixture::new();
    let stale = fixture.temp_pack(
        "tmp_pack_AbC123",
        b"PACK\0\0\0\x02stale payload",
        Duration::from_secs(48 * 3600),
    );
    let fresh = fixture.temp_pack(
        "tmp_pack_Fresh1",
        b"PACK\0\0\0\x02fresh payload",
        Duration::from_secs(60),
    );
    let malformed = fixture.temp_pack(
        "tmp_pack_bad-name",
        b"PACK\0\0\0\x02malformed name",
        Duration::from_secs(48 * 3600),
    );
    let ordinary = fixture.temp_pack(
        "pack-0123456789abcdef.pack",
        b"PACK\0\0\0\x02real pack",
        Duration::from_secs(48 * 3600),
    );
    let report = json(&fixture.preview());
    let entries = report["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["path"], stale.to_str().unwrap());
    assert_eq!(entries[0]["sha256"], digest(&stale));
    assert!(fresh.exists() && malformed.exists() && ordinary.exists());
    assert!(git_output(&fixture.repo, &["count-objects", "-v"]).contains("garbage:"));
}

#[test]
fn clean_requires_matching_backup_manifest_and_logs_the_removal() {
    let fixture = Fixture::new();
    let stale = fixture.temp_pack(
        "tmp_pack_AbC123",
        b"PACK\0\0\0\x02backup required",
        Duration::from_secs(48 * 3600),
    );
    let sha = digest(&stale);
    let manifest = fixture.base.join("backup-manifest.json");
    fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({"tmp_pack_AbC123": sha})).unwrap(),
    )
    .unwrap();
    let deleted = json(&fixture.clean(&manifest));
    assert!(!stale.exists());
    assert_eq!(deleted["entries"][0]["outcome"]["result"], "removed");
    assert_eq!(deleted["entries"][0]["sha256"], sha);
    assert!(fs::read_to_string(fixture.base.join("audit.log"))
        .unwrap()
        .contains("\tremove\t"));
    assert!(git_output(&fixture.repo, &["count-objects", "-v"]).contains("garbage: 0"));
}

#[test]
fn incorrect_backup_digest_fails_without_removing_pack() {
    let fixture = Fixture::new();
    let stale = fixture.temp_pack(
        "tmp_pack_AbC123",
        b"PACK\0\0\0\x02mismatch",
        Duration::from_secs(48 * 3600),
    );
    let manifest = fixture.base.join("backup-manifest.json");
    fs::write(&manifest, br#"{"tmp_pack_AbC123":"0000000000000000000000000000000000000000000000000000000000000000"}"#).unwrap();
    let result = fixture.clean(&manifest);
    assert!(!result.status.success());
    assert!(stale.exists());
}

#[test]
fn symlink_and_hardlink_candidates_are_not_reported_or_removed() {
    let fixture = Fixture::new();
    let target = fixture.temp_pack(
        "ordinary.data",
        b"PACK\0\0\0\x02linked",
        Duration::from_secs(48 * 3600),
    );
    let symlink = fixture.pack().join("tmp_pack_Symb01");
    std::os::unix::fs::symlink(&target, &symlink).unwrap();
    let hardlink = fixture.pack().join("tmp_pack_Hardl1");
    fs::hard_link(&target, &hardlink).unwrap();
    let report = json(&fixture.preview());
    assert_eq!(report["entries"].as_array().unwrap().len(), 0);
    assert!(symlink.exists() && hardlink.exists() && target.exists());
    assert_eq!(fs::symlink_metadata(&target).unwrap().nlink(), 2);
}

#[test]
fn fresh_named_pack_is_preserved() {
    let fixture = Fixture::new();
    let fresh = fixture.temp_pack(
        "tmp_pack_Fresh1",
        b"PACK\0\0\0\x02fresh",
        Duration::from_secs(60),
    );
    assert!(json(&fixture.preview())["entries"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(fresh.exists());
}

#[test]
fn open_temp_pack_is_preserved() {
    let fixture = Fixture::new();
    let open = fixture.temp_pack(
        "tmp_pack_Open12",
        b"PACK\0\0\0\x02open handle",
        Duration::from_secs(48 * 3600),
    );
    let handle = File::open(&open).unwrap();
    assert!(json(&fixture.preview())["entries"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        handle.metadata().unwrap().len(),
        fs::metadata(open).unwrap().len()
    );
}

fn git_output(repo: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    let output = isolate_git(&mut command)
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout).unwrap()
}
