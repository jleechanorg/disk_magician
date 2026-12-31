use serde_json::{json, Value};
use std::{env, fs, path::{Path, PathBuf}, process::Command, time::{SystemTime, UNIX_EPOCH}};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const LFS: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = env::temp_dir().join(format!("diskm-asset-test-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn init(dir: &Path) {
    fs::create_dir(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "Fixture"]);
    git(dir, &["config", "user.email", "fixture@example.invalid"]);
}
fn pin(root: &Path, sha: &str) -> PathBuf {
    let path = root.join(sha);
    fs::create_dir(&path).unwrap();
    fs::write(path.join(".verified"), format!("{sha}\n")).unwrap();
    fs::write(path.join("layout.json"), "{}").unwrap();
    path
}
fn cli(args: &[&Path], op: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_diskm")).arg(op).args(args).output().unwrap()
}
fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() }

#[test]
fn report_keeps_locks_links_standalone_worktree_ci_rollback_open_and_keep() {
    let f = Fixture::new();
    let cache = f.0.join("cache");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("setup.lock"), "").unwrap();
    for sha in [A, B, C, D, E] { pin(&cache, sha); }
    let game = f.0.join("game");
    init(&game);
    fs::write(game.join("worldai-assets.lock"), format!("{A}\n")).unwrap();
    git(&game, &["add", "worldai-assets.lock"]);
    git(&game, &["commit", "-qm", "root"]);
    let wt = f.0.join("worktree");
    git(&game, &["worktree", "add", "-qb", "fixture", wt.to_str().unwrap()]);
    fs::write(wt.join("worldai-assets.lock"), format!("{B}\n")).unwrap();
    // Disconnected checkout still has a pin, despite both links being missing.
    let disconnected = f.0.join("disconnected");
    fs::create_dir(&disconnected).unwrap();
    fs::write(disconnected.join("worldai-assets.lock"), format!("{C}\n")).unwrap();
    let links = game.join(".assets");
    fs::create_dir(&links).unwrap();
    std::os::unix::fs::symlink(cache.join(D), links.join(D)).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{D}"), game.join(".worldai-assets")).unwrap();
    let evidence = f.0.join("checks.json");
    fs::write(&evidence, json!({
        "schema":"asset-consumer-evidence/v1", "checked_at_unix_seconds": now(),
        "ci":{"complete":true,"pins":[D]},
        "rollback":{"complete":true,"pins":[E]},
        "open_use":{"complete":true,"pins":[E]}
    }).to_string()).unwrap();
    let holds = f.0.join("evidence-holds.json");
    fs::write(&holds, json!({cache.join(E).to_str().unwrap():"manual:fixture"}).to_string()).unwrap();
    let out = cli(&[&cache,&game,&evidence,&holds,&f.0], "asset-cache-report");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let versions = value["versions"].as_array().unwrap();
    for sha in [A,B,C,D,E] {
        let row = versions.iter().find(|r| r["pin"] == sha).expect("every version");
        assert_eq!(row["live_release_allowed"], false);
        assert!(!row["references"].as_array().unwrap().is_empty(), "unprotected {sha}");
    }
    let row = versions.iter().find(|r| r["pin"] == C).unwrap();
    assert!(row["references"].as_array().unwrap().iter().any(|r| r["kind"] == "lock" && r["source"].as_str().unwrap().contains("disconnected")));
    assert_eq!(value["incomplete"], true, "missing links must be reported");
    assert!(versions.iter().find(|r| r["pin"] == E).unwrap()["reasons"].as_array().unwrap().iter().any(|r| r == "keep"));
}

#[test]
fn exact_git_and_lfs_restore_requires_all_payloads_and_paths() {
    let f = Fixture::new();
    let repo = f.0.join("repo");
    init(&repo);
    fs::write(repo.join("layout.json"), "{}").unwrap();
    fs::write(repo.join("paint.png"), format!("version https://git-lfs.github.com/spec/v1\noid sha256:{LFS}\nsize 3\n")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "asset fixture"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let cache = f.0.join("cache");
    fs::create_dir(&cache).unwrap();
    let source = pin(&cache, &sha);
    fs::write(source.join("paint.png"), b"abc").unwrap();
    let git_dir = repo.join(".git");
    let lfs = git_dir.join("lfs/objects").join(&LFS[..2]).join(&LFS[2..4]).join(LFS);
    fs::create_dir_all(lfs.parent().unwrap()).unwrap();
    fs::write(&lfs, b"abc").unwrap();
    let run = |name: &str| {
        let dest = f.0.join(name);
        fs::create_dir(&dest).unwrap();
        let out = cli(&[&cache,Path::new(&sha),&git_dir,&dest], "asset-cache-restore-check");
        (dest,out)
    };
    let (dest, out) = run("restore");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(dest.join("paint.png")).unwrap(), b"abc");
    let proof: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(proof["verified"], true);
    assert_eq!(proof["pin"], sha);
    assert_eq!(proof["files"].as_array().unwrap().len(), 2);
    fs::remove_file(&lfs).unwrap();
    assert!(!run("missing").1.status.success());
    fs::write(&lfs, b"bad").unwrap();
    assert!(!run("corrupt").1.status.success());
    fs::write(&lfs, b"abc").unwrap();
    fs::write(source.join("unexpected"), "extra").unwrap();
    assert!(!run("extra").1.status.success());
}
