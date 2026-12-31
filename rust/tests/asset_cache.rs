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
    fs::write(&holds, json!({(cache.join(E).to_str().unwrap()):"manual:fixture"}).to_string()).unwrap();
    let out = cli(&[&cache,&game,&evidence,&holds,&f.0], "asset-cache-report");
    assert!(!out.status.success(), "partial scan must be nonzero");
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

#[test]
fn restore_ignores_replace_refs_and_never_fetches_missing_promisor_object() {
    let f=Fixture::new();
    let repo=f.0.join("repo");init(&repo);
    fs::write(repo.join("layout.json"),"{}").unwrap();
    git(&repo,&["add","."]);git(&repo,&["commit","-qm","original"]);
    let sha=git(&repo,&["rev-parse","HEAD"]);
    let blob=git(&repo,&["rev-parse","HEAD:layout.json"]);
    fs::write(repo.join("layout.json"),"{\"alternate\":true}").unwrap();
    git(&repo,&["add","."]);git(&repo,&["commit","-qm","alternate"]);
    let replacement=git(&repo,&["rev-parse","HEAD"]);
    git(&repo,&["replace",&sha,&replacement]);
    let cache=f.0.join("cache");fs::create_dir(&cache).unwrap();
    pin(&cache,&sha);
    let dest=f.0.join("restore");fs::create_dir(&dest).unwrap();
    let git_dir=repo.join(".git");
    let out=cli(&[&cache,Path::new(&sha),&git_dir,&dest],"asset-cache-restore-check");
    assert!(out.status.success(),"{}",String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(dest.join("layout.json")).unwrap(),b"{}");
    git(&repo,&["replace","-d",&sha]);
    // A local fixture-only promisor remote can provide the missing blob; proof must
    // refuse to contact it or hydrate the Git object store.
    let remote=f.0.join("promisor");
    git(&repo,&["clone","-q","--bare",repo.to_str().unwrap(),remote.to_str().unwrap()]);
    git(&repo,&["config","extensions.partialClone","origin"]);
    git(&repo,&["config","remote.origin.promisor","true"]);
    git(&repo,&["config","remote.origin.url",remote.to_str().unwrap()]);
    let object=git_dir.join("objects").join(&blob[..2]).join(&blob[2..]);
    fs::remove_file(&object).unwrap();
    let missing=f.0.join("missing");fs::create_dir(&missing).unwrap();
    assert!(!cli(&[&cache,Path::new(&sha),&git_dir,&missing],"asset-cache-restore-check").status.success());
    assert!(!object.exists(),"missing blob must not be hydrated");
    assert_eq!(fs::read_dir(&missing).unwrap().count(),0);
}

#[test]
fn restore_rejects_destination_overlapping_effective_lfs_storage_even_without_lfs_files() {
    let f=Fixture::new();
    let repo=f.0.join("repo");init(&repo);
    fs::write(repo.join("layout.json"),"{}").unwrap();
    git(&repo,&["add","."]);git(&repo,&["commit","-qm","fixture"]);
    let sha=git(&repo,&["rev-parse","HEAD"]);
    let cache=f.0.join("cache");fs::create_dir(&cache).unwrap();pin(&cache,&sha);
    let git_dir=repo.join(".git");
    let dest=f.0.join("destination");fs::create_dir(&dest).unwrap();
    std::os::unix::fs::symlink(&dest,git_dir.join("lfs")).unwrap();
    assert!(!cli(&[&cache,Path::new(&sha),&git_dir,&dest],"asset-cache-restore-check").status.success());
    assert_eq!(fs::read_dir(&dest).unwrap().count(),0);
    fs::remove_file(git_dir.join("lfs")).unwrap();
    git(&repo,&["config","lfs.storage",dest.to_str().unwrap()]);
    assert!(!cli(&[&cache,Path::new(&sha),&git_dir,&dest],"asset-cache-restore-check").status.success());
    assert_eq!(fs::read_dir(&dest).unwrap().count(),0);
    git(&repo,&["config","--unset","lfs.storage"]);
    assert!(!cli(&[&cache,Path::new(&sha),&git_dir,&dest,&dest],"asset-cache-restore-check").status.success());
    assert_eq!(fs::read_dir(&dest).unwrap().count(),0);
}

#[test]
fn cli_recheck_rejects_narrowed_root_with_newly_pinned_consumer(){
    let f=Fixture::new();
    let game=f.0.join("game");init(&game);
    let cache=game.join(".git/worldai-assets");fs::create_dir(&cache).unwrap();
    fs::write(cache.join("setup.lock"),"").unwrap();
    for sha in [A,B]{pin(&cache,sha);}
    fs::write(game.join("worldai-assets.lock"),format!("{A}\n")).unwrap();
    fs::create_dir(game.join(".assets")).unwrap();
    std::os::unix::fs::symlink(cache.join(A),game.join(".assets").join(A)).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{A}"),game.join(".worldai-assets")).unwrap();
    git(&game,&["add","worldai-assets.lock",".worldai-assets"]);git(&game,&["commit","-qm","fixture"]);
    git(&game,&["update-ref","refs/remotes/origin/main","HEAD"]);
    let evidence=f.0.join("consumers.json");
    fs::write(&evidence,json!({"schema":"asset-consumer-evidence/v1","checked_at_unix_seconds":now(),
        "ci":{"complete":true,"pins":[]},"rollback":{"complete":true,"pins":[]},"open_use":{"complete":true,"pins":[]}}).to_string()).unwrap();
    let holds=f.0.join("holds.json");fs::write(&holds,"{}").unwrap();
    let prior=f.0.join("prior.json");
    let report=cli(&[&cache,&game,&evidence,&holds,&f.0],"asset-cache-report");
    assert!(report.status.success(),"{}",String::from_utf8_lossy(&report.stdout));
    fs::write(&prior,report.stdout).unwrap();
    let extra=f.0.join("new-consumer");fs::create_dir(&extra).unwrap();
    fs::write(extra.join("worldai-assets.lock"),format!("{B}\n")).unwrap();
    fs::create_dir(extra.join(".assets")).unwrap();
    std::os::unix::fs::symlink(cache.join(B),extra.join(".assets").join(B)).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{B}"),extra.join(".worldai-assets")).unwrap();
    let dest=f.0.join("restore");fs::create_dir(&dest).unwrap();
    let result=cli(&[&cache,&game,&evidence,&holds,&prior,Path::new(B),&game.join(".git"),&dest,&game],"asset-cache-recheck");
    assert!(!result.status.success());
    let value:Value=serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["fixture_decision"],"hold_coverage_changed");
    assert_eq!(fs::read_dir(&dest).unwrap().count(),0);
}
