use serde_json::Value;
use std::fs::{self, File};
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

fn fixture(name: &str) -> PathBuf {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"));
    let dir = base.join(format!("inventory-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn scan(args: &[&Path], ok: bool) -> Vec<Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .arg("inventory")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.success(), ok, "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

#[test]
fn distinguishes_clone_and_worktree_without_refreshing_data_age() {
    let root = fixture("git");
    let repo = root.join("innocent name");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join(".git/log"), "fresh").unwrap();
    File::create(repo.join("source"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(100000))
        .unwrap();
    fs::create_dir(root.join("linked")).unwrap();
    fs::write(root.join("linked/.git"), "gitdir: outside").unwrap();
    let rows = scan(&[&root], true);
    let clone = rows
        .iter()
        .find(|r| r["git_marker"] == "repository_directory")
        .unwrap();
    assert_eq!(clone["newest_data_mtime_unix_seconds"], 100000);
    assert!(
        clone["newest_git_admin_mtime_unix_seconds"]
            .as_i64()
            .unwrap()
            > 100000
    );
    assert!(rows.iter().any(|r| r["git_marker"] == "worktree_file"));
}

#[test]
fn error_does_not_hide_other_roots_or_follow_links() {
    let root = fixture("links");
    let file = root.join("odd");
    fs::write(&file, vec![1; 8192]).unwrap();
    fs::hard_link(&file, root.join("second")).unwrap();
    symlink(&root, root.join("cycle")).unwrap();
    let rows = scan(&[Path::new("--files"), &root.join("missing"), &root], false);
    assert_eq!(rows[0]["kind"], "error");
    assert_eq!(rows.iter().filter(|r| r["kind"] == "symlink").count(), 1);
    let bytes: u64 = rows
        .iter()
        .filter(|r| r["kind"] == "file")
        .map(|r| r["allocated_bytes"].as_u64().unwrap())
        .sum();
    assert_eq!(bytes, fs::metadata(file).unwrap().blocks() * 512);
    assert_eq!(rows.last().unwrap()["incomplete"], false);
}

#[test]
fn large_sparse_file_at_threshold_and_small_explicit_root() {
    let root = fixture("sparse");
    File::create(root.join("large"))
        .unwrap()
        .set_len(100 * 1024 * 1024)
        .unwrap();
    fs::write(root.join("small"), "x").unwrap();
    let rows = scan(&[&root], true);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["apparent_bytes"], 100 * 1024 * 1024);
    assert_eq!(scan(&[&root.join("small")], true)[0]["kind"], "file");
}

#[test]
fn nested_rename_is_visible_separately_from_old_file_contents() {
    let root = fixture("rename");
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    let old = UNIX_EPOCH + Duration::from_secs(100000);
    let file = nested.join("before");
    File::create(&file).unwrap().set_modified(old).unwrap();
    File::open(&root).unwrap().set_modified(old).unwrap();
    fs::rename(file, nested.join("after")).unwrap();
    let rows = scan(&[&root], true);
    let unit = rows.last().unwrap();
    assert_eq!(unit["newest_data_mtime_unix_seconds"], 100000);
    assert_eq!(unit["mtime_unix_seconds"], 100000);
    assert!(
        unit["newest_directory_mtime_unix_seconds"]
            .as_i64()
            .unwrap()
            > 100000
    );
}
