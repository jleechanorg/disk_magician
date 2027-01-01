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
    fn drop(&mut self) {
        // Test-local sealed directories need owner-write before removal; never follow links.
        use std::os::unix::fs::PermissionsExt;
        fn unseal(path:&Path) {
            if fs::symlink_metadata(path).is_ok_and(|m|m.is_dir()&&!m.file_type().is_symlink()) {
                let _=fs::set_permissions(path,fs::Permissions::from_mode(0o755));
                if let Ok(entries)=fs::read_dir(path) {for e in entries.flatten(){unseal(&e.path());}}
            }
        }
        unseal(&self.0);let _ = fs::remove_dir_all(&self.0);
    }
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

fn loose_object(repo:&Path,oid:&str)->PathBuf {
    repo.join(".git/objects").join(&oid[..2]).join(&oid[2..])
}

#[test]
fn restore_rejects_corrupt_commit_and_tree_objects_at_expected_oid() {
    for kind in ["commit","root_tree","nested_tree"] {
        let f=Fixture::new();
        let repo=f.0.join("repo");init(&repo);
        fs::write(repo.join("layout.json"),"{}").unwrap();
        fs::create_dir(repo.join("art")).unwrap();
        fs::write(repo.join("art/paint.png"),"old").unwrap();
        git(&repo,&["add","."]);git(&repo,&["commit","-qm","original"]);
        let sha=git(&repo,&["rev-parse","HEAD"]);
        let selector=match kind {"commit"=>"HEAD","root_tree"=>"HEAD^{tree}",_=>"HEAD:art"};
        let original=git(&repo,&["rev-parse",selector]);
        // The genuine nested tree must first restore successfully; corrupting
        // an otherwise unsupported/rejected fixture would prove nothing.
        let cache=f.0.join("cache");fs::create_dir(&cache).unwrap();
        let source=pin(&cache,&sha);fs::create_dir(source.join("art")).unwrap();
        fs::write(source.join("art/paint.png"),"old").unwrap();
        let good=f.0.join("good");fs::create_dir(&good).unwrap();
        let out=cli(&[&cache,Path::new(&sha),&repo.join(".git"),&good],"asset-cache-restore-check");
        assert!(out.status.success(),"{kind}: genuine nested tree rejected: {}",String::from_utf8_lossy(&out.stderr));
        assert_eq!(fs::read(good.join("art/paint.png")).unwrap(),b"old");
        fs::write(repo.join("art/paint.png"),"new").unwrap();
        git(&repo,&["add","."]);git(&repo,&["commit","-qm","alternate"]);
        let alternate=git(&repo,&["rev-parse",selector]);
        assert_ne!(original,alternate);
        // Substitute valid alternate compressed bytes under the expected OID.
        // An object lookup by name alone does not prove the object's contents.
        let bad=loose_object(&repo,&original);
        fs::set_permissions(&bad,std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        fs::copy(loose_object(&repo,&alternate),&bad).unwrap();
        fs::write(source.join("art/paint.png"),"new").unwrap();
        let dest=f.0.join("restore");fs::create_dir(&dest).unwrap();
        let out=cli(&[&cache,Path::new(&sha),&repo.join(".git"),&dest],"asset-cache-restore-check");
        assert!(!out.status.success(),"{kind}: corrupt Git object accepted: {}",String::from_utf8_lossy(&out.stdout));
        assert!(out.stdout.is_empty(),"{kind}: must not emit proof");
    }
}

#[test]
fn restore_rejects_corrupt_lfs_pointer_git_blob_even_with_matching_payload() {
    let f=Fixture::new();
    let repo=f.0.join("repo");init(&repo);
    fs::write(repo.join("layout.json"),"{}").unwrap();
    fs::write(repo.join("paint.png"),format!("version https://git-lfs.github.com/spec/v1\noid sha256:{LFS}\nsize 3\n")).unwrap();
    git(&repo,&["add","."]);git(&repo,&["commit","-qm","original"]);
    let sha=git(&repo,&["rev-parse","HEAD"]);
    let pointer_oid=git(&repo,&["rev-parse","HEAD:paint.png"]);
    let alternate=f.0.join("alternate-payload");fs::write(&alternate,b"xyz").unwrap();
    let out=Command::new("git").arg("-C").arg(&repo).args(["lfs","pointer"])
        .arg(format!("--file={}",alternate.display())).output().unwrap();
    assert!(out.status.success(),"{}",String::from_utf8_lossy(&out.stderr));
    let alt_pointer=String::from_utf8(out.stdout).unwrap();
    let alternate_lfs=alt_pointer.lines().nth(1).unwrap().strip_prefix("oid sha256:").unwrap();
    assert_ne!(alternate_lfs,LFS);
    fs::write(repo.join("paint.png"),&alt_pointer).unwrap();
    let alternate_oid=git(&repo,&["hash-object","-w","--no-filters","paint.png"]);
    let bad=loose_object(&repo,&pointer_oid);
    fs::set_permissions(&bad,std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    fs::copy(loose_object(&repo,&alternate_oid),&bad).unwrap();
    let cache=f.0.join("cache");fs::create_dir(&cache).unwrap();
    let source=pin(&cache,&sha);fs::write(source.join("paint.png"),b"xyz").unwrap();
    let git_dir=repo.join(".git");
    let lfs=git_dir.join("lfs/objects").join(&alternate_lfs[..2]).join(&alternate_lfs[2..4]).join(alternate_lfs);
    fs::create_dir_all(lfs.parent().unwrap()).unwrap();fs::write(&lfs,b"xyz").unwrap();
    let dest=f.0.join("restore");fs::create_dir(&dest).unwrap();
    let out=cli(&[&cache,Path::new(&sha),&git_dir,&dest],"asset-cache-restore-check");
    assert!(!out.status.success(),"corrupt LFS pointer accepted: {}",String::from_utf8_lossy(&out.stdout));
    assert!(out.stdout.is_empty(),"must not emit a recovery proof");
}

#[cfg(target_os="linux")]
#[test]
fn cli_recheck_composes_exact_lfs_restore_fresh_pins_and_idempotent_absence() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    fn seal_version(path:&Path) {
        let old=SystemTime::now()-Duration::from_secs(5*60*60);
        for entry in fs::read_dir(path).unwrap() {
            let p=entry.unwrap().path();
            fs::File::open(&p).unwrap().set_times(fs::FileTimes::new().set_modified(old)).unwrap();
            fs::set_permissions(p,fs::Permissions::from_mode(0o444)).unwrap();
        }
        fs::set_permissions(path,fs::Permissions::from_mode(0o555)).unwrap();
    }
    fn consumer_evidence(pins:&[&str])->String {
        json!({"schema":"asset-consumer-evidence/v1","checked_at_unix_seconds":now(),
            "ci":{"complete":true,"pins":pins},"rollback":{"complete":true,"pins":[]},"open_use":{"complete":true,"pins":[]}}).to_string()
    }
    let f=Fixture::new();
    let game=f.0.join("game");init(&game);
    let cache=game.join(".git/worldai-assets");fs::create_dir(&cache).unwrap();
    fs::write(cache.join("setup.lock"),"").unwrap();
    let live=pin(&cache,A);seal_version(&live);
    fs::write(game.join("worldai-assets.lock"),format!("{A}\n")).unwrap();
    fs::create_dir(game.join(".assets")).unwrap();
    std::os::unix::fs::symlink(&live,game.join(".assets").join(A)).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{A}"),game.join(".worldai-assets")).unwrap();
    git(&game,&["add","worldai-assets.lock",".worldai-assets"]);git(&game,&["commit","-qm","fixture"]);
    git(&game,&["update-ref","refs/remotes/origin/main","HEAD"]);
    let repo=f.0.join("repo");init(&repo);
    fs::write(repo.join("layout.json"),"{}").unwrap();
    fs::write(repo.join("paint.png"),format!("version https://git-lfs.github.com/spec/v1\noid sha256:{LFS}\nsize 3\n")).unwrap();
    git(&repo,&["add","."]);git(&repo,&["commit","-qm","assets"]);
    let sha=git(&repo,&["rev-parse","HEAD"]);
    let git_dir=repo.join(".git");
    let lfs=git_dir.join("lfs/objects").join(&LFS[..2]).join(&LFS[2..4]).join(LFS);
    fs::create_dir_all(lfs.parent().unwrap()).unwrap();fs::write(&lfs,b"abc").unwrap();
    let source=pin(&cache,&sha);fs::write(source.join("paint.png"),b"abc").unwrap();seal_version(&source);
    for suffix in [".index",".lfs"] {fs::write(cache.join(format!("{sha}{suffix}")),b"keep sidecar").unwrap();}
    let holds=f.0.join("holds.json");fs::write(&holds,"{}").unwrap();
    let evidence=f.0.join("consumers.json");fs::write(&evidence,consumer_evidence(&[])).unwrap();
    let prior=f.0.join("prior.json");
    let report=cli(&[&cache,&game,&evidence,&holds,&f.0],"asset-cache-report");
    assert!(report.status.success(),"{}",String::from_utf8_lossy(&report.stdout));
    let before:Value=serde_json::from_slice(&report.stdout).unwrap();
    let row=before["versions"].as_array().unwrap().iter().find(|r|r["pin"]==sha).unwrap();
    assert_eq!(row["decision"],"candidate_needs_recovery","{row}");
    fs::write(&prior,report.stdout).unwrap();

    // External test-only Git wrapper introduces a CI pin while LFS restore is
    // executing, strictly after the first report. The real Git still runs.
    let wrapper_dir=f.0.join("fixture-bin");fs::create_dir(&wrapper_dir).unwrap();
    let wrapper=wrapper_dir.join("git");
    let real_git=env::split_paths(&env::var_os("PATH").unwrap()).map(|p|p.join("git"))
        .find(|p|p.is_absolute()&&p.is_file()).unwrap();
    fs::write(&wrapper,r#"#!/bin/sh
set -eu
if [ "${3-}" = lfs ] && [ "${4-}" = pointer ]; then
    cp "$FIXTURE_LATE" "$FIXTURE_EVIDENCE.tmp"
    mv "$FIXTURE_EVIDENCE.tmp" "$FIXTURE_EVIDENCE"
fi
exec "$FIXTURE_GIT" "$@"
"#).unwrap();
    fs::set_permissions(&wrapper,fs::Permissions::from_mode(0o700)).unwrap();
    let late=f.0.join("late.json");fs::write(&late,consumer_evidence(&[&sha])).unwrap();
    let path=env::join_paths(std::iter::once(wrapper_dir).chain(env::split_paths(&env::var_os("PATH").unwrap()))).unwrap();
    let dest=f.0.join("restore-late");fs::create_dir(&dest).unwrap();
    let late_args:[&Path;9]=[&cache,&game,&evidence,&holds,&prior,Path::new(&sha),&git_dir,&dest,&f.0];
    let late_output=Command::new(env!("CARGO_BIN_EXE_diskm")).arg("asset-cache-recheck")
        .args(late_args)
        .env("PATH",path).env("FIXTURE_GIT",real_git).env("FIXTURE_LATE",&late).env("FIXTURE_EVIDENCE",&evidence)
        .output().unwrap();
    assert!(!late_output.status.success(),"late pin should block composed CLI recheck");
    let value:Value=serde_json::from_slice(&late_output.stdout).unwrap();
    assert_eq!(value["fixture_decision"],"hold_consumer_age_shared_or_setup","{value}");
    assert_eq!(value["restore_proof"]["verified"],true,"must reach actual restore before rejection");
    assert_eq!(fs::read(dest.join("paint.png")).unwrap(),b"abc");
    assert!(value["fresh_report"]["versions"].as_array().unwrap().iter().find(|r|r["pin"]==sha).unwrap()["references"].as_array().unwrap().iter().any(|r|r["kind"]=="ci"));
    assert!(source.exists());

    fs::write(&evidence,consumer_evidence(&[])).unwrap();
    let dest=f.0.join("restore-positive");fs::create_dir(&dest).unwrap();
    let args:[&Path;9]=[&cache,&game,&evidence,&holds,&prior,Path::new(&sha),&git_dir,&dest,&f.0];
    let out=cli(&args,"asset-cache-recheck");
    assert!(out.status.success(),"stdout={} stderr={}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
    let value:Value=serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["fixture_decision"],"restored_fixture_candidate");
    assert_eq!(value["archive_receipt_verified"],false);
    assert_eq!(value["live_release_allowed"],false);
    assert_eq!(value["restore_proof"]["verified"],true);
    assert_eq!(value["restore_proof"]["durable_private_remote_verified"],false);
    assert!(value["restore_proof"]["files"].as_array().unwrap().iter().any(|r|r["path"]=="paint.png"&&r["lfs_sha256"]==LFS));
    assert_eq!(fs::read(dest.join("layout.json")).unwrap(),b"{}");
    assert_eq!(fs::read(dest.join("paint.png")).unwrap(),b"abc");
    assert!(source.exists(),"CLI is read-only with respect to live store");

    // Only the generated fixture is moved by the test (not CLI). Linux needs
    // temporary owner-write for the directory's changed parent; reseal afterward.
    let archived=f.0.join("archived-version");
    let bytes=fs::read(source.join("paint.png")).unwrap();
    fs::set_permissions(&source,fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&source,&archived).unwrap();
    fs::set_permissions(&archived,fs::Permissions::from_mode(0o555)).unwrap();
    let repeated=cli(&args,"asset-cache-recheck");
    assert!(repeated.status.success(),"{}",String::from_utf8_lossy(&repeated.stderr));
    let value:Value=serde_json::from_slice(&repeated.stdout).unwrap();
    assert_eq!(value["fixture_decision"],"already_absent");
    assert_eq!(value["archive_receipt_verified"],false);
    assert!(value["restore_proof"].is_null(),"absence does not establish archived recovery");
    assert_eq!(value["live_release_allowed"],false);
    assert_eq!(fs::read(archived.join("paint.png")).unwrap(),bytes);
    assert!(!source.exists());
    for suffix in [".index",".lfs"] {assert_eq!(fs::read(cache.join(format!("{sha}{suffix}"))).unwrap(),b"keep sidecar");}
    assert!(live.is_dir()&&git_dir.is_dir()&&lfs.is_file());
    // Unseal only generated fixture directories before Fixture's cleanup.
    fs::set_permissions(&archived,fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&live,fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(target_os="linux")]
#[test]
fn report_holds_committed_pin_when_checkout_has_no_working_asset_markers() {
    use std::{os::unix::fs::PermissionsExt, time::Duration};
    let f = Fixture::new();
    let game = f.0.join("game"); init(&game);
    let cache = game.join(".git/worldai-assets"); fs::create_dir(&cache).unwrap();
    fs::write(cache.join("setup.lock"), "").unwrap();
    let live = pin(&cache, A);
    let historical = pin(&cache, B);
    // B is an otherwise eligible, old, sealed candidate.
    let old = SystemTime::now() - Duration::from_secs(5 * 60 * 60);
    for entry in fs::read_dir(&historical).unwrap() {
        let path = entry.unwrap().path();
        fs::File::open(&path).unwrap().set_times(fs::FileTimes::new().set_modified(old)).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
    }
    fs::set_permissions(&historical, fs::Permissions::from_mode(0o555)).unwrap();
    for suffix in [".index", ".lfs"] { fs::write(cache.join(format!("{B}{suffix}")), "").unwrap(); }
    fs::write(game.join("worldai-assets.lock"), format!("{A}\n")).unwrap();
    fs::create_dir(game.join(".assets")).unwrap();
    std::os::unix::fs::symlink(&live, game.join(".assets").join(A)).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{A}"), game.join(".worldai-assets")).unwrap();
    git(&game, &["add", "worldai-assets.lock", ".worldai-assets"]);
    git(&game, &["commit", "-qm", "main"]);
    git(&game, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    // An ordinary, unrelated Git checkout must not become a Battler consumer.
    let unrelated = f.0.join("unrelated"); init(&unrelated);
    fs::write(unrelated.join("README"), "ordinary repo").unwrap();
    git(&unrelated, &["add", "README"]); git(&unrelated, &["commit", "-qm", "unrelated"]);
    let evidence = f.0.join("consumers.json");
    fs::write(&evidence, json!({"schema":"asset-consumer-evidence/v1","checked_at_unix_seconds":now(),
        "ci":{"complete":true,"pins":[]},"rollback":{"complete":true,"pins":[]},"open_use":{"complete":true,"pins":[]}}).to_string()).unwrap();
    let holds = f.0.join("holds.json"); fs::write(&holds, "{}").unwrap();
    let report = || cli(&[&cache, &game, &evidence, &holds, &f.0], "asset-cache-report");
    let before = report();
    assert!(before.status.success(), "{}", String::from_utf8_lossy(&before.stdout));
    let before: Value = serde_json::from_slice(&before.stdout).unwrap();
    assert_eq!(before["incomplete"], false);
    let row = before["versions"].as_array().unwrap().iter().find(|r| r["pin"] == B).unwrap();
    assert_eq!(row["decision"], "candidate_needs_recovery", "{row}");

    // Standalone clone with committed pin, but no working lock or link layers.
    let standalone = f.0.join("standalone"); init(&standalone);
    fs::write(standalone.join("worldai-assets.lock"), format!("{B}\n")).unwrap();
    git(&standalone, &["add", "worldai-assets.lock"]);
    git(&standalone, &["commit", "-qm", "pinned"]);
    git(&standalone, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    fs::remove_file(standalone.join("worldai-assets.lock")).unwrap();
    assert!(!standalone.join(".worldai-assets").exists());
    assert!(!standalone.join(".assets").exists());
    let out = report();
    assert!(!out.status.success(), "missing working layers in committed Battler checkout were ignored");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["incomplete"], true);
    assert!(value["discovered_checkouts"].as_array().unwrap().iter().any(|p| p == standalone.to_str().unwrap()));
    let row = value["versions"].as_array().unwrap().iter().find(|r| r["pin"] == B).unwrap();
    assert_eq!(row["decision"], "hold");
    assert!(row["references"].as_array().unwrap().iter().any(|r| r["kind"] == "checked_out_commit"
        && r["source"].as_str().unwrap().contains("standalone")), "{row}");
    assert!(row["reasons"].as_array().unwrap().iter().any(|r| r == "incomplete_scan"));
}
