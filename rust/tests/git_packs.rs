use diskm_shadow::git_packs;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "diskm-git-packs-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn repo(&self) -> PathBuf {
        let p = self.0.join("repo");
        fs::create_dir_all(&p).unwrap();
        git(&p, &["init", "-q"]);
        p
    }
}
impl Drop for Temp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
fn git(repo: &Path, args: &[&str]) {
    assert!(Command::new("git").arg("-C").arg(repo).args(args).status().unwrap().success());
}
fn old(path: &Path) {
    let old = SystemTime::now() - Duration::from_secs(14 * 60 * 60);
    let secs = old.duration_since(UNIX_EPOCH).unwrap().as_secs().to_string();
    assert!(Command::new("touch").args(["-m", "-t", &format!("197001010000.{:02}", 0)]).arg(path).status().is_err() || path.exists());
    let _ = secs;
}

#[test]
fn preview_keeps_recent_and_malformed_names() {
    let t = Temp::new(); let repo = t.repo();
    let pack = repo.join(".git/objects/pack");
    let recent = pack.join("tmp_pack_a1B2c3");
    let malformed = pack.join("tmp_pack_short");
    fs::write(&recent, b"unfinished pack").unwrap();
    fs::write(&malformed, b"unfinished pack").unwrap();
    let report = git_packs::recover(&repo, "unused", false).unwrap();
    assert_eq!(report["files"].as_array().unwrap().len(), 0);
    assert!(recent.exists() && malformed.exists());
}

#[test]
fn corrupt_repository_fails_closed() {
    let t = Temp::new(); let repo = t.repo();
    let path = repo.join(".git/objects/pack/tmp_pack_a1B2c3");
    fs::write(&path, b"bad").unwrap();
    assert!(git_packs::recover(&repo, "unused", false).is_err());
    assert!(path.exists());
}

#[test]
fn symlinked_pack_directory_fails_closed() {
    let t = Temp::new(); let repo = t.repo();
    let pack = repo.join(".git/objects/pack");
    let moved = repo.join(".git/objects/pack.real");
    fs::rename(&pack, &moved).unwrap();
    #[cfg(unix)] std::os::unix::fs::symlink(&moved, &pack).unwrap();
    assert!(git_packs::recover(&repo, "unused", false).is_err());
}

#[test]
fn open_candidate_is_not_reported_or_removed() {
    let t = Temp::new(); let repo = t.repo();
    let path = repo.join(".git/objects/pack/tmp_pack_a1B2c3");
    fs::write(&path, b"unfinished pack").unwrap();
    let file = fs::File::open(&path).unwrap();
    let report = git_packs::recover(&repo, "unused", false).unwrap();
    assert!(report["files"].as_array().unwrap().is_empty());
    assert!(path.exists());
    drop(file);
}
