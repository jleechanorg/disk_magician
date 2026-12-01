//! Hourly expired Scratch sweep. Fixtures use the real clock: files are made,
//! two seconds pass, and the cutoff is one second ago, so every fixture is
//! stale by both mtime and ctime until a test touches it.
use diskm_shadow::scratch_expired::{
    apply, independent, lease_protects, observe, open_paths_any_with, plan, run_capture, sweep,
    Intent, Plan, Report, Run,
};
use diskm_shadow::scratch_lease::{BundleKind, OwnerProcessState};
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn open_paths_with(path: &Path, lsof: &Path) -> std::io::Result<bool> {
    open_paths_any_with(&[path], lsof)
}

struct Fx {
    root: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("diskm-expired-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Fx { root }
    }
    fn device(&self) -> u64 {
        fs::symlink_metadata(&self.root).unwrap().dev()
    }
    fn file(&self, relative: &str) -> PathBuf {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"x").unwrap();
        path
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn now_ns() -> i64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    t.as_secs() as i64 * 1_000_000_000 + i64::from(t.subsec_nanos())
}

/// Two seconds pass; the returned cutoff is one second ago.
fn age() -> i64 {
    std::thread::sleep(Duration::from_secs(2));
    now_ns() - 1_000_000_000
}

fn far() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

#[test]
fn newest_includes_directory_activity() {
    let fx = Fx::new("dir-activity");
    fx.file("u/sub/old");
    let cutoff = age();
    assert!(observe(&fx.root.join("u"), fx.device(), far(), 0).newest < cutoff);
    fs::write(fx.root.join("u/sub/tmp"), b"y").unwrap();
    fs::remove_file(fx.root.join("u/sub/tmp")).unwrap();
    assert!(observe(&fx.root.join("u"), fx.device(), far(), 0).newest > cutoff);
}

#[test]
fn descendant_ctime_counts() {
    let fx = Fx::new("ctime");
    let file = fx.file("u/sub/old");
    let cutoff = age();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(observe(&fx.root.join("u"), fx.device(), far(), 0).newest > cutoff);
}

#[test]
fn unit_root_ctime_ignored() {
    let fx = Fx::new("root-ctime");
    fx.file("u/old");
    let cutoff = age();
    fs::rename(fx.root.join("u"), fx.root.join("renamed")).unwrap();
    let seen = observe(&fx.root.join("renamed"), fx.device(), far(), 0);
    assert!(seen.complete && seen.newest < cutoff);
}

#[test]
fn git_contents_are_not_activity() {
    let fx = Fx::new("git-activity");
    fx.file("u/src/main.rs");
    fx.file("u/.git/index");
    let cutoff = age();
    fs::write(fx.root.join("u/.git/index"), b"fresh").unwrap();
    fs::write(fx.root.join("u/.git/lock"), b"fresh").unwrap();
    let seen = observe(&fx.root.join("u"), fx.device(), far(), 0);
    assert!(seen.complete && seen.newest < cutoff);
    assert_eq!(seen.repos, vec![fx.root.join("u/.git")]);
}

#[test]
fn unreadable_subtree_is_incomplete() {
    let fx = Fx::new("unreadable");
    fx.file("u/locked/f");
    let locked = fx.root.join("u/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let seen = observe(&fx.root.join("u"), fx.device(), far(), 0);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!seen.complete && !seen.gaps.is_empty());
}

#[test]
fn cross_device_entry_is_incomplete() {
    let fx = Fx::new("cross-device");
    fx.file("u/f");
    let seen = observe(&fx.root.join("u"), fx.device() + 1, far(), 0);
    assert!(!seen.complete);
}

#[test]
fn non_utf8_name_is_incomplete() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fx::new("non-utf8");
    fs::create_dir_all(fx.root.join("u")).unwrap();
    let odd = fx
        .root
        .join("u")
        .join(std::ffi::OsStr::from_bytes(b"bad\xff"));
    if fs::write(odd, b"x").is_err() {
        return; // the filesystem refuses non-UTF-8 names (APFS)
    }
    assert!(!observe(&fx.root.join("u"), fx.device(), far(), 0).complete);
}

#[test]
fn deadline_marks_incomplete() {
    let fx = Fx::new("deadline");
    fx.file("u/f");
    assert!(!observe(&fx.root.join("u"), fx.device(), Instant::now(), 0).complete);
}

// ---- planning ----

fn run_for(fx: &Fx, cutoff: i64) -> Run {
    std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    let mut run = Run::new(&fx.root, fx.device(), cutoff);
    run.deadline = far();
    run.holds = fx.root.parent().unwrap().join(format!(
        "{}-holds.json",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    run.hooks.lease = Box::new(|_, _, _| None);
    run
}

fn planned(fx: &Fx, cutoff: i64) -> Plan {
    plan(&run_for(fx, cutoff)).unwrap()
}

fn kept<'a>(plan: &'a Plan, path: &Path) -> Option<&'a str> {
    plan.kept
        .iter()
        .find(|(kept, _)| kept == path)
        .map(|(_, reason)| reason.as_str())
}

#[test]
fn stale_folder_is_one_removal() {
    let fx = Fx::new("one-removal");
    fx.file("a/deep/f");
    let cutoff = age();
    assert_eq!(planned(&fx, cutoff).removals, vec![fx.root.join("a")]);
}

#[test]
fn fresh_file_does_not_shelter_stale_sibling_folder() {
    let fx = Fx::new("siblings");
    fx.file("old/f");
    let cutoff = age();
    fx.file("fresh/f");
    let plan = planned(&fx, cutoff);
    assert_eq!(plan.removals, vec![fx.root.join("old")]);
    assert_eq!(kept(&plan, &fx.root.join("fresh")), Some("kept:fresh"));
}

#[test]
fn held_descendant_keeps_whole_candidate_and_no_child_is_removed() {
    let fx = Fx::new("held-descendant");
    fx.file("task/keep/e");
    fx.file("task/scratch/f");
    fx.file("task/notes");
    let cutoff = age();
    let run = run_for(&fx, cutoff);
    let holds = serde_json::json!({ fx.root.join("task/keep").to_str().unwrap(): "pr" });
    fs::write(&run.holds, holds.to_string()).unwrap();
    let plan = plan(&run).unwrap();
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert!(kept(&plan, &fx.root.join("task"))
        .unwrap()
        .starts_with("kept:protected-descendant:pr-evidence"));
    assert!(plan
        .kept
        .iter()
        .all(|(path, _)| path.parent() == Some(&fx.root)));
    fs::remove_file(&run.holds).unwrap();
}

#[test]
fn a_repo_style_evidence_directory_does_not_protect_a_stale_candidate() {
    let fx = Fx::new("repo-style-evidence");
    fx.file("wt/docs/evidence/e");
    fx.file("wt/mvp_site/evidence/e");
    fx.file("tmp/wt2/docs/evidence/e");
    fx.file("evidence/top/e");
    let cutoff = age();
    let plan = planned(&fx, cutoff);
    let mut removals = plan.removals.clone();
    removals.sort();
    assert_eq!(removals, vec![fx.root.join("tmp/wt2"), fx.root.join("wt")]);
    assert_eq!(
        kept(&plan, &fx.root.join("evidence")),
        Some("kept:protected-subtree:evidence")
    );
}

#[test]
fn evidence_holds_inside_and_containing_block_ancestors() {
    let fx = Fx::new("holds");
    fx.file("h1/inner/f");
    fx.file("h1/other/f");
    fx.file("h2/f");
    let cutoff = age();
    let run = run_for(&fx, cutoff);
    let holds = serde_json::json!({
        fx.root.join("h1/inner").to_str().unwrap(): "pr 1",
        fx.root.join("h2").to_str().unwrap(): "pr 2",
    });
    fs::write(&run.holds, holds.to_string()).unwrap();
    let plan = plan(&run).unwrap();
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert!(kept(&plan, &fx.root.join("h2"))
        .unwrap()
        .starts_with("kept:protected-subtree"));
    assert!(kept(&plan, &fx.root.join("h1"))
        .unwrap()
        .starts_with("kept:protected-descendant"));
    fs::remove_file(&run.holds).unwrap();
}

#[test]
fn hidden_first_component_not_candidate_but_descendants_are_ordinary() {
    let fx = Fx::new("hidden");
    fx.file(".diskm-ballast/f");
    fx.file("x/.venv/lib/f");
    let cutoff = age();
    assert_eq!(planned(&fx, cutoff).removals, vec![fx.root.join("x")]);
}

#[test]
fn runs_descend_to_run_level_and_leases_protect() {
    let fx = Fx::new("runs");
    fx.file("runs/2026-11-22/repo/done/f");
    fx.file("runs/2026-11-22/repo/live/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.hooks.lease = Box::new(|_, path, _| {
        path.ends_with("live")
            .then_some("kept:live-or-unknown-owner")
    });
    let plan = plan(&run).unwrap();
    assert_eq!(
        plan.removals,
        vec![fx.root.join("runs/2026-11-22/repo/done")]
    );
    assert!(kept(&plan, &fx.root.join("runs/2026-11-22/repo/live"))
        .unwrap()
        .starts_with("kept:protected-subtree"));
}

#[test]
fn lease_protection_by_kind_and_owner_state() {
    use BundleKind::{Build, Evidence, Scratch};
    use OwnerProcessState::{Exited, IdentityChanged, Live, Unavailable};
    for kind in [Scratch, Build] {
        assert!(lease_protects(&kind, &Live).is_some());
        assert!(lease_protects(&kind, &Unavailable).is_some());
        assert!(lease_protects(&kind, &Exited).is_none());
        assert!(lease_protects(&kind, &IdentityChanged).is_none());
    }
    for state in [Live, Unavailable, Exited, IdentityChanged] {
        assert!(lease_protects(&Evidence, &state).is_some());
    }
}

#[test]
fn stale_child_dir_beside_fresh_file_is_kept_with_its_parent() {
    let fx = Fx::new("child-dir");
    fx.file("a/old-dir/f");
    let cutoff = age();
    fx.file("a/fresh");
    let plan = planned(&fx, cutoff);
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert_eq!(kept(&plan, &fx.root.join("a")), Some("kept:fresh"));
    assert!(kept(&plan, &fx.root.join("a/old-dir")).is_none());
}

#[test]
fn fresh_candidate_kept_whole() {
    let fx = Fx::new("fresh-whole");
    fx.file("a/f");
    let cutoff = age();
    fx.file("b/f");
    let plan = planned(&fx, cutoff);
    assert_eq!(plan.removals, vec![fx.root.join("a")]);
    assert_eq!(kept(&plan, &fx.root.join("b")), Some("kept:fresh"));
}

#[test]
fn report_lists_are_capped_and_kept_paths_are_counted() {
    let mut report = Report::default();
    for index in 0..600 {
        report
            .removed
            .push((PathBuf::from(format!("/r/{index}")), 1));
    }
    report.kept.insert("kept:fresh".into(), 15_000);
    report
        .deferred
        .push((PathBuf::from("/d"), "deferred:changed".into()));
    let summary = report.summary();
    assert_eq!(summary["removed"].as_array().unwrap().len(), 500);
    assert_eq!(summary["truncated"]["removed"], 100);
    assert_eq!(summary["kept"]["kept:fresh"], 15_000);
    assert_eq!(summary["deferred"].as_array().unwrap().len(), 1);
    assert!(summary["truncated"]["deferred"].is_null() || summary["truncated"]["deferred"] == 0);
}

#[test]
fn symlink_is_a_link_candidate() {
    let fx = Fx::new("symlink");
    let target = fx.file("target-dir/f");
    std::os::unix::fs::symlink(target.parent().unwrap(), fx.root.join("link")).unwrap();
    let cutoff = age();
    let mut removals = planned(&fx, cutoff).removals;
    removals.sort();
    assert_eq!(
        removals,
        vec![fx.root.join("link"), fx.root.join("target-dir")]
    );
}

// ---- git protection ----

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn init(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    fs::write(path.join("f"), b"1").unwrap();
    git(path, &["add", "f"]);
    git(path, &["commit", "-qm", "one"]);
}

/// A bare repository outside the fixture root that stands in for a hosted
/// remote; the classifier and probe are injected so no network is needed.
fn hosted(fx: &Fx, repo: &Path) -> PathBuf {
    let bare = fx.root.parent().unwrap().join(format!(
        "{}-remote.git",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = fs::remove_dir_all(&bare);
    git(
        repo,
        &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
    );
    git(repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(repo, &["fetch", "-q", "origin"]);
    bare
}

#[allow(clippy::type_complexity)]
fn probe(bare: PathBuf) -> Box<dyn Fn(&Path, &str) -> std::io::Result<Vec<String>>> {
    Box::new(move |_, _| {
        let listing = git(
            &bare,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/heads",
                "refs/tags",
            ],
        );
        Ok(listing.lines().map(str::to_owned).collect())
    })
}

fn git_run(fx: &Fx, cutoff: i64, bare: Option<PathBuf>) -> Run {
    let mut run = run_for(fx, cutoff);
    if let Some(bare) = bare {
        run.hooks.independent = Box::new(|_, _| true);
        run.hooks.tips = probe(bare);
    }
    run
}

/// The reason the repository's folder is kept, or `None` when it is removed.
fn held(fx: &Fx, setup: impl FnOnce(&Path, &Fx) -> Option<PathBuf>) -> Option<String> {
    let unit = fx.root.join("u");
    let repo = unit.join("repo");
    init(&repo);
    let bare = setup(&repo, fx);
    let cutoff = age();
    let plan = plan(&git_run(fx, cutoff, bare)).unwrap();
    if plan.removals.contains(&unit) {
        return None;
    }
    plan.kept
        .iter()
        .find(|(path, _)| *path == unit)
        .map(|(_, reason)| reason.clone())
}

fn why(plan: &Plan, reason: &str) -> bool {
    plan.kept.iter().any(|(_, kept)| kept.ends_with(reason))
}

fn assert_unrecovered(reason: Option<String>) {
    assert_eq!(
        reason.as_deref(),
        Some("kept:protected-descendant:git-unrecovered-commits")
    );
}

#[test]
fn pushed_clean_repo_does_not_hold() {
    let fx = Fx::new("pushed");
    assert_eq!(held(&fx, |repo, fx| Some(hosted(fx, repo))), None);
    let _ = fs::remove_dir_all(fx.root.parent().unwrap().join(format!(
        "diskm-expired-pushed-{}-remote.git",
        std::process::id()
    )));
}

#[test]
fn uncommitted_edits_do_not_hold() {
    let fx = Fx::new("dirty");
    assert_eq!(
        held(&fx, |repo, fx| {
            let bare = hosted(fx, repo);
            fs::write(repo.join("f"), b"edited").unwrap();
            fs::write(repo.join("untracked"), b"u").unwrap();
            Some(bare)
        }),
        None
    );
}

#[test]
fn no_remote_with_commits_holds() {
    let fx = Fx::new("no-remote");
    assert_unrecovered(held(&fx, |_, _| None));
}

#[test]
fn unpushed_branch_commit_holds() {
    let fx = Fx::new("unpushed");
    assert_unrecovered(held(&fx, |repo, fx| {
        let bare = hosted(fx, repo);
        git(repo, &["checkout", "-qb", "work"]);
        fs::write(repo.join("g"), b"2").unwrap();
        git(repo, &["add", "g"]);
        git(repo, &["commit", "-qm", "two"]);
        Some(bare)
    }));
}

#[test]
fn detached_head_commit_holds() {
    let fx = Fx::new("detached");
    assert_unrecovered(held(&fx, |repo, fx| {
        let bare = hosted(fx, repo);
        git(repo, &["checkout", "-q", "--detach"]);
        fs::write(repo.join("g"), b"2").unwrap();
        git(repo, &["add", "g"]);
        git(repo, &["commit", "-qm", "two"]);
        Some(bare)
    }));
}

#[test]
fn tag_only_commit_holds() {
    let fx = Fx::new("tag-only");
    assert_unrecovered(held(&fx, |repo, fx| {
        let bare = hosted(fx, repo);
        fs::write(repo.join("g"), b"2").unwrap();
        git(repo, &["add", "g"]);
        git(repo, &["commit", "-qm", "two"]);
        git(repo, &["tag", "keep"]);
        git(repo, &["reset", "-q", "--hard", "HEAD~1"]);
        git(repo, &["reflog", "expire", "--expire=now", "--all"]);
        Some(bare)
    }));
}

#[test]
fn reflog_only_commit_holds() {
    let fx = Fx::new("reflog-only");
    assert_unrecovered(held(&fx, |repo, fx| {
        let bare = hosted(fx, repo);
        fs::write(repo.join("g"), b"2").unwrap();
        git(repo, &["add", "g"]);
        git(repo, &["commit", "-qm", "two"]);
        git(repo, &["reset", "-q", "--hard", "HEAD~1"]);
        Some(bare)
    }));
}

#[test]
fn stash_holds() {
    let fx = Fx::new("stash");
    assert_eq!(
        held(&fx, |repo, fx| {
            let bare = hosted(fx, repo);
            fs::write(repo.join("f"), b"stashed").unwrap();
            git(repo, &["stash", "-q"]);
            git(repo, &["reflog", "expire", "--expire=now", "--all"]);
            Some(bare)
        })
        .as_deref(),
        Some("kept:protected-descendant:git-stash")
    );
}

#[test]
fn stale_remote_tracking_ref_does_not_prove_recovery() {
    let fx = Fx::new("stale-tracking");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    hosted(&fx, &unit.join("repo"));
    // The cached origin/main contains the commit, but the live remote no
    // longer lists any branch.
    let cutoff = age();
    let mut run = git_run(&fx, cutoff, None);
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = Box::new(|_, _| Ok(Vec::new()));
    assert!(!plan(&run).unwrap().removals.contains(&unit));
}

#[test]
fn remote_probe_failure_holds() {
    let fx = Fx::new("probe-failure");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    hosted(&fx, &unit.join("repo"));
    let cutoff = age();
    let mut run = git_run(&fx, cutoff, None);
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = Box::new(|_, _| Err(std::io::Error::other("unreachable")));
    assert!(!plan(&run).unwrap().removals.contains(&unit));
}

#[test]
fn local_bare_remote_is_never_independent() {
    let fx = Fx::new("local-remote");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    hosted(&fx, &unit.join("repo"));
    let cutoff = age();
    // Default classifier: a local-path remote cannot prove recovery.
    let plan = plan(&run_for(&fx, cutoff)).unwrap();
    assert!(!plan.removals.contains(&unit));
    assert!(why(&plan, "git-unrecovered-commits"), "{:?}", plan.kept);
}

#[test]
fn insteadof_rewritten_to_a_file_url_is_not_independent() {
    let fx = Fx::new("insteadof");
    let unit = fx.root.join("u");
    let repo = unit.join("repo");
    init(&repo);
    let bare = hosted(&fx, &repo);
    git(
        &repo,
        &["remote", "set-url", "origin", "https://example.test/x.git"],
    );
    git(
        &repo,
        &[
            "config",
            &format!("url.file://{}.insteadOf", bare.display()),
            "https://example.test/x.git",
        ],
    );
    let cutoff = age();
    let plan = plan(&run_for(&fx, cutoff)).unwrap();
    assert!(!plan.removals.contains(&unit));
    assert!(why(&plan, "git-unrecovered-commits"), "{:?}", plan.kept);
}

#[test]
fn remote_classifier_rejects_loopback_private_and_local_forms() {
    let ssh = |_: &str, _: &str, host: &str| Some(host.to_owned());
    let dns = |host: &str| match host {
        "github.com" => Some(vec![IpAddr::from([140, 82, 112, 3])]),
        _ => None,
    };
    for url in [
        "https://localhost/x.git",
        "https://127.0.0.1/x.git",
        "https://[::1]/x.git",
        "https://10.1.2.3/x.git",
        "https://192.168.1.5:8443/x.git",
        "https://169.254.1.1/x.git",
        "https://100.64.0.9/x.git",
        "git://127.0.0.1/x.git",
        "ssh://git@127.0.0.1/x.git",
        "git@localhost:x.git",
        "/srv/git/x.git",
        "file:///srv/git/x.git",
        "../x.git",
        "https://gitbox/x.git",
        "https://nas.local/x.git",
    ] {
        assert!(!independent(url, &ssh, &dns), "{url}");
    }
    for url in [
        "https://github.com/a/b.git",
        "ssh://git@github.com:22/a/b.git",
        "git@github.com:a/b.git",
        "https://[2606:4700::1111]/x.git",
    ] {
        assert!(independent(url, &ssh, &dns), "{url}");
    }
}

#[test]
fn ssh_destination_is_resolved_with_the_actual_user_and_port() {
    let seen = std::cell::RefCell::new(Vec::new());
    let resolve = |user: &str, port: &str, host: &str| {
        seen.borrow_mut()
            .push((user.to_owned(), port.to_owned(), host.to_owned()));
        // A `Match user git` block maps only that user to loopback.
        Some(
            if user == "git" {
                "127.0.0.1"
            } else {
                "203.0.113.9"
            }
            .to_owned(),
        )
    };
    let dns = |_: &str| Some(vec![IpAddr::from([203, 0, 113, 9])]);
    assert!(!independent(
        "ssh://git@code.example.test:2222/a.git",
        &resolve,
        &dns
    ));
    assert!(independent(
        "ssh://deploy@code.example.test/a.git",
        &resolve,
        &dns
    ));
    assert_eq!(
        seen.borrow()[0],
        ("git".into(), "2222".into(), "code.example.test".into())
    );
    assert!(!independent(
        "ssh://h/x",
        &|_: &str, _: &str, _: &str| -> Option<String> { None },
        &dns
    ));
}

#[test]
fn linked_worktree_outside_the_candidate_holds() {
    let fx = Fx::new("linked");
    let main = fx
        .root
        .parent()
        .unwrap()
        .join(format!("diskm-expired-linked-{}-main", std::process::id()));
    let _ = fs::remove_dir_all(&main);
    init(&main);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            fx.root.join("u/wt").to_str().unwrap(),
        ],
    );
    let cutoff = age();
    let removals = planned(&fx, cutoff).removals;
    let _ = fs::remove_dir_all(&main);
    assert!(removals.is_empty());
}

#[test]
fn common_repo_with_external_worktree_holds() {
    let fx = Fx::new("common-external");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    let bare = hosted(&fx, &unit.join("repo"));
    let outside = fx.root.parent().unwrap().join(format!(
        "diskm-expired-common-external-{}-wt",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&outside);
    git(
        &unit.join("repo"),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            outside.to_str().unwrap(),
        ],
    );
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    let _ = fs::remove_dir_all(&outside);
    assert!(!plan.removals.contains(&unit));
    assert!(why(&plan, "git-external-worktree"), "{:?}", plan.kept);
}

#[test]
fn internal_linked_worktree_holds() {
    let fx = Fx::new("common-internal");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    let bare = hosted(&fx, &unit.join("repo"));
    git(
        &unit.join("repo"),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            unit.join("wt").to_str().unwrap(),
        ],
    );
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    // A linked worktree is held without exception, even beside its repository.
    assert!(!plan.removals.contains(&unit));
    assert!(why(&plan, "git-linked-worktree"), "{:?}", plan.kept);
}

#[test]
fn core_worktree_outside_the_candidate_holds() {
    let fx = Fx::new("core-worktree");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    let bare = hosted(&fx, &unit.join("repo"));
    let outside = fx.root.parent().unwrap().join(format!(
        "diskm-expired-core-worktree-{}-tree",
        std::process::id()
    ));
    fs::create_dir_all(&outside).unwrap();
    git(
        &unit.join("repo"),
        &["config", "core.worktree", outside.to_str().unwrap()],
    );
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    let _ = fs::remove_dir_all(&outside);
    assert!(!plan.removals.contains(&unit));
    assert!(why(&plan, "git-external-worktree"), "{:?}", plan.kept);
}

#[test]
fn separate_git_dir_with_external_tree_holds() {
    let fx = Fx::new("separate-git-dir");
    let unit = fx.root.join("u");
    fs::create_dir_all(&unit).unwrap();
    let outside = fx.root.parent().unwrap().join(format!(
        "diskm-expired-separate-{}-tree",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(&outside).unwrap();
    git(
        &outside,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            unit.join("gitdir").to_str().unwrap(),
        ],
    );
    fs::write(outside.join("f"), b"1").unwrap();
    git(&outside, &["add", "f"]);
    git(&outside, &["commit", "-qm", "one"]);
    let bare = hosted(&fx, &outside);
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    let _ = fs::remove_dir_all(&outside);
    assert!(!plan.removals.contains(&unit));
    assert!(why(&plan, "git-external-worktree"), "{:?}", plan.kept);
}

#[test]
fn alternates_dependent_repo_in_the_root_holds() {
    let fx = Fx::new("alternates");
    let lender = fx.root.join("lender/repo");
    init(&lender);
    let bare = hosted(&fx, &lender);
    let borrower = fx.root.join("borrower/repo");
    git(
        &fx.root,
        &[
            "clone",
            "-q",
            "--shared",
            lender.to_str().unwrap(),
            borrower.to_str().unwrap(),
        ],
    );
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    assert!(!plan.removals.contains(&fx.root.join("lender")));
}

#[test]
fn bare_repo_with_unpushed_commits_holds() {
    let fx = Fx::new("bare");
    let src = fx
        .root
        .parent()
        .unwrap()
        .join(format!("diskm-expired-bare-{}-src", std::process::id()));
    let _ = fs::remove_dir_all(&src);
    init(&src);
    git(
        &fx.root,
        &[
            "clone",
            "-q",
            "--bare",
            src.to_str().unwrap(),
            fx.root.join("u/mirror.git").to_str().unwrap(),
        ],
    );
    let cutoff = age();
    let removals = planned(&fx, cutoff).removals;
    let _ = fs::remove_dir_all(&src);
    assert!(removals.is_empty());
}

#[test]
fn nested_repo_at_depth_holds() {
    let fx = Fx::new("nested");
    init(&fx.root.join("u/a/b/c/repo"));
    fx.file("u/other/f");
    let cutoff = age();
    assert!(planned(&fx, cutoff).removals.is_empty());
}

#[test]
fn corrupt_git_dir_holds() {
    let fx = Fx::new("corrupt");
    fx.file("u/repo/.git/garbage");
    let cutoff = age();
    assert!(planned(&fx, cutoff).removals.is_empty());
}

#[test]
fn protected_repo_keeps_its_whole_candidate() {
    let fx = Fx::new("opaque");
    init(&fx.root.join("task/repo"));
    fx.file("task/repo/src/old");
    fx.file("task/scratch/f");
    let cutoff = age();
    let plan = planned(&fx, cutoff);
    assert!(plan.removals.is_empty());
    assert!(kept(&plan, &fx.root.join("task"))
        .unwrap()
        .starts_with("kept:protected-descendant"));
}

// ---- transaction, recovery and command line ----

fn log_of(fx: &Fx) -> PathBuf {
    fx.root.parent().unwrap().join(format!(
        "{}-deletions.log",
        fx.root.file_name().unwrap().to_str().unwrap()
    ))
}

fn clean_run(fx: &Fx, cutoff: i64) -> Run {
    let mut run = run_for(fx, cutoff);
    run.clean = true;
    run.log = log_of(fx);
    run.hooks.open = Box::new(|_| Ok(false));
    run
}

fn rows(fx: &Fx) -> Vec<String> {
    fs::read_to_string(log_of(fx))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    child.id()
}

/// A stage left by process `pid`, holding `original` in `state`.
fn stage(fx: &Fx, pid: u32, state: &str, original: &str, with_item: bool) -> (PathBuf, String) {
    let nonce = format!("{pid}-{}", now_ns());
    let dir = fx.root.join(".diskm-expired");
    let item = dir.join(&nonce).join("item");
    let original_path = fx.root.join(original);
    if with_item {
        fs::create_dir_all(&item).unwrap();
        fs::write(item.join("f"), b"x").unwrap();
    } else {
        fs::create_dir_all(dir.join(&nonce)).unwrap();
    }
    let info = fs::symlink_metadata(if with_item { &item } else { &fx.root }).unwrap();
    let intent = Intent {
        state: state.into(),
        original: original.into(),
        device: info.dev(),
        inode: info.ino(),
        newest: i64::MAX,
        bytes: 1024,
        row: format!(
            "2026-11-22T00:00:00Z\tdiskm-expired\tremove\t1\t{}\t{nonce}\n",
            original_path.display()
        ),
    };
    fs::write(
        dir.join(format!("{nonce}.intent")),
        serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();
    (item, nonce)
}

#[test]
fn dry_run_removes_nothing_and_lists_interrupted_stages() {
    let fx = Fx::new("dry-run");
    fx.file("a/f");
    let (item, nonce) = stage(&fx, dead_pid(), "staged", "gone", true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.clean = false;
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && item.exists());
    assert_eq!(report.would_remove, vec![fx.root.join("a")]);
    assert_eq!(report.interrupted, vec![nonce]);
    assert!(rows(&fx).is_empty());
}

#[test]
fn dry_run_lists_only_candidates_with_a_successful_open_file_check() {
    let fx = Fx::new("dry-run-open-check");
    fx.file("open/f");
    fx.file("free/f");
    fx.file("unknown/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.hooks.open = Box::new(
        |paths| match paths[0].file_name().and_then(|name| name.to_str()) {
            Some("open") => Ok(true),
            Some("unknown") => Err(std::io::Error::other("probe unavailable")),
            _ => Ok(false),
        },
    );

    let report = sweep(&run).unwrap();

    assert_eq!(report.would_remove, vec![fx.root.join("free")]);
    assert_eq!(
        report.deferred,
        vec![
            (fx.root.join("open"), "deferred:open-file".into()),
            (
                fx.root.join("unknown"),
                "deferred:probe-error:probe unavailable".into()
            )
        ]
    );
    assert!(!report.complete());
    assert!(fx.root.join("open/f").exists() && fx.root.join("free/f").exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn clean_removes_a_stale_folder_and_logs_one_row() {
    let fx = Fx::new("clean");
    fx.file("a/deep/f");
    fx.file("fresh-later/f");
    let cutoff = age();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!fx.root.join("a").exists());
    assert_eq!(report.removed.len(), 2);
    let rows = rows(&fx);
    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains("\tdiskm-expired\tremove\t"));
    assert!(rows
        .iter()
        .any(|row| row.contains(fx.root.join("a").to_str().unwrap())));
    // The stage and intent are gone once the receipt is durable.
    assert_eq!(
        fs::read_dir(fx.root.join(".diskm-expired"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn read_only_tree_is_removed() {
    let fx = Fx::new("read-only");
    let file = fx.file("a/ro/f");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(file.parent().unwrap(), fs::Permissions::from_mode(0o500)).unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!fx.root.join("a").exists());
}

#[test]
fn symlink_is_unlinked_and_its_target_preserved() {
    let fx = Fx::new("symlink-clean");
    let outside = Fx::new("symlink-target");
    let target = outside.file("keep/f");
    std::os::unix::fs::symlink(target.parent().unwrap(), fx.root.join("link")).unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(fs::symlink_metadata(fx.root.join("link")).is_err());
    assert!(target.exists());
}

#[test]
fn candidate_with_a_protected_descendant_is_untouched_by_clean() {
    let fx = Fx::new("parent-stays");
    fx.file("task/evidence/e");
    fx.file("task/scratch/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let holds = serde_json::json!({ fx.root.join("task/evidence").to_str().unwrap(): "pr" });
    fs::write(&run.holds, holds.to_string()).unwrap();
    sweep(&run).unwrap();
    fs::remove_file(&run.holds).unwrap();
    assert!(fx.root.join("task/evidence/e").exists());
    assert!(fx.root.join("task/scratch/f").exists());
}

#[test]
fn incomplete_unit_and_ancestors_are_never_removed() {
    let fx = Fx::new("incomplete");
    fx.file("u/locked/f");
    fx.file("u/ok/f");
    let locked = fx.root.join("u/locked");
    let cutoff = age();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let report = sweep(&clean_run(&fx, cutoff));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    report.unwrap();
    assert!(fx.root.join("u").is_dir() && locked.is_dir());
    assert!(fx.root.join("u/ok").exists());
}

#[test]
fn deadline_stops_without_unverified_removal() {
    let fx = Fx::new("deadline-clean");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.deadline = Instant::now();
    let report = sweep(&run).unwrap();
    assert!(report.timed_out && !report.complete());
    assert!(fx.root.join("a/f").exists());
}

#[test]
fn probe_failure_restores() {
    let fx = Fx::new("probe-fail");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|_| Err(std::io::Error::other("lsof failed")));
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && report.removed.is_empty());
    assert!(rows(&fx).is_empty());
}

#[test]
fn staged_tree_with_fresh_content_restores() {
    let fx = Fx::new("fresh-staged");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.after_stage = Box::new(|_, item| fs::write(item.join("late"), b"new").unwrap());
    sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && fx.root.join("a/late").exists());
}

#[test]
fn hold_added_after_stage_restores() {
    let fx = Fx::new("hold-after-stage");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let (holds, original) = (run.holds.clone(), fx.root.join("a"));
    run.hooks.after_stage = Box::new(move |_, _| {
        fs::write(
            &holds,
            serde_json::json!({original.to_str().unwrap(): "pr"}).to_string(),
        )
        .unwrap();
    });
    sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(fx.root.join("a/f").exists());
}

#[test]
fn hold_added_between_plan_and_stage_keeps_the_candidate() {
    let fx = Fx::new("hold-before-stage");
    fx.file("a/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    fs::write(
        &run.holds,
        serde_json::json!({fx.root.join("a").to_str().unwrap(): "pr"}).to_string(),
    )
    .unwrap();
    let report = apply(&run, &planned).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(fx.root.join("a/f").exists());
    assert_eq!(report.deferred[0].1, "deferred:changed");
}

#[test]
fn content_changed_between_plan_and_stage_defers() {
    let fx = Fx::new("changed");
    fx.file("a/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    fs::write(fx.root.join("a/f"), b"new").unwrap();
    let report = apply(&run, &planned).unwrap();
    assert!(fx.root.join("a/f").exists());
    assert_eq!(report.deferred[0].1, "deferred:changed");
}

fn pushed_repo(fx: &Fx) -> (PathBuf, PathBuf) {
    let repo = fx.root.join("u/repo");
    init(&repo);
    (repo.clone(), hosted(fx, &repo))
}

#[test]
fn git_state_changed_between_plan_and_stage_defers() {
    let fx = Fx::new("git-changed");
    let (repo, bare) = pushed_repo(&fx);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = probe(bare);
    let planned = plan(&run).unwrap();
    assert!(planned.removals.contains(&fx.root.join("u")));
    // Only .git changes: identity and every watched timestamp stay as planned.
    git(&repo, &["checkout", "-qb", "late"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "late"]);
    let report = apply(&run, &planned).unwrap();
    assert!(repo.join("f").exists());
    assert_eq!(report.deferred[0].1, "deferred:changed");
}

#[test]
fn commit_created_after_revalidation_before_staged_check_restores() {
    let fx = Fx::new("git-staged");
    let (_, bare) = pushed_repo(&fx);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = probe(bare);
    run.hooks.after_stage = Box::new(|_, item| {
        let repo = item.join("repo");
        // Only .git changes: identity and every watched timestamp stay as is.
        git(&repo, &["checkout", "-qb", "late"]);
        git(&repo, &["commit", "--allow-empty", "-qm", "late"]);
    });
    let report = sweep(&run).unwrap();
    assert_eq!(
        report.deferred[0].1,
        "deferred:restored:git-unrecovered-commits"
    );
    assert!(fx.root.join("u/repo/f").exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn remote_branch_disappearing_between_probes_restores() {
    let fx = Fx::new("tips-vanish");
    let (_, bare) = pushed_repo(&fx);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let calls = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = calls.clone();
    let live = probe(bare);
    run.hooks.independent = Box::new(|_, _| true);
    // Planning and revalidation see the branch; the staged check does not.
    run.hooks.tips = Box::new(move |repo, name| {
        seen.set(seen.get() + 1);
        if seen.get() >= 3 {
            Ok(Vec::new())
        } else {
            live(repo, name)
        }
    });
    sweep(&run).unwrap();
    assert!(fx.root.join("u/repo/f").exists());
}

#[test]
fn crash_after_removal_replays_the_receipt_once() {
    let fx = Fx::new("crash-replay");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.crash = Box::new(|point| point == "removed");
    assert!(sweep(&run).is_err());
    assert!(!fx.root.join("a").exists() && rows(&fx).is_empty());
    let intents = || {
        fs::read_dir(fx.root.join(".diskm-expired"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".intent"))
            .count()
    };
    assert_eq!(intents(), 1);
    // The crashed process is gone; recovery in a later run reconciles it.
    let mut again = clean_run(&fx, cutoff);
    again.hooks.crash = Box::new(|_| false);
    let nonce_pid = std::process::id();
    let dir = fx.root.join(".diskm-expired");
    for entry in fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let renamed = name.replacen(&format!("{nonce_pid}-"), &format!("{}-", dead_pid()), 1);
        fs::rename(dir.join(&name), dir.join(renamed)).unwrap();
    }
    sweep(&again).unwrap();
    sweep(&again).unwrap();
    assert_eq!(rows(&fx).len(), 1);
    assert_eq!(intents(), 0);
}

#[test]
fn interrupted_staged_dead_pid_is_restored_not_deleted() {
    let fx = Fx::new("recover-staged");
    let (item, _) = stage(&fx, dead_pid(), "staged", "back", true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|_| Ok(false));
    sweep(&run).unwrap();
    assert!(fx.root.join("back/f").exists() && !item.exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn interrupted_deleting_dead_pid_is_finished_when_checks_pass() {
    let fx = Fx::new("recover-deleting");
    let (item, _) = stage(&fx, dead_pid(), "deleting", "gone", true);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!item.exists() && !fx.root.join("gone").exists());
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn deleting_stage_with_item_absent_reconciles_the_receipt_once() {
    let fx = Fx::new("recover-absent");
    let (_, nonce) = stage(&fx, dead_pid(), "deleting", "gone", false);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert_eq!(
        rows(&fx).iter().filter(|row| row.contains(&nonce)).count(),
        1
    );
}

#[test]
fn deleting_stage_with_a_new_hold_is_restored_then_kept() {
    let fx = Fx::new("recover-hold");
    let (item, _) = stage(&fx, dead_pid(), "deleting", "held", true);
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({fx.root.join("held").to_str().unwrap(): "pr"}).to_string(),
    )
    .unwrap();
    sweep(&run).unwrap();
    let restored = fx.root.join("held/f").exists();
    sweep(&run).unwrap();
    let _ = fs::remove_file(&run.holds);
    assert!(restored && fx.root.join("held/f").exists() && !item.exists());
}

#[test]
fn deleting_stage_with_an_unpushed_commit_is_restored() {
    let fx = Fx::new("recover-git");
    let (item, _) = stage(&fx, dead_pid(), "deleting", "repo-back", true);
    fs::remove_dir_all(&item).unwrap();
    init(&item);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(fx.root.join("repo-back/f").exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn restore_blocked_keeps_the_stage_and_intent() {
    let fx = Fx::new("restore-blocked");
    let (item, nonce) = stage(&fx, dead_pid(), "staged", "taken", true);
    let cutoff = age();
    fx.file("taken");
    let run = clean_run(&fx, cutoff);
    for _ in 0..2 {
        sweep(&run).unwrap();
        assert!(item.exists());
        assert!(fx
            .root
            .join(format!(".diskm-expired/{nonce}.intent"))
            .exists());
        assert!(fx.root.join("taken").exists());
    }
}

#[test]
fn live_pid_stage_is_untouched() {
    let fx = Fx::new("live-stage");
    let (item, _) = stage(&fx, std::process::id(), "deleting", "gone", true);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(item.exists());
}

#[test]
fn pressure_sweep_staging_is_never_read_or_removed() {
    let fx = Fx::new("coexist");
    let live = fx.file(&format!(".diskm-remove-{}-root-1/item", std::process::id()));
    let dead = fx.file(&format!(".diskm-remove-{}-root-2/item", dead_pid()));
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(live.exists() && dead.exists());
}

fn keep_alive(args: &str) -> std::process::Child {
    let child = Command::new("sh").args(["-c", args]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    child
}

#[test]
fn open_file_in_the_candidate_restores() {
    let fx = Fx::new("open-file");
    let file = fx.file("a/f");
    let mut child = keep_alive(&format!("exec 3< '{}'; sleep 30", file.display()));
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(diskm_shadow::scratch_expired::open_paths_any);
    let report = sweep(&run).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(file.exists() && report.removed.is_empty());
}

#[test]
fn process_working_directory_in_the_candidate_restores() {
    let fx = Fx::new("cwd");
    fx.file("a/f");
    let mut child = keep_alive(&format!("cd '{}' && sleep 30", fx.root.join("a").display()));
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(diskm_shadow::scratch_expired::open_paths_any);
    let report = sweep(&run).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(fx.root.join("a/f").exists() && report.removed.is_empty());
}

#[test]
fn expired_with_a_conflicting_option_is_a_usage_error() {
    let args = ["--max-candidates", "1"];
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(["scratch-sweep", "--expired"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{args:?}");
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("--expired works only"), "{message}");
}

#[test]
fn expired_without_a_registered_scratch_volume_is_a_usage_error() {
    let home = Fx::new("no-registry");
    if cfg!(target_os = "linux") {
        fs::create_dir_all(home.root.join("repo/config")).unwrap();
        fs::write(home.root.join("repo/config/config.json"), "{}").unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--min-hours",
            "1",
            "--deadline-ms",
            "5",
        ])
        .env("HOME", &home.root)
        .env("DISK_MAGICIAN_STATE_DIR", &home.root)
        .env("DISK_MAGICIAN_STATE_REPO", home.root.join("repo"))
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{message}");
    assert!(message.contains("Scratch"), "{message}");
}

// ---- review round: drain, gitfiles, leases, freshness, alternates, races ----

#[test]
fn run_capture_drains_a_listing_larger_than_the_pipe() {
    let mut command = Command::new("sh");
    command.args(["-c", "head -c 8000000 /dev/zero | tr '\\0' x"]);
    let (status, out, _) = run_capture(&mut command, None, Duration::from_secs(20)).unwrap();
    assert!(status.success());
    assert_eq!(out.len(), 8_000_000);
}

#[test]
fn run_capture_times_out_a_stuck_command() {
    let mut command = Command::new("sleep");
    command.arg("5");
    let error = run_capture(&mut command, None, Duration::from_millis(200)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn clean_with_the_real_open_file_probe_removes_a_stale_folder() {
    let fx = Fx::new("real-probe");
    fx.file("a/deep/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.clean = true;
    run.log = log_of(&fx);
    let report = sweep(&run).unwrap();
    assert!(!fx.root.join("a").exists(), "{:?}", report.deferred);
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn corrupt_gitfile_holds() {
    let fx = Fx::new("corrupt-gitfile");
    let unit = fx.root.join("u");
    fs::create_dir_all(unit.join("repo")).unwrap();
    for text in ["garbage", "gitdir:", ""] {
        fs::write(unit.join("repo/.git"), text).unwrap();
        assert!(planned_after_age(&fx).removals.is_empty(), "{text:?}");
    }
}

fn planned_after_age(fx: &Fx) -> Plan {
    std::thread::sleep(Duration::from_secs(2));
    plan(&run_for(fx, now_ns() - 1_000_000_000)).unwrap()
}

#[test]
fn unpublished_submodule_commit_holds() {
    let fx = Fx::new("submodule");
    let outside = fx.root.parent().unwrap();
    let source = outside.join(format!(
        "diskm-expired-submodule-{}-src",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&source);
    init(&source);
    let superproject = fx.root.join("u/super");
    init(&superproject);
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source.to_str().unwrap(),
            "sub",
        ],
    );
    git(&superproject, &["commit", "-qm", "add sub"]);
    let bare = hosted(&fx, &superproject);
    let sub = superproject.join("sub");
    git(&sub, &["commit", "--allow-empty", "-qm", "unpublished"]);
    let cutoff = age();
    let mut run = git_run(&fx, cutoff, Some(bare.clone()));
    let super_tips = probe(bare);
    // The superproject is fully pushed; the submodule's remote has nothing.
    run.hooks.tips = Box::new(move |dir, name| {
        if dir.to_string_lossy().contains("/modules/") {
            Ok(Vec::new())
        } else {
            super_tips(dir, name)
        }
    });
    let plan = plan(&run).unwrap();
    let _ = fs::remove_dir_all(&source);
    assert!(
        !plan.removals.contains(&fx.root.join("u")),
        "{:?}",
        plan.kept
    );
    assert!(why(&plan, "git-unrecovered-commits"), "{:?}", plan.kept);
}

fn lease_after_plan(reason: &'static str) -> impl Fn(&Path, &Path, &Path) -> Option<&'static str> {
    // Free while planning and revalidating; marked once the tree is staged.
    move |_, original, actual| (original != actual).then_some(reason)
}

#[test]
fn lease_taken_after_planning_restores_the_staged_run() {
    for reason in ["kept:evidence-run", "kept:live-or-unknown-owner"] {
        let fx = Fx::new("lease-staged");
        fx.file("runs/2026-11-22/repo/run1/f");
        let cutoff = age();
        let mut run = clean_run(&fx, cutoff);
        run.hooks.lease = Box::new(lease_after_plan(reason));
        let report = sweep(&run).unwrap();
        assert!(
            fx.root.join("runs/2026-11-22/repo/run1/f").exists(),
            "{reason}"
        );
        assert!(report.removed.is_empty() && rows(&fx).is_empty());
    }
}

#[test]
fn deleting_stage_recovery_rechecks_the_lease() {
    let fx = Fx::new("lease-recover");
    let original = "runs/2026-11-22/repo/run1";
    fs::create_dir_all(fx.root.join(original).parent().unwrap()).unwrap();
    let (item, _) = stage(&fx, dead_pid(), "deleting", original, true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.lease = Box::new(lease_after_plan("kept:live-or-unknown-owner"));
    sweep(&run).unwrap();
    assert!(fx.root.join(original).join("f").exists() && !item.exists());
    assert!(rows(&fx).is_empty());
}

fn set_newest(fx: &Fx, nonce: &str, newest: i64) {
    let path = fx.root.join(format!(".diskm-expired/{nonce}.intent"));
    let mut intent: Intent = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    intent.newest = newest;
    fs::write(path, serde_json::to_vec(&intent).unwrap()).unwrap();
}

#[test]
fn deleting_stage_with_a_file_written_during_downtime_is_restored() {
    let fx = Fx::new("recover-fresh-file");
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", "late", true);
    set_newest(&fx, &nonce, now_ns());
    std::thread::sleep(Duration::from_millis(50));
    fs::write(item.join("closed-new-file"), b"authored while down").unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(fx.root.join("late/closed-new-file").exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn deleting_stage_with_only_our_own_removals_is_finished() {
    let fx = Fx::new("recover-partial");
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", "half", true);
    fs::create_dir_all(item.join("gone")).unwrap();
    fs::write(item.join("gone/x"), b"x").unwrap();
    set_newest(&fx, &nonce, now_ns());
    std::thread::sleep(Duration::from_millis(50));
    // The interrupted removal had already deleted one entry: only directory
    // times moved.
    fs::remove_file(item.join("gone/x")).unwrap();
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!item.exists() && !fx.root.join("half").exists());
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn hidden_borrower_holds_the_lender() {
    let fx = Fx::new("hidden-borrower");
    let lender = fx.root.join("lender/repo");
    init(&lender);
    let bare = hosted(&fx, &lender);
    git(
        &fx.root,
        &[
            "clone",
            "-q",
            "--shared",
            lender.to_str().unwrap(),
            fx.root.join(".hid/repo").to_str().unwrap(),
        ],
    );
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    assert!(
        !plan.removals.contains(&fx.root.join("lender")),
        "{:?}",
        plan.kept
    );
    assert!(why(&plan, "git-alternates-dependent"), "{:?}", plan.kept);
}

#[test]
fn unreadable_alternates_file_holds_every_repository() {
    let fx = Fx::new("alternates-unreadable");
    let lender = fx.root.join("lender/repo");
    init(&lender);
    let bare = hosted(&fx, &lender);
    let borrower = fx.root.join("borrower/repo");
    git(
        &fx.root,
        &[
            "clone",
            "-q",
            "--shared",
            lender.to_str().unwrap(),
            borrower.to_str().unwrap(),
        ],
    );
    let alternates = borrower.join(".git/objects/info/alternates");
    let cutoff = age();
    fs::set_permissions(&alternates, fs::Permissions::from_mode(0o000)).unwrap();
    let plan = plan(&git_run(&fx, cutoff, Some(bare)));
    fs::set_permissions(&alternates, fs::Permissions::from_mode(0o600)).unwrap();
    let plan = plan.unwrap();
    assert!(
        !plan.removals.contains(&fx.root.join("lender")),
        "{:?}",
        plan.kept
    );
}

#[test]
fn borrower_created_after_planning_defers_the_lender() {
    let fx = Fx::new("alternates-late");
    let lender = fx.root.join("lender/repo");
    init(&lender);
    let bare = hosted(&fx, &lender);
    let borrower = fx.root.join("borrower/repo");
    init(&borrower);
    let cutoff = age();
    let mut run = git_run(&fx, cutoff, Some(bare));
    run.clean = true;
    run.log = log_of(&fx);
    run.hooks.open = Box::new(|_| Ok(false));
    let planned = plan(&run).unwrap();
    assert!(planned.removals.contains(&fx.root.join("lender")));
    fs::write(
        borrower.join(".git/objects/info/alternates"),
        format!("{}\n", lender.join(".git/objects").display()),
    )
    .unwrap();
    let report = apply(&run, &planned).unwrap();
    assert!(lender.join("f").exists());
    assert!(report
        .deferred
        .iter()
        .any(|(path, why)| path == &fx.root.join("lender") && why == "deferred:changed"));
}

#[test]
fn restore_never_overwrites_a_destination_created_during_the_restore() {
    let fx = Fx::new("restore-race");
    fx.file("a");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(|p| {
        if p.iter()
            .any(|p| p.to_string_lossy().contains(".diskm-expired"))
        {
            Err(std::io::Error::other("probe failed"))
        } else {
            Ok(false)
        }
    });
    let target = fx.root.join("a");
    run.hooks.crash = Box::new(move |point| {
        if point == "restore" {
            fs::write(&target, b"keep me").unwrap();
        }
        false
    });
    let report = sweep(&run).unwrap();
    assert_eq!(fs::read(fx.root.join("a")).unwrap(), b"keep me");
    assert!(report
        .deferred
        .iter()
        .any(|(_, why)| why == "deferred:restore-blocked"));
    let stages = fs::read_dir(fx.root.join(".diskm-expired"))
        .unwrap()
        .count();
    assert_eq!(stages, 2, "stage directory and intent are both kept");
}

#[test]
fn hostnames_are_classified_by_what_they_resolve_to() {
    let ssh = |_: &str, _: &str, host: &str| Some(host.to_owned());
    let dns = |host: &str| match host {
        "loop.example" => Some(vec![IpAddr::from([127, 0, 0, 1])]),
        "priv.example" => Some(vec![IpAddr::from([10, 2, 3, 4])]),
        "mixed.example" => Some(vec![
            IpAddr::from([8, 8, 8, 8]),
            IpAddr::from([10, 0, 0, 1]),
        ]),
        "pub.example" => Some(vec![IpAddr::from([8, 8, 8, 8])]),
        "empty.example" => Some(Vec::new()),
        _ => None,
    };
    for host in ["loop", "priv", "mixed", "empty", "unresolvable"] {
        assert!(
            !independent(&format!("https://{host}.example/x.git"), &ssh, &dns),
            "{host}"
        );
    }
    assert!(independent("https://pub.example/x.git", &ssh, &dns));
    assert!(independent("git@pub.example:x.git", &ssh, &dns));
}

#[test]
fn stash_reachable_from_a_pushed_remote_still_holds() {
    let fx = Fx::new("stash-pushed");
    let reason = held(&fx, |repo, fx| {
        let bare = hosted(fx, repo);
        fs::write(repo.join("f"), b"stashed").unwrap();
        git(repo, &["stash", "-q"]);
        git(
            repo,
            &["push", "-q", "origin", "refs/stash:refs/heads/stashed"],
        );
        Some(bare)
    });
    assert_eq!(
        reason.as_deref(),
        Some("kept:protected-descendant:git-stash")
    );
}

#[test]
fn hidden_entries_under_runs_are_not_candidates() {
    let fx = Fx::new("runs-hidden");
    fx.file("runs/2026-11-22/.DS_Store");
    fx.file("runs/2026-11-22/repo/done/f");
    let cutoff = age();
    assert_eq!(
        planned(&fx, cutoff).removals,
        vec![fx.root.join("runs/2026-11-22/repo/done")]
    );
}

// ---- round three: submodule stores, fresh scans, linked worktrees, deadline ----

fn lender_with_bare(fx: &Fx) -> (PathBuf, PathBuf) {
    let lender = fx.root.join("lender/repo");
    init(&lender);
    let bare = hosted(fx, &lender);
    (lender, bare)
}

fn borrow_from(borrower_git_store: &Path, lender: &Path) {
    let info = borrower_git_store.join("objects/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(
        info.join("alternates"),
        format!("{}\n", lender.join(".git/objects").display()),
    )
    .unwrap();
}

#[test]
fn submodule_borrower_elsewhere_holds_the_lender() {
    for checked_out in [true, false] {
        submodule_borrower_case(checked_out);
    }
}

/// With the submodule checked out its gitfile leads to the module store;
/// without it only `.git/modules` does.
fn submodule_borrower_case(checked_out: bool) {
    let fx = Fx::new(if checked_out {
        "sub-borrower-in"
    } else {
        "sub-borrower-out"
    });
    let (lender, bare) = lender_with_bare(&fx);
    let source = fx.root.parent().unwrap().join(format!(
        "diskm-expired-submodule-borrower-{}-src",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&source);
    init(&source);
    let superproject = fx.root.join("other/super");
    init(&superproject);
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source.to_str().unwrap(),
            "sub",
        ],
    );
    borrow_from(&superproject.join(".git/modules/sub"), &lender);
    if !checked_out {
        fs::remove_dir_all(superproject.join("sub")).unwrap();
    }
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    let _ = fs::remove_dir_all(&source);
    assert!(
        !plan.removals.contains(&fx.root.join("lender")),
        "{:?}",
        plan.kept
    );
    assert!(why(&plan, "git-alternates-dependent"), "{:?}", plan.kept);
}

fn lender_run(fx: &Fx, cutoff: i64, bare: PathBuf) -> Run {
    let mut run = git_run(fx, cutoff, Some(bare));
    run.clean = true;
    run.log = log_of(fx);
    run.hooks.open = Box::new(|_| Ok(false));
    run
}

#[test]
fn a_new_borrower_repository_created_after_planning_restores_the_lender() {
    let fx = Fx::new("new-borrower");
    let (lender, bare) = lender_with_bare(&fx);
    let cutoff = age();
    let run = lender_run(&fx, cutoff, bare);
    let planned = plan(&run).unwrap();
    assert!(planned.removals.contains(&fx.root.join("lender")));
    git(
        &fx.root,
        &[
            "clone",
            "-q",
            "--shared",
            lender.to_str().unwrap(),
            fx.root.join("brand-new/repo").to_str().unwrap(),
        ],
    );
    let report = apply(&run, &planned).unwrap();
    assert!(lender.join("f").exists(), "{:?}", report.deferred);
    assert!(report
        .removed
        .iter()
        .all(|(path, _)| path != &fx.root.join("lender")));
}

#[test]
fn alternates_added_after_staging_restore_the_lender() {
    let fx = Fx::new("alternates-after-stage");
    let (lender, bare) = lender_with_bare(&fx);
    let borrower = fx.root.join("borrower/repo");
    init(&borrower);
    let cutoff = age();
    let mut run = lender_run(&fx, cutoff, bare);
    let target = borrower.clone();
    let original = lender.clone();
    run.hooks.after_stage = Box::new(move |path, _| {
        if path.ends_with("lender") {
            borrow_from(&target.join(".git"), &original);
        }
    });
    sweep(&run).unwrap();
    assert!(lender.join("f").exists());
    assert!(rows(&fx).iter().all(|row| !row.contains("lender")));
}

fn recovery_stage_with_repo(fx: &Fx) -> (PathBuf, PathBuf) {
    let (item, _) = stage(fx, dead_pid(), "deleting", "lender-back", true);
    // Keep the item directory itself: the intent records its identity.
    init(&item.join("repo"));
    let bare = hosted(fx, &item.join("repo"));
    (item, bare)
}

#[test]
fn deleting_stage_recovery_is_finished_without_a_borrower() {
    let fx = Fx::new("recover-no-borrower");
    let (item, bare) = recovery_stage_with_repo(&fx);
    let cutoff = age();
    let report = sweep(&lender_run(&fx, cutoff, bare)).unwrap();
    assert!(!item.exists(), "{:?}", report.deferred);
    assert!(!fx.root.join("lender-back").exists());
}

#[test]
fn deleting_stage_recovery_rescans_borrowers() {
    let fx = Fx::new("recover-borrower");
    let (item, bare) = recovery_stage_with_repo(&fx);
    let borrower = fx.root.join("borrower/repo");
    init(&borrower);
    // The borrower points at the stage's original location.
    borrow_from(&borrower.join(".git"), &fx.root.join("lender-back/repo"));
    let cutoff = age();
    sweep(&lender_run(&fx, cutoff, bare)).unwrap();
    assert!(fx.root.join("lender-back/repo/f").exists() && !item.exists());
}

#[test]
fn run_capture_does_not_wait_for_a_descendant_holding_the_pipe() {
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 30 & exit 0"]);
    let started = Instant::now();
    let error = run_capture(&mut command, None, Duration::from_millis(500)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(10));
}

// ---- the open-file probe against a fake lsof ----

fn fake_lsof(fx: &Fx, script: &str) -> PathBuf {
    let path = fx.root.parent().unwrap().join(format!(
        "{}-fake-lsof",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    // A fork in another test thread can briefly hold the script's write
    // descriptor ("text file busy"); run it once until it starts.
    for _ in 0..100 {
        if Command::new(&path).output().is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    path
}

#[test]
fn lsof_warnings_beside_a_complete_listing_do_not_fail_the_probe() {
    let fx = Fx::new("fake-lsof-warn");
    // Linux lsof warns about unreadable mounts yet exits 0 with a full listing.
    let lsof = fake_lsof(
        &fx,
        "echo 'lsof: WARNING: cannot stat() fuse file system' >&2\nprintf 'p1\\nn/elsewhere/x\\np2\\nn/held/dir/file\\n'\nexit 0",
    );
    assert!(open_paths_with(Path::new("/held/dir"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/held/other"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/held/di"), &lsof).unwrap());
}

#[test]
fn a_partial_listing_with_a_failing_status_fails_closed() {
    let fx = Fx::new("fake-lsof-partial");
    // Exit 1 means lsof could not read everything: the candidate may be missing.
    for script in [
        "printf 'p1\\nn/elsewhere/x\\n'\nexit 1",
        "echo 'lsof: error' >&2\nprintf 'p1\\nn/elsewhere/x\\n'\nexit 1",
        "printf 'p1\\nn/elsewhere/x\\n'\nexit 2",
    ] {
        let lsof = fake_lsof(&fx, script);
        assert!(
            open_paths_with(Path::new("/held/dir"), &lsof).is_err(),
            "{script}"
        );
    }
}

#[test]
fn a_candidate_missing_from_a_partial_listing_is_kept() {
    let fx = Fx::new("fake-lsof-kept");
    fx.file("a/f");
    let lsof = fake_lsof(&fx, "printf 'p1\\nn/elsewhere\\n'\nexit 1");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open =
        Box::new(move |paths| diskm_shadow::scratch_expired::open_paths_any_with(paths, &lsof));
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists() && report.removed.is_empty());
}

#[test]
fn an_unparsable_or_failed_lsof_fails_closed() {
    let fx = Fx::new("fake-lsof-bad");
    for script in [
        "echo 'garbage output'",
        "printf 'p1\\nn/x\\n42rubbish\\n'",
        "echo 'lsof: error' >&2\nexit 2",
        "echo 'lsof: error' >&2\nexit 1",
        "exit 0",
    ] {
        let lsof = fake_lsof(&fx, script);
        assert!(
            open_paths_with(Path::new("/held"), &lsof).is_err(),
            "{script}"
        );
    }
    assert!(open_paths_with(Path::new("/held"), Path::new("/nonexistent/lsof")).is_err());
}

#[test]
fn macos_shaped_listing_with_field_lines_is_parsed() {
    let fx = Fx::new("fake-lsof-macos");
    // macOS lsof also emits `f` (descriptor) lines between `p` and `n`.
    let lsof = fake_lsof(
        &fx,
        "printf 'p123\\nfcwd\\nn/some/dir\\nftxt\\nn/bin/x\\np124\\nf3\\ntREG\\nn/other\\n'",
    );
    assert!(open_paths_with(Path::new("/some/dir"), &lsof).unwrap());
    assert!(open_paths_with(Path::new("/bin/x"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/nowhere"), &lsof).unwrap());
    // Only `n` lines are paths: a descriptor or type value is never matched.
    assert!(!open_paths_with(
        Path::new("/some"),
        &fake_lsof(&fx, "printf 'p1\\nf/some\\nfcwd\\n'")
    )
    .unwrap());
}

#[test]
fn a_listing_without_a_process_line_or_with_stray_lines_fails_closed() {
    let fx = Fx::new("fake-lsof-shape");
    for script in [
        "printf 'fcwd\\nn/x\\n'",
        "printf 'p1\\n/x\\n'",
        "printf 'p1\\n 7\\n'",
        "printf 'p1\\n9\\n'",
        "printf '\\n\\n'",
    ] {
        let lsof = fake_lsof(&fx, script);
        assert!(open_paths_with(Path::new("/x"), &lsof).is_err(), "{script}");
    }
}

// ---- round four: relative alternates, module repositories, errors, names ----

/// `alternates` text pointing at the lender by a path relative to the
/// borrower's `objects` directory.
fn borrow_relative(borrower_store: &Path, lender_store_objects: &Path) {
    let base = borrower_store.join("objects");
    let up = base
        .strip_prefix(lender_store_objects.ancestors().nth(4).unwrap())
        .unwrap();
    let ups = "../".repeat(up.components().count());
    let tail = lender_store_objects
        .strip_prefix(lender_store_objects.ancestors().nth(4).unwrap())
        .unwrap();
    fs::create_dir_all(base.join("info")).unwrap();
    fs::write(
        base.join("info/alternates"),
        format!("{ups}{}\n", tail.display()),
    )
    .unwrap();
}

#[test]
fn relative_alternates_protect_the_lender_at_planning() {
    let fx = Fx::new("relative-plan");
    let (lender, bare) = lender_with_bare(&fx);
    let borrower = fx.root.join("borrower/repo");
    init(&borrower);
    borrow_relative(&borrower.join(".git"), &lender.join(".git/objects"));
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    assert!(
        !plan.removals.contains(&fx.root.join("lender")),
        "{:?}",
        plan.kept
    );
    assert!(why(&plan, "git-alternates-dependent"), "{:?}", plan.kept);
}

#[test]
fn relative_alternates_protect_the_lender_after_staging() {
    let fx = Fx::new("relative-stage");
    let (lender, bare) = lender_with_bare(&fx);
    let borrower = fx.root.join("borrower/repo");
    init(&borrower);
    let cutoff = age();
    let mut run = lender_run(&fx, cutoff, bare);
    let (target, objects) = (borrower.clone(), lender.join(".git/objects"));
    run.hooks.after_stage = Box::new(move |path, _| {
        if path.ends_with("lender") {
            borrow_relative(&target.join(".git"), &objects);
        }
    });
    sweep(&run).unwrap();
    assert!(lender.join("f").exists());
    assert!(rows(&fx).iter().all(|row| !row.contains("lender")));
}

#[test]
fn relative_alternates_protect_the_lender_in_recovery() {
    let fx = Fx::new("relative-recover");
    let (item, bare) = recovery_stage_with_repo(&fx);
    let borrower = fx.root.join("borrower/repo");
    init(&borrower);
    borrow_relative(
        &borrower.join(".git"),
        &fx.root.join("lender-back/repo/.git/objects"),
    );
    let cutoff = age();
    sweep(&lender_run(&fx, cutoff, bare)).unwrap();
    assert!(fx.root.join("lender-back/repo/f").exists() && !item.exists());
}

fn deinitialized_submodule(fx: &Fx) -> (PathBuf, PathBuf, PathBuf) {
    let source = fx.root.parent().unwrap().join(format!(
        "diskm-expired-deinit-{}-src",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = fs::remove_dir_all(&source);
    init(&source);
    let superproject = fx.root.join("u/super");
    init(&superproject);
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source.to_str().unwrap(),
            "sub",
        ],
    );
    git(&superproject, &["commit", "-qm", "add sub"]);
    let bare = hosted(fx, &superproject);
    git(
        &superproject.join("sub"),
        &["commit", "--allow-empty", "-qm", "unpublished"],
    );
    git(&superproject, &["submodule", "deinit", "-q", "-f", "sub"]);
    (source, superproject, bare)
}

#[allow(clippy::type_complexity)]
fn module_blind_tips(bare: PathBuf) -> Box<dyn Fn(&Path, &str) -> std::io::Result<Vec<String>>> {
    let super_tips = probe(bare);
    Box::new(move |dir, name| {
        if dir.to_string_lossy().contains("/modules/") {
            Ok(Vec::new())
        } else {
            super_tips(dir, name)
        }
    })
}

#[test]
fn deinitialized_submodule_with_unpublished_commits_holds() {
    let fx = Fx::new("deinit");
    let (source, superproject, bare) = deinitialized_submodule(&fx);
    assert!(
        !superproject.join("sub/.git").exists(),
        "deinit left a gitfile"
    );
    let cutoff = age();
    let mut run = git_run(&fx, cutoff, Some(bare.clone()));
    run.hooks.tips = module_blind_tips(bare);
    let plan = plan(&run).unwrap();
    let _ = fs::remove_dir_all(&source);
    assert!(
        !plan.removals.contains(&fx.root.join("u")),
        "{:?}",
        plan.kept
    );
    assert!(why(&plan, "git-unrecovered-commits"), "{:?}", plan.kept);
}

#[test]
fn module_commit_created_after_staging_restores() {
    let fx = Fx::new("deinit-staged");
    let (source, superproject, bare) = deinitialized_submodule(&fx);
    let module = superproject.join(".git/modules/sub");
    // Publish the module's commits so planning finds everything recoverable.
    let module_remote = fx.root.parent().unwrap().join(format!(
        "{}-module-remote.git",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = fs::remove_dir_all(&module_remote);
    git(
        &module,
        &[
            "clone",
            "-q",
            "--bare",
            ".",
            module_remote.to_str().unwrap(),
        ],
    );
    git(
        &module,
        &[
            "remote",
            "set-url",
            "origin",
            module_remote.to_str().unwrap(),
        ],
    );
    let cutoff = age();
    let mut run = lender_run(&fx, cutoff, bare.clone());
    let (super_tips, module_tips) = (probe(bare), probe(module_remote.clone()));
    run.hooks.tips = Box::new(move |dir, name| {
        if dir.to_string_lossy().contains("/modules/") {
            module_tips(dir, name)
        } else {
            super_tips(dir, name)
        }
    });
    let planned = plan(&run).unwrap();
    assert!(
        planned.removals.contains(&fx.root.join("u")),
        "{:?}",
        planned.kept
    );
    // Only .git/modules changes: identity and every watched time stay put.
    run.hooks.after_stage = Box::new(|_, item| {
        let module = item.join("super/.git/modules/sub");
        let tree = git(&module, &["rev-parse", "HEAD^{tree}"]);
        let late = git(
            &module,
            &["commit-tree", "-m", "late", "-p", "HEAD", tree.trim()],
        );
        git(&module, &["update-ref", "refs/heads/late", late.trim()]);
    });
    apply(&run, &planned).unwrap();
    let _ = fs::remove_dir_all(&source);
    let _ = fs::remove_dir_all(&module_remote);
    assert!(superproject.join("f").exists());
}

#[test]
fn unreadable_worktrees_directory_holds() {
    let fx = Fx::new("worktrees-unreadable");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    let bare = hosted(&fx, &unit.join("repo"));
    let outside = fx.root.parent().unwrap().join(format!(
        "diskm-expired-worktrees-unreadable-{}-wt",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&outside);
    git(
        &unit.join("repo"),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            outside.to_str().unwrap(),
        ],
    );
    let worktrees = unit.join("repo/.git/worktrees");
    let cutoff = age();
    fs::set_permissions(&worktrees, fs::Permissions::from_mode(0o000)).unwrap();
    let plan = plan(&git_run(&fx, cutoff, Some(bare)));
    fs::set_permissions(&worktrees, fs::Permissions::from_mode(0o700)).unwrap();
    let _ = fs::remove_dir_all(&outside);
    let plan = plan.unwrap();
    assert!(!plan.removals.contains(&unit), "{:?}", plan.kept);
}

#[test]
fn report_with_non_utf8_paths_does_not_panic() {
    use std::os::unix::ffi::OsStrExt;
    let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/r/bad\xff"));
    let mut report = Report::default();
    report.removed.push((odd.clone(), 1));
    report.would_remove.push(odd.clone());
    report.deferred.push((odd, "deferred:incomplete".into()));
    let summary = report.summary();
    assert!(summary["removed"][0][0]
        .as_str()
        .unwrap()
        .starts_with("/r/bad"));
}

#[test]
fn a_non_utf8_run_name_is_deferred_not_removed() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fx::new("non-utf8-run");
    let dir = fx.root.join("runs/2026-11-22/repo");
    fs::create_dir_all(&dir).unwrap();
    let odd = dir.join(std::ffi::OsStr::from_bytes(b"run\xff"));
    if fs::create_dir(&odd).is_err() {
        return; // the filesystem refuses non-UTF-8 names (APFS)
    }
    fs::write(odd.join("f"), b"x").unwrap();
    let cutoff = age();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    report.summary();
    assert!(odd.join("f").exists());
    assert!(
        report
            .kept
            .keys()
            .any(|reason| reason == "deferred:incomplete"),
        "{:?}",
        report.kept
    );
}

// ---- round five: real lease lookup, physical worktree containment ----

static LEASE_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A run under `runs/` with a retired-allocator lease record owned by `pid`,
/// planned through the REAL lease lookup (not the stubbed hook).
fn legacy_lease_plan(fx: &Fx, damage: impl FnOnce(&Path), pid: u32) -> Plan {
    let _guard = LEASE_ENV
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let state = fx.root.parent().unwrap().join(format!(
        "{}-state",
        fx.root.file_name().unwrap().to_str().unwrap()
    ));
    let _ = fs::remove_dir_all(&state);
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("DISK_MAGICIAN_STATE_DIR", &state);
    if cfg!(target_os = "linux") {
        fs::create_dir_all(state.join("repo/config")).unwrap();
        fs::write(state.join("repo/config/config.json"), "{}").unwrap();
        std::env::set_var("DISK_MAGICIAN_STATE_REPO", state.join("repo"));
    }
    let run_dir = fx
        .file("runs/20261101/repo/r1/out")
        .parent()
        .unwrap()
        .to_path_buf();
    let info = fs::metadata(&run_dir).unwrap();
    let record = state.join("worktree_leases/r1.json");
    fs::write(
        &record,
        serde_json::json!({
            "schema_version": 1, "path": run_dir, "creator": "scratch-new", "kind": "build",
            "owner": {"pid": pid, "start_epoch": 1, "comm": "codex"},
            "owners": [{"pid": pid, "start_epoch": 1, "comm": "codex"}],
            "checkout_dev": info.dev(), "checkout_ino": info.ino(), "released_at": null,
        })
        .to_string(),
    )
    .unwrap();
    damage(&record);
    let cutoff = age();
    let mut run = run_for(fx, cutoff);
    run.hooks.lease = diskm_shadow::scratch_expired::Hooks::default().lease;
    let planned = plan(&run);
    let _ = fs::set_permissions(&record, fs::Permissions::from_mode(0o600));
    let _ = fs::remove_dir_all(&state);
    planned.unwrap()
}

#[test]
fn a_legacy_lease_record_made_unreadable_keeps_the_run() {
    let fx = Fx::new("lease-unreadable");
    let plan = legacy_lease_plan(
        &fx,
        |record| fs::set_permissions(record, fs::Permissions::from_mode(0o000)).unwrap(),
        std::process::id(),
    );
    assert!(plan.removals.is_empty(), "{:?}", plan.kept);
    assert!(why(&plan, "lease-unavailable"), "{:?}", plan.kept);
}

#[test]
fn a_malformed_legacy_lease_record_keeps_the_run() {
    let fx = Fx::new("lease-malformed");
    let plan = legacy_lease_plan(
        &fx,
        |record| fs::write(record, b"{ not json").unwrap(),
        std::process::id(),
    );
    assert!(plan.removals.is_empty(), "{:?}", plan.kept);
    assert!(why(&plan, "lease-unavailable"), "{:?}", plan.kept);
}

#[test]
fn legacy_leases_still_decide_by_owner_when_readable() {
    let fx = Fx::new("lease-live");
    let plan = legacy_lease_plan(&fx, |_| {}, std::process::id());
    assert!(
        plan.removals.is_empty() && why(&plan, "live-or-unknown-owner"),
        "{:?}",
        plan.kept
    );
    let fx = Fx::new("lease-exited");
    let plan = legacy_lease_plan(&fx, |_| {}, dead_pid());
    assert_eq!(plan.removals, vec![fx.root.join("runs/20261101/repo/r1")]);
}

#[test]
fn a_run_with_no_lease_record_at_all_is_unchanged() {
    let fx = Fx::new("lease-absent");
    let plan = legacy_lease_plan(
        &fx,
        |record| fs::remove_file(record).unwrap(),
        std::process::id(),
    );
    assert_eq!(plan.removals, vec![fx.root.join("runs/20261101/repo/r1")]);
}

#[test]
fn core_worktree_through_an_internal_symlink_to_outside_holds() {
    let fx = Fx::new("core-worktree-symlink");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    let bare = hosted(&fx, &unit.join("repo"));
    let outside = fx.root.parent().unwrap().join(format!(
        "diskm-expired-core-symlink-{}-tree",
        std::process::id()
    ));
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, unit.join("repo/tree")).unwrap();
    git(&unit.join("repo"), &["config", "core.worktree", "../tree"]);
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    let _ = fs::remove_dir_all(&outside);
    assert!(!plan.removals.contains(&unit), "{:?}", plan.kept);
    assert!(why(&plan, "git-external-worktree"), "{:?}", plan.kept);
}

// ---- round six: searchability, Git's own worktree resolution ----

fn unsearchable_module_case(target: impl Fn(&Path) -> PathBuf, label: &str) {
    let fx = Fx::new(label);
    let (source, superproject, bare) = deinitialized_submodule(&fx);
    let locked = target(&superproject.join(".git/modules"));
    let cutoff = age();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    let mut run = git_run(&fx, cutoff, Some(bare.clone()));
    run.hooks.tips = module_blind_tips(bare);
    let plan = plan(&run);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    let _ = fs::remove_dir_all(&source);
    let plan = plan.unwrap();
    assert!(
        !plan.removals.contains(&fx.root.join("u")),
        "{:?}",
        plan.kept
    );
}

#[test]
fn unsearchable_modules_directory_keeps_the_candidate() {
    unsearchable_module_case(|modules| modules.to_path_buf(), "modules-0600");
}

#[test]
fn unsearchable_module_directory_keeps_the_candidate() {
    unsearchable_module_case(|modules| modules.join("sub"), "module-sub-0600");
}

#[test]
fn core_worktree_with_dotdot_after_a_symlink_is_resolved_by_git() {
    let fx = Fx::new("core-dotdot");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    let bare = hosted(&fx, &unit.join("repo"));
    let outside = fx.root.parent().unwrap().join(format!(
        "diskm-expired-core-dotdot-{}-out",
        std::process::id()
    ));
    fs::create_dir_all(outside.join("nested")).unwrap();
    fs::create_dir_all(outside.join("tree")).unwrap();
    std::os::unix::fs::symlink(outside.join("nested"), unit.join("repo/link")).unwrap();
    // Lexically this is repo/tree (inside); Git follows the link to outside/tree.
    fs::create_dir_all(unit.join("repo/tree")).unwrap();
    git(
        &unit.join("repo"),
        &["config", "core.worktree", "../link/../tree"],
    );
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    let _ = fs::remove_dir_all(&outside);
    assert!(!plan.removals.contains(&unit), "{:?}", plan.kept);
    assert!(why(&plan, "git-external-worktree"), "{:?}", plan.kept);
}

// ---- the report says why a staged tree was restored ----

fn restore_cause(setup: impl FnOnce(&mut Run)) -> String {
    let fx = Fx::new("restore-cause");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    setup(&mut run);
    let report = sweep(&run).unwrap();
    assert!(fx.root.join("a/f").exists());
    report.deferred[0].1.clone()
}

#[test]
fn a_restored_tree_reports_its_cause() {
    assert_eq!(
        restore_cause(|run| run.hooks.open = Box::new(|p| Ok(p
            .iter()
            .any(|p| p.to_string_lossy().contains(".diskm-expired"))))),
        "deferred:restored:open-file"
    );
    assert_eq!(
        restore_cause(|run| run.hooks.open = Box::new(|p| {
            if p.iter()
                .any(|p| p.to_string_lossy().contains(".diskm-expired"))
            {
                Err(std::io::Error::other("lsof timeout"))
            } else {
                Ok(false)
            }
        })),
        "deferred:restored:probe-error:lsof timeout"
    );
    assert_eq!(
        restore_cause(|run| run.hooks.after_stage =
            Box::new(|_, item| fs::write(item.join("late"), b"x").unwrap())),
        "deferred:restored:fresh-content"
    );
}

#[test]
fn each_tree_is_checked_right_after_it_is_staged_and_repo_less_trees_skip_the_scan() {
    let fx = Fx::new("check-order");
    fx.file("a/f");
    fx.file("b/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (staged, probed) = (events.clone(), events.clone());
    run.hooks.after_stage = Box::new(move |path, _| {
        staged.borrow_mut().push(format!(
            "stage:{}",
            path.file_name().unwrap().to_str().unwrap()
        ));
    });
    run.hooks.open = Box::new(move |paths| {
        probed.borrow_mut().push(format!("open:{}", paths.len()));
        Ok(false)
    });
    // A directory the borrower scan cannot read must not matter to trees
    // without repositories: they never need the scan.
    fx.file("locked/f");
    fs::set_permissions(fx.root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let report = sweep(&run).unwrap();
    fs::set_permissions(fx.root.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        *events.borrow(),
        ["open:1", "stage:a", "open:2", "open:1", "stage:b", "open:2"]
    );
    assert_eq!(report.removed.len(), 2, "{:?}", report.deferred);
}

// ---- round seven: Git decides the working tree; typed lease fields ----

#[test]
fn worktree_config_extension_pointing_outside_holds() {
    let fx = Fx::new("worktree-config");
    let unit = fx.root.join("u");
    init(&unit.join("repo"));
    let bare = hosted(&fx, &unit.join("repo"));
    let outside = fx.root.parent().unwrap().join(format!(
        "diskm-expired-worktree-config-{}-tree",
        std::process::id()
    ));
    fs::create_dir_all(&outside).unwrap();
    let repo = unit.join("repo");
    git(&repo, &["config", "core.repositoryformatversion", "1"]);
    git(&repo, &["config", "extensions.worktreeConfig", "true"]);
    // Only .git/config.worktree names the tree; `config --local --list` omits it.
    fs::write(
        repo.join(".git/config.worktree"),
        format!("[core]\n\tworktree = {}\n", outside.display()),
    )
    .unwrap();
    let cutoff = age();
    let plan = plan(&git_run(&fx, cutoff, Some(bare))).unwrap();
    let _ = fs::remove_dir_all(&outside);
    assert!(!plan.removals.contains(&unit), "{:?}", plan.kept);
    assert!(why(&plan, "git-external-worktree"), "{:?}", plan.kept);
}

fn retype(field: &'static str, value: serde_json::Value) -> impl FnOnce(&Path) {
    move |record| {
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
        match value {
            serde_json::Value::Null => {
                json.as_object_mut().unwrap().remove(field);
            }
            other => json[field] = other,
        }
        fs::write(record, json.to_string()).unwrap();
    }
}

#[test]
fn a_matching_legacy_record_with_mistyped_fields_keeps_the_run() {
    use serde_json::{json, Value::Null};
    let cases: [(&str, serde_json::Value); 6] = [
        ("checkout_dev", json!("12")),
        ("checkout_ino", json!("34")),
        ("checkout_dev", Null),
        ("owners", Null),
        ("owners", json!([{"pid": "7"}])),
        ("path", json!(5)),
    ];
    for (field, value) in cases {
        let fx = Fx::new("lease-retyped");
        let plan = legacy_lease_plan(&fx, retype(field, value.clone()), dead_pid());
        assert!(
            plan.removals.is_empty(),
            "{field} = {value}: {:?}",
            plan.kept
        );
    }
}

// ---- round eight: diagnostics and unreadable reflogs are not proof ----

const UNREADABLE: [&str; 6] = [
    ".git/refs/heads",
    ".git/refs",
    ".git/packed-refs",
    ".git/objects/pack",
    ".git/logs",
    ".git/logs/HEAD",
];

fn chmod(path: &Path, mode: u32) {
    let done = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    // Restoring may find the tree gone (removed); locking must succeed.
    assert!(mode != 0 || done.is_ok(), "cannot lock {}", path.display());
}

/// A stale repository whose only commit is local (no remote). Where Git would
/// otherwise see nothing it silently counts zero, so an unreadable part of the
/// gitdir must hold it. Reflogs exist only for the `logs` targets.
fn unpushed_repo(repo: &Path, target: &str) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q", "-b", "main"]);
    let logs = target.contains("logs");
    if !logs {
        git(repo, &["config", "core.logAllRefUpdates", "false"]);
    }
    fs::write(repo.join("f"), b"1").unwrap();
    git(repo, &["add", "f"]);
    git(repo, &["commit", "-qm", "one"]);
    if logs {
        fs::write(repo.join("g"), b"2").unwrap();
        git(repo, &["add", "g"]);
        git(repo, &["commit", "-qm", "reflog only"]);
        git(repo, &["reset", "-q", "--hard", "HEAD~1"]);
    }
    if target.contains("packed-refs") || target.contains("pack") {
        git(repo, &["gc", "-q", "--prune=now"]);
    }
}

fn local_only_run(fx: &Fx, cutoff: i64) -> Run {
    let mut run = clean_run(fx, cutoff);
    run.hooks.independent = Box::new(|_, _| true);
    run
}

#[test]
fn an_unreadable_part_of_the_gitdir_is_not_proof_at_planning() {
    for target in UNREADABLE {
        let fx = Fx::new("gitdir-plan");
        let repo = fx.root.join("u/repo");
        unpushed_repo(&repo, target);
        let cutoff = age();
        chmod(&repo.join(target), 0o000);
        let planned = plan(&local_only_run(&fx, cutoff));
        chmod(&repo.join(target), 0o700);
        let planned = planned.unwrap();
        assert!(
            !planned.removals.contains(&fx.root.join("u")),
            "{target}: {:?}",
            planned.kept
        );
    }
}

const SYMLINKED: [&str; 3] = [
    "symlink:.git/logs",
    "symlink:.git/logs/HEAD",
    "symlink:.git/refs/heads/x",
];

fn ext_of(fx: &Fx) -> PathBuf {
    fx.root.parent().unwrap().join(format!(
        "{}-ext",
        fx.root.file_name().unwrap().to_str().unwrap()
    ))
}

/// Make part of a repository's gitdir unreadable, or replace it by a symlink.
fn damage(repo: &Path, target: &str, ext: &Path) {
    fs::create_dir_all(ext).unwrap();
    let link = |real: PathBuf, at: PathBuf| std::os::unix::fs::symlink(real, at).unwrap();
    match target {
        "symlink:.git/logs" => {
            fs::rename(repo.join(".git/logs"), ext.join("logs")).unwrap();
            chmod(&ext.join("logs"), 0o000);
            link(ext.join("logs"), repo.join(".git/logs"));
        }
        "symlink:.git/logs/HEAD" => {
            fs::rename(repo.join(".git/logs/HEAD"), ext.join("logs")).unwrap();
            chmod(&ext.join("logs"), 0o000);
            link(ext.join("logs"), repo.join(".git/logs/HEAD"));
        }
        "symlink:.git/refs/heads/x" => {
            fs::write(ext.join("logs"), git(repo, &["rev-parse", "HEAD"])).unwrap();
            link(ext.join("logs"), repo.join(".git/refs/heads/x"));
        }
        other => chmod(&repo.join(other), 0o000),
    }
}

fn heal(repo: &Path, target: &str, ext: &Path) {
    chmod(&ext.join("logs"), 0o700);
    chmod(&repo.join(target), 0o700);
    let _ = fs::remove_dir_all(ext);
}

fn pushed_repo_for(fx: &Fx, repo: &Path, target: &str) -> PathBuf {
    init(repo);
    let bare = hosted(fx, repo);
    if target.contains("pack") {
        git(repo, &["gc", "-q", "--prune=now"]);
    }
    bare
}

fn all_targets() -> impl Iterator<Item = &'static str> {
    UNREADABLE.into_iter().chain(SYMLINKED)
}

#[test]
fn a_symlink_inside_a_gitdir_is_not_proof_at_planning() {
    // The only copy of the commit is in a reflog that the symlink hides.
    for target in ["symlink:.git/logs", "symlink:.git/logs/HEAD"] {
        let fx = Fx::new("gitdir-symlink-plan");
        let repo = fx.root.join("u/repo");
        init(&repo);
        let bare = hosted(&fx, &repo);
        fs::write(repo.join("g"), b"2").unwrap();
        git(&repo, &["add", "g"]);
        git(&repo, &["commit", "-qm", "reflog only"]);
        git(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
        let cutoff = age();
        let control = plan(&git_run(&fx, cutoff, Some(bare.clone()))).unwrap();
        assert!(
            !control.removals.contains(&fx.root.join("u")),
            "the reflog commit protects"
        );
        damage(&repo, target, &ext_of(&fx));
        let planned = plan(&git_run(&fx, cutoff, Some(bare)));
        heal(&repo, target, &ext_of(&fx));
        let planned = planned.unwrap();
        assert!(
            !planned.removals.contains(&fx.root.join("u")),
            "{target}: {:?}",
            planned.kept
        );
        assert!(
            why(&planned, "git-probe-failed"),
            "{target}: {:?}",
            planned.kept
        );
    }
}

#[test]
fn readable_control_is_planned_and_the_damaged_gitdir_is_kept() {
    for target in all_targets() {
        let fx = Fx::new("gitdir-control-plan");
        let repo = fx.root.join("u/repo");
        let bare = pushed_repo_for(&fx, &repo, target);
        let cutoff = age();
        let control = plan(&git_run(&fx, cutoff, Some(bare.clone()))).unwrap();
        assert!(
            control.removals.contains(&fx.root.join("u")),
            "control {target}: {:?}",
            control.kept
        );
        damage(&repo, target, &ext_of(&fx));
        let planned = plan(&git_run(&fx, cutoff, Some(bare)));
        heal(&repo, target, &ext_of(&fx));
        let planned = planned.unwrap();
        assert!(
            !planned.removals.contains(&fx.root.join("u")),
            "{target}: {:?}",
            planned.kept
        );
    }
}

#[test]
fn a_damaged_gitdir_after_staging_restores_and_the_control_is_removed() {
    for target in all_targets() {
        let fx = Fx::new("gitdir-control-stage");
        let repo = fx.root.join("u/repo");
        let bare = pushed_repo_for(&fx, &repo, target);
        let cutoff = age();
        let control = sweep(&lender_run(&fx, cutoff, bare.clone())).unwrap();
        assert_eq!(
            control.removed.len(),
            1,
            "control {target}: {:?}",
            control.deferred
        );
        let fx = Fx::new("gitdir-damaged-stage");
        let repo = fx.root.join("u/repo");
        let bare = pushed_repo_for(&fx, &repo, target);
        let cutoff = age();
        let mut run = lender_run(&fx, cutoff, bare);
        let fired = std::rc::Rc::new(std::cell::Cell::new(false));
        let (flag, ext) = (fired.clone(), ext_of(&fx));
        run.hooks.after_stage = Box::new(move |_, item| {
            flag.set(true);
            damage(&item.join("repo"), target, &ext);
        });
        let report = sweep(&run).unwrap();
        heal(&repo, target, &ext_of(&fx));
        assert!(fired.get(), "{target}: nothing was staged");
        assert!(
            repo.join("f").exists() && report.removed.is_empty(),
            "{target}: {:?}",
            report.deferred
        );
    }
}

#[test]
fn a_damaged_gitdir_in_recovery_restores_and_the_control_is_finished() {
    for target in all_targets() {
        let fx = Fx::new("gitdir-control-recover");
        let (item, _) = stage(&fx, dead_pid(), "deleting", "lender-back", true);
        let bare = pushed_repo_for(&fx, &item.join("repo"), target);
        let cutoff = age();
        sweep(&lender_run(&fx, cutoff, bare)).unwrap();
        assert!(
            !item.exists() && !fx.root.join("lender-back").exists(),
            "control {target}"
        );
        let fx = Fx::new("gitdir-damaged-recover");
        let (item, _) = stage(&fx, dead_pid(), "deleting", "lender-back", true);
        let bare = pushed_repo_for(&fx, &item.join("repo"), target);
        let cutoff = age();
        damage(&item.join("repo"), target, &ext_of(&fx));
        let swept = sweep(&lender_run(&fx, cutoff, bare));
        heal(&fx.root.join("lender-back/repo"), target, &ext_of(&fx));
        swept.unwrap();
        assert!(
            fx.root.join("lender-back/repo/f").exists() && !item.exists(),
            "{target}"
        );
    }
}

#[test]
fn symlink_or_unreadable_pack_file_in_gitdir_holds_repo() {
    for kind in ["symlink", "pack-file", "info-file"] {
        let fx = Fx::new("gitdir-extra");
        let repo = fx.root.join("u/repo");
        unpushed_repo(&repo, "packed-refs");
        let target = match kind {
            "symlink" => {
                let link = repo.join(".git/logs/HEAD");
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(fx.root.join("missing"), &link).unwrap();
                link
            }
            "pack-file" => {
                let p = repo.join(".git/objects/pack/test.idx");
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, b"idx").unwrap();
                chmod(&p, 0o000);
                p
            }
            _ => {
                let p = repo.join(".git/objects/info/packs");
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
                fs::write(&p, b"P\n").unwrap();
                chmod(&p, 0o000);
                p
            }
        };
        let planned = plan(&local_only_run(&fx, age()));
        if kind != "symlink" {
            chmod(&target, 0o700);
        }
        let planned = planned.unwrap();
        assert!(
            !planned.removals.contains(&fx.root.join("u")),
            "{kind}: {:?}",
            planned.kept
        );
    }
}

#[test]
fn open_file_check_also_checks_original_path_when_staged() {
    let fx = Fx::new("open-original");
    let target = fx.root.join("sockdir");
    fx.file("sockdir/sock");
    let mut run = clean_run(&fx, age());
    let orig = target.clone();
    run.hooks.open = Box::new(move |paths| Ok(paths.contains(&orig.as_path())));
    let report = sweep(&run).unwrap();
    assert!(target.exists() && report.removed.is_empty());
}

#[test]
fn plan_stops_git_qualification_when_deadline_expires() {
    let fx = Fx::new("plan-deadline");
    let repo = fx.root.join("u/repo");
    unpushed_repo(&repo, "refs");
    let mut run = local_only_run(&fx, age());
    let probed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = probed.clone();
    run.hooks.independent = Box::new(move |_, _| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        false
    });
    run.deadline = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let planned = plan(&run).unwrap();
    assert!(planned.timed_out && !probed.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn runs_beneath_an_evidence_named_directory_are_judged_by_their_lease() {
    let fx = Fx::new("evidence-ancestor");
    fx.file("runs/2026-11-22/evidence/run1/f");
    let cutoff = age();
    let mut run = run_for(&fx, cutoff);
    run.hooks.lease = Box::new(|_, _, _| Some("kept:evidence-run"));
    let held = plan(&run).unwrap();
    assert!(held.removals.is_empty(), "{:?}", held.removals);
    assert_eq!(
        kept(&held, &fx.root.join("runs/2026-11-22/evidence/run1")),
        Some("kept:protected-subtree:kept:evidence-run")
    );
    assert_eq!(
        planned(&fx, cutoff).removals,
        vec![fx.root.join("runs/2026-11-22/evidence/run1")]
    );
}

#[test]
fn a_dot_git_symlink_is_not_proof() {
    let fx = Fx::new("dot-git-symlink");
    let repo = fx.root.join("u/repo");
    let bare = pushed_repo_for(&fx, &repo, "");
    let cutoff = age();
    let control = plan(&git_run(&fx, cutoff, Some(bare.clone()))).unwrap();
    assert!(
        control.removals.contains(&fx.root.join("u")),
        "{:?}",
        control.kept
    );
    let ext = ext_of(&fx);
    fs::create_dir_all(&ext).unwrap();
    fs::rename(repo.join(".git"), ext.join("gitdir")).unwrap();
    std::os::unix::fs::symlink(ext.join("gitdir"), repo.join(".git")).unwrap();
    let planned = plan(&git_run(&fx, cutoff, Some(bare)));
    let _ = fs::remove_dir_all(&ext);
    let planned = planned.unwrap();
    assert!(
        !planned.removals.contains(&fx.root.join("u")),
        "{:?}",
        planned.kept
    );
}

#[test]
fn open_paths_with_decodes_escaped_lsof_names() {
    let fx = Fx::new("lsof-escape");
    let script = fx.root.join("fake-lsof");
    let target = fx.root.join("dir\nwith\tnewline");
    let escaped = format!(
        "p123\nn{}/sock\n",
        fx.root.join("dir\\nwith\\tnewline").display()
    );
    fs::write(&script, format!("#!/bin/sh\nprintf '%s' '{escaped}'\n")).unwrap();
    chmod(&script, 0o700);
    assert!(open_paths_with(&target, &script).unwrap());
}

#[test]
fn incomplete_observation_marks_report_incomplete() {
    let fx = Fx::new("report-incomplete");
    fx.file("locked/f");
    let cutoff = age();
    chmod(&fx.root.join("locked"), 0o000);
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    chmod(&fx.root.join("locked"), 0o700);
    assert!(!report.timed_out && !report.complete());
    for reason in [
        "deferred:restored:incomplete:unreadable",
        "deferred:restored:probe-error:lsof",
    ] {
        let mut r = diskm_shadow::scratch_expired::Report::default();
        r.deferred.push(("c".into(), reason.into()));
        assert!(!r.complete(), "{reason}");
    }
    for reason in [
        "kept:protected-subtree:incomplete-alternates-scan",
        "kept:protected-subtree:git-probe-failed",
        "kept:protected-subtree:deferred:lease-unavailable",
    ] {
        let mut r = diskm_shadow::scratch_expired::Report::default();
        r.kept.insert(reason.into(), 1);
        assert!(!r.complete(), "{reason}");
    }
}

#[test]
fn pre_stage_open_check_skips_staging() {
    let fx = Fx::new("pre-stage-open");
    fx.file("live/f");
    let mut run = clean_run(&fx, age());
    let staged = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = staged.clone();
    run.hooks.open = Box::new(|_| Ok(true));
    run.hooks.after_stage = Box::new(move |_, _| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let report = sweep(&run).unwrap();
    assert!(!staged.load(std::sync::atomic::Ordering::SeqCst));
    assert!(fx.root.join("live/f").exists() && report.removed.is_empty());
}

#[test]
fn top_level_file_age_is_its_content_mtime_not_ctime() {
    let fx = Fx::new("top-file-ctime");
    let file = fx.file("top.txt");
    let cutoff = age();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(planned(&fx, cutoff).removals, vec![file.clone()]);
    fs::write(&file, b"fresh").unwrap();
    assert_eq!(kept(&planned(&fx, cutoff), &file), Some("kept:fresh"));
}

#[test]
fn lsof_target_fs_warning_fails_closed() {
    let fx = Fx::new("lsof-target-warn");
    let lsof = fake_lsof(
        &fx,
        "echo 'lsof: WARNING: cannot stat() tmpfs file system /held' >&2\necho '      Output information may be incomplete.' >&2\nprintf 'p1\\nn/elsewhere/x\\n'\nexit 0",
    );
    assert!(open_paths_with(Path::new("/held/dir"), &lsof).is_err());
    assert!(!open_paths_with(Path::new("/other/dir"), &lsof).unwrap());
}

#[test]
fn recovery_rejects_symlink_stage_and_escaping_original() {
    let fx = Fx::new("recover-escape");
    let outside = fx.root.parent().unwrap().join("recover-outside-target");
    fs::create_dir_all(&outside).unwrap();
    let stages = fx.root.join(".diskm-expired");
    fs::create_dir_all(&stages).unwrap();
    let stage = stages.join("999999-1");
    std::os::unix::fs::symlink(&outside, &stage).unwrap();
    fs::write(
        stages.join("999999-1.intent"),
        serde_json::json!({
            "state": "deleting", "original": "gone", "device": 1, "inode": 1, "newest": 0,
            "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    let err = sweep(&clean_run(&fx, age())).err().unwrap();
    assert!(err.to_string().contains("unsafe stage"), "{err}");
    let _ = fs::remove_dir_all(&outside);

    let fx2 = Fx::new("recover-escape-orig");
    let stages2 = fx2.root.join(".diskm-expired");
    fs::create_dir_all(stages2.join("999999-2")).unwrap();
    fs::write(
        stages2.join("999999-2.intent"),
        serde_json::json!({
            "state": "staged", "original": "../outside", "device": 1, "inode": 1, "newest": 0,
            "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    let err2 = sweep(&clean_run(&fx2, age())).err().unwrap();
    assert!(err2.to_string().contains("unsafe original path"), "{err2}");
}

#[test]
fn git_remote_loop_stops_when_deadline_expires() {
    let fx = Fx::new("git-deadline");
    fx.file("repo/src/main.rs");
    let repo = fx.root.join("repo");
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-qm", "init", "--allow-empty"]);
    git(&repo, &["remote", "add", "r1", "https://example.invalid/a"]);
    git(&repo, &["remote", "add", "r2", "https://example.invalid/b"]);
    let mut run = clean_run(&fx, age());
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = Box::new(move |_, _| {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        Ok(Vec::new())
    });
    run.deadline = std::time::Instant::now() + Duration::from_millis(40);
    let report = sweep(&run).unwrap();
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) <= 1);
    assert!(!report.complete() && report.removed.is_empty());
}

#[test]
fn recovery_rejects_symlink_staging_root() {
    let fx = Fx::new("recover-root-link");
    let outside = fx.root.parent().unwrap().join("recover-root-outside");
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(outside.join("999999-1")).unwrap();
    let target = outside.join("999999-1/item");
    fs::write(&target, b"keep").unwrap();
    let info = fs::symlink_metadata(&target).unwrap();
    fs::write(
        outside.join("999999-1.intent"),
        serde_json::json!({
            "state": "deleting", "original": "gone", "device": info.dev(), "inode": info.ino(),
            "newest": 0, "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, fx.root.join(".diskm-expired")).unwrap();
    let err = sweep(&clean_run(&fx, age())).err().unwrap();
    assert!(err.to_string().contains("unsafe staging root"), "{err}");
    assert!(target.exists());
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn revalidation_lease_unavailable_marks_report_incomplete() {
    let fx = Fx::new("reval-lease-err");
    fx.file("runs/20261101/repo/r1/out");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals.len(), 1);
    run.hooks.lease = Box::new(|_, _, _| Some("deferred:lease-unavailable"));
    let report = apply(&run, &planned).unwrap();
    assert!(!report.complete() && report.removed.is_empty());
}

#[test]
fn quoted_alternates_path_still_protects_lender() {
    let fx = Fx::new("quoted-alts");
    let lender = fx.root.join("lender");
    init(&lender);
    let borrower = fx.root.join("evidence/b");
    fs::create_dir_all(&borrower).unwrap();
    git(&borrower, &["init", "-q"]);
    let raw = format!("{}\n", lender.join(".git/objects").display());
    let quoted = format!(
        "\"{}\"\n",
        raw.trim().replace('\\', "\\\\").replace('"', "\\\"")
    );
    fs::write(borrower.join(".git/objects/info/alternates"), quoted).unwrap();
    let planned = plan(&clean_run(&fx, age())).unwrap();
    assert!(!planned.removals.contains(&lender), "{:?}", planned.kept);
}

#[test]
fn restore_blocked_marks_report_incomplete() {
    let mut r = diskm_shadow::scratch_expired::Report::default();
    r.deferred
        .push(("x".into(), "deferred:restore-blocked".into()));
    assert!(!r.complete());
}

#[test]
fn contained_separate_git_dir_with_recoverable_commits_is_eligible() {
    let fx = Fx::new("contained-sep-git");
    let tree = fx.root.join("u/tree");
    let store = fx.root.join("u/store");
    fs::create_dir_all(&tree).unwrap();
    git(
        &tree,
        &["init", "-q", "--separate-git-dir", store.to_str().unwrap()],
    );
    fs::write(tree.join("f"), b"hi").unwrap();
    git(&tree, &["add", "f"]);
    git(&tree, &["commit", "-qm", "init"]);
    let bare = hosted(&fx, &tree);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = probe(bare);
    let planned = plan(&run).unwrap();
    assert!(
        planned.removals.contains(&fx.root.join("u")),
        "{:?}",
        planned.kept
    );
}

#[test]
fn bare_repo_with_symlinked_git_dirs_is_protected() {
    let fx = Fx::new("bare-symlink");
    let ext = fx.root.parent().unwrap().join("bare-symlink-ext");
    let _ = fs::remove_dir_all(&ext);
    fs::create_dir_all(ext.join("refs/heads")).unwrap();
    fs::create_dir_all(ext.join("objects")).unwrap();
    let repo = fx.root.join("bare");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--bare", "-q"]);
    fs::remove_dir_all(repo.join("refs")).unwrap();
    std::os::unix::fs::symlink(ext.join("refs"), repo.join("refs")).unwrap();
    let planned = plan(&clean_run(&fx, age())).unwrap();
    assert!(!planned.removals.contains(&repo), "{:?}", planned.kept);
    let _ = fs::remove_dir_all(&ext);
}

#[test]
fn grafted_unpublished_commit_holds() {
    let fx = Fx::new("git-graft");
    let repo = fx.root.join("u/repo");
    init(&repo);
    let bare = hosted(&fx, &repo);
    let a = String::from_utf8(
        std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    git(&repo, &["checkout", "--orphan", "o"]);
    fs::write(repo.join("o.txt"), b"x").unwrap();
    git(&repo, &["add", "o.txt"]);
    git(&repo, &["commit", "-qm", "orphan"]);
    let b = String::from_utf8(
        std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    git(&repo, &["checkout", "-q", "main"]);
    fs::write(
        repo.join(".git/info/grafts"),
        format!("{} {}\n", a.trim(), b.trim()),
    )
    .unwrap();
    let mut run = clean_run(&fx, age());
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = probe(bare);
    let planned = plan(&run).unwrap();
    assert!(
        !planned.removals.contains(&fx.root.join("u")),
        "{:?}",
        planned.kept
    );
}

#[test]
fn recovery_restores_when_new_dir_added_during_deleting() {
    let fx = Fx::new("recover-new-dir");
    fx.file("folder/old");
    let cutoff = age();
    let stages = fx.root.join(".diskm-expired");
    fs::create_dir_all(stages.join("999999-1/item")).unwrap();
    fs::rename(fx.root.join("folder"), stages.join("999999-1/item")).unwrap();
    let info = fs::symlink_metadata(stages.join("999999-1/item")).unwrap();
    fs::write(
        stages.join("999999-1.intent"),
        serde_json::json!({
            "state": "deleting", "original": "folder", "device": info.dev(),
            "inode": info.ino(), "newest": cutoff - 1_000_000_000, "bytes": 0, "row": ""
        })
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(stages.join("999999-1/item/new-directory")).unwrap();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(
        fx.root.join("folder/new-directory").exists(),
        "{:?}",
        report.deferred
    );
    assert!(report.removed.is_empty());
}

struct RestorePerms(Vec<PathBuf>);
impl Drop for RestorePerms {
    fn drop(&mut self) {
        for dir in &self.0 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_volume_metadata_dirs_do_not_blind_sweep() {
    let fx = Fx::new("macos-vol-meta");
    let (_repo, bare) = pushed_repo(&fx);

    let mut guard = RestorePerms(Vec::new());
    for name in [
        ".DocumentRevisions-V100",
        ".Spotlight-V100",
        ".TemporaryItems",
        ".Trashes",
        ".fseventsd",
    ] {
        let dir = fx.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        guard.0.push(dir);
    }

    let mut run = clean_run(&fx, age());
    run.hooks.independent = Box::new(|_, _| true);
    run.hooks.tips = probe(bare.clone());
    let report = sweep(&run).unwrap();
    let _ = fs::remove_dir_all(&bare);

    assert!(
        report.complete(),
        "sweep should complete cleanly: deferred={:?} kept={:?}",
        report.deferred,
        report.kept
    );
    assert!(
        report.removed.iter().any(|(p, _)| p == &fx.root.join("u")),
        "clean pushed repo should be removed through plan+apply: deferred={:?} kept={:?}",
        report.deferred,
        report.kept
    );
    assert!(!fx.root.join("u").exists());
    for dir in &guard.0 {
        assert!(dir.exists(), "volume metadata dir must not be removed");
    }
}

#[test]
fn non_metadata_unreadable_hidden_dir_still_blinds_scan() {
    let fx = Fx::new("hidden-blinds");
    let hidden = fx.root.join(".custom-hidden");
    fs::create_dir_all(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = RestorePerms(vec![hidden]);

    let planned = plan(&clean_run(&fx, age())).unwrap();

    assert!(
        planned.blind,
        "unreadable user hidden dir must still blind scan"
    );
}

#[test]
fn cli_parses_exact_expired_scope_without_admitting_an_unregistered_root() {
    let fx = Fx::new("expired-cli-scope");
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(["scratch-sweep", "--expired", "--path"])
        .arg(fx.file("not-registered"))
        .env("DISK_MAGICIAN_CONFIG", fx.root.join("missing-config"))
        .env("DISK_MAGICIAN_STATE_DIR", &fx.root)
        .env("HOME", &fx.root)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!error.contains("drop --root system-tmp, --path"), "{error}");
    assert!(fx.root.join("not-registered").exists());
}

#[test]
fn exact_scope_preserves_other_units_holds_and_prior_intents() {
    let fx = Fx::new("exact");
    let selected = fx.root.join("selected");
    let held = fx.root.join("held");
    let unrelated = fx.file("other/leaf");
    let nested = fx.file("selected/nested/leaf");
    fx.file("held/leaf");
    let (staged, _) = stage(&fx, dead_pid(), "staged", "previous", true);
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    fs::write(
        &run.holds,
        serde_json::json!({(held.to_string_lossy()):"fixture"}).to_string(),
    )
    .unwrap();
    run.paths = vec![nested.clone()];
    assert!(plan(&run).is_err());
    assert!(nested.exists());
    run.paths = vec![selected.clone()];
    run.clean = false;
    assert_eq!(sweep(&run).unwrap().would_remove, vec![selected.clone()]);
    assert!(selected.exists());
    run.clean = true;
    run.paths = vec![selected.clone(), held.clone()];
    let report = sweep(&run).unwrap();
    assert_eq!(
        report.removed.iter().map(|(p, _)| p).collect::<Vec<_>>(),
        vec![&selected]
    );
    assert!(held.exists() && unrelated.exists() && staged.exists());
    assert_eq!(rows(&fx).len(), 1);
    assert!(!fx.root.join("previous").exists());
    run.paths.clear();
    let report = sweep(&run).unwrap();
    assert!(!staged.exists());
    assert!(
        fx.root.join("previous/leaf").exists() || fx.root.join("previous/f").exists(),
        "{:?}",
        report.deferred
    );
}

#[test]
fn exact_scope_does_not_remove_a_new_git_store() {
    let fx = Fx::new("exact-late-git");
    fx.file("selected/doc");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let selected = fx.root.join("selected");
    run.paths.push(selected.clone());
    let nominated = plan(&run).unwrap();
    assert_eq!(nominated.removals, vec![selected.clone()]);
    run.hooks.after_stage = Box::new(|_, item| {
        assert!(Command::new("git")
            .args(["init", "-q"])
            .arg(item)
            .status()
            .unwrap()
            .success());
        fs::write(
            item.join(".git/objects/info/alternates"),
            "/unverified/store\n",
        )
        .unwrap();
    });
    let report = apply(&run, &nominated).unwrap();
    assert!(report.removed.is_empty());
    assert!(selected.join(".git").exists());
    assert!(rows(&fx).is_empty());
}

#[test]
fn eligible_unit_needs_two_fresh_open_listings_not_three() {
    let fx = Fx::new("open-probe-count");
    fx.file("a/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let observed = calls.clone();
    run.hooks.open = Box::new(move |_| {
        observed.set(observed.get() + 1);
        Ok(false)
    });
    let report = sweep(&run).unwrap();
    assert_eq!(report.removed.len(), 1);
    assert_eq!(calls.get(), 2, "fresh before and after staging");
}

#[test]
fn grouped_open_listing_fails_closed_for_either_prefix() {
    use diskm_shadow::scratch_expired::open_paths_any_with;
    let fx = Fx::new("grouped-probe");
    let original = fx.root.join("original");
    let staged = fx.root.join("staged");
    let paths = &[original.as_path(), staged.as_path()];
    for target in paths {
        let hit = fake_lsof(
            &fx,
            &format!("printf 'p99\\nn{}/leaf\\n'", target.display()),
        );
        assert!(open_paths_any_with(paths, &hit).unwrap());
        let warning = fake_lsof(&fx, &format!(
            "printf 'p99\\nn/elsewhere\\n'; printf 'lsof: WARNING: cannot stat() file system {}\\nOutput information may be incomplete.\\n' >&2",
            target.display()
        ));
        assert!(open_paths_any_with(paths, &warning).is_err());
    }
    let near = fake_lsof(
        &fx,
        &format!("printf 'p99\\nn{}-other/leaf\\n'", original.display()),
    );
    assert!(!open_paths_any_with(paths, &near).unwrap());
}

#[test]
fn exact_mode_defers_a_repo_detected_before_rename() {
    let fx = Fx::new("exact-new-repo");
    fx.file("selected/f");
    let leaf = fx.file("file-not-directory");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.paths = vec![leaf];
    assert!(plan(&run).is_err());
    let selected = fx.root.join("selected");
    run.paths = vec![selected.clone()];
    let picked = plan(&run).unwrap();
    assert_eq!(picked.removals, vec![selected.clone()]);
    let original_mtime = fs::metadata(&selected).unwrap().modified().unwrap();
    init(&selected);
    fs::File::open(&selected)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(original_mtime))
        .unwrap();
    run.hooks.after_stage = Box::new(|_, _| panic!("new repository must not be renamed"));
    let report = apply(&run, &picked).unwrap();
    assert!(report
        .deferred
        .iter()
        .any(|(path, why)| path == &selected && why.contains("alternates")));
    assert!(selected.join(".git").exists());
}

#[test]
fn parallel_plan_preserves_deterministic_order_and_alternates() {
    let fx = Fx::new("parallel-plan");
    for i in 0..16 {
        fx.file(&format!("stale-{i:02}/payload.txt"));
    }
    let cutoff = age();
    fx.file("fresh-00/recent.txt");
    let run = clean_run(&fx, cutoff);
    let first = plan(&run).unwrap();
    let second = plan(&run).unwrap();
    let expected: Vec<PathBuf> = (0..16)
        .map(|i| fx.root.join(format!("stale-{i:02}")))
        .collect();
    assert_eq!(first.removals, expected);
    assert_eq!(second.removals, expected);
    assert_eq!(first.kept, second.kept);
    assert!(first
        .kept
        .iter()
        .any(|(p, r)| p == &fx.root.join("fresh-00") && r == "kept:fresh"));
}

#[test]
fn umbrella_containers_descend_one_level_and_preserve_umbrella_dir() {
    let fx = Fx::new("umbrella-descent");
    fx.file("tmp/stale-dir/payload");
    fx.file("tmp/stale-file");
    init(&fx.root.join("tmp/unpushed-repo"));
    fx.file("tmp/open-dir/payload");
    fx.file("tmp/.hidden-keep/secret");
    fx.file("worldarchitect.ai/stale-wt/payload");
    init(&fx.root.join("worldarchitect.ai/unpushed-wt"));

    let cutoff = age();
    fx.file("tmp/fresh-dir/recent");
    fx.file("worldarchitect.ai/fresh-wt/recent");

    let open_target = fx.root.join("tmp/open-dir");
    let mut run = clean_run(&fx, cutoff);
    run.hooks.open = Box::new(move |paths| Ok(paths.contains(&open_target.as_path())));

    let planned = plan(&run).unwrap();
    let mut removals = planned.removals.clone();
    removals.sort();
    assert_eq!(
        removals,
        vec![
            fx.root.join("tmp/open-dir"),
            fx.root.join("tmp/stale-dir"),
            fx.root.join("tmp/stale-file"),
            fx.root.join("worldarchitect.ai/stale-wt"),
        ]
    );
    assert_eq!(
        kept(&planned, &fx.root.join("tmp/fresh-dir")),
        Some("kept:fresh")
    );
    assert_eq!(
        kept(&planned, &fx.root.join("worldarchitect.ai/fresh-wt")),
        Some("kept:fresh")
    );
    assert!(kept(&planned, &fx.root.join("tmp/unpushed-repo"))
        .unwrap()
        .starts_with("kept:protected-subtree:git-unrecovered-commits"));
    assert!(
        kept(&planned, &fx.root.join("worldarchitect.ai/unpushed-wt"))
            .unwrap()
            .starts_with("kept:protected-subtree:git-unrecovered-commits")
    );
    assert!(kept(&planned, &fx.root.join("tmp/.hidden-keep")).is_none());

    let report = apply(&run, &planned).unwrap();
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            fx.root.join("tmp/stale-dir"),
            fx.root.join("tmp/stale-file"),
            fx.root.join("worldarchitect.ai/stale-wt"),
        ]
    );
    assert!(report
        .deferred
        .iter()
        .any(|(p, why)| p == &fx.root.join("tmp/open-dir") && why == "deferred:open-file"));
    assert!(fx.root.join("tmp").is_dir());
    assert!(fx.root.join("worldarchitect.ai").is_dir());
    assert!(fx.root.join("tmp/fresh-dir/recent").exists());
    assert!(fx.root.join("tmp/unpushed-repo/.git").exists());
    assert!(fx.root.join("tmp/open-dir/payload").exists());
    assert!(fx.root.join("tmp/.hidden-keep/secret").exists());
    assert!(fx.root.join("worldarchitect.ai/fresh-wt/recent").exists());
    assert!(fx.root.join("worldarchitect.ai/unpushed-wt/.git").exists());
}

#[test]
fn umbrella_dir_survives_when_all_children_are_removed() {
    let fx = Fx::new("umbrella-empty");
    fx.file("tmp/old-a/f");
    fx.file("worldarchitect.ai/old-b/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let report = sweep(&run).unwrap();
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            fx.root.join("tmp/old-a"),
            fx.root.join("worldarchitect.ai/old-b"),
        ]
    );
    assert!(fx.root.join("tmp").is_dir());
    assert!(fx.root.join("worldarchitect.ai").is_dir());
}

#[test]
fn system_tmp_expired_sweeps_stale_user_entries_and_preserves_protected() {
    let fx = Fx::new("sys-tmp");
    fx.file("old-dir/payload");
    let old_file = fx.file("old-file");
    let old_link = fx.root.join("old-link");
    std::os::unix::fs::symlink(fx.root.join("old-dir"), &old_link).unwrap();
    fx.file("tmux-1000/sock");
    fx.file("ssh-agent/s");
    fx.file("com.apple.launchd.foo/bar");
    fx.file("systemd-private-123/tmp");
    fx.file("snap-private-tmp/x");
    fx.file(".X11-unix/X0");
    fx.file(".diskm-expired/old");
    let fifo = fx.root.join("stale-fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    init(&fx.root.join("unpushed-repo"));
    fx.file("open-dir/payload");

    let cutoff = age();
    fx.file("fresh-dir/recent");

    let open_target = fx.root.join("open-dir");
    let mut run = clean_run(&fx, cutoff);
    run.system_tmp = true;
    run.hooks.open = Box::new(move |paths| Ok(paths.contains(&open_target.as_path())));

    let report = sweep(&run).unwrap();
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![fx.root.join("old-dir"), old_file, old_link.clone()]
    );
    assert!(!fx.root.join("old-dir").exists());
    assert!(!fx.root.join("old-file").exists());
    assert!(fs::symlink_metadata(&old_link).is_err());

    for keep in [
        "tmux-1000/sock",
        "ssh-agent/s",
        "com.apple.launchd.foo/bar",
        "systemd-private-123/tmp",
        "snap-private-tmp/x",
        ".X11-unix/X0",
        ".diskm-expired/old",
        "stale-fifo",
        "unpushed-repo/.git",
        "open-dir/payload",
        "fresh-dir/recent",
    ] {
        assert!(fx.root.join(keep).exists(), "missing {keep}");
    }

    let uid = unsafe { libc::geteuid() };
    let stages = fx.root.join(format!(".diskm-expired-{uid}"));
    let meta = fs::symlink_metadata(&stages).unwrap();
    assert_eq!(meta.uid(), uid);
    assert_eq!(meta.mode() & 0o777, 0o700);
}

#[test]
fn system_tmp_skips_other_uid_and_dotfiles_without_marking_incomplete() {
    let fx = Fx::new("sys-tmp-uid");
    fx.file("other-user-dir/f");
    let hidden = fx.root.join(".X11-unix");
    fs::create_dir_all(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = RestorePerms(vec![hidden]);

    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.system_tmp = true;
    run.owner_uid = Some(unsafe { libc::geteuid() } + 1);

    let report = sweep(&run).unwrap();
    assert!(report.complete(), "{:?}", report.summary());
    assert!(report.removed.is_empty());
    assert!(fx.root.join("other-user-dir/f").exists());
}

#[test]
fn system_tmp_rejects_insecure_staging_dir_and_allows_exact_file_path() {
    let fx = Fx::new("sys-tmp-stage");
    let target = fx.file("stale-file");
    let uid = unsafe { libc::geteuid() };
    let stages = fx.root.join(format!(".diskm-expired-{uid}"));
    fs::create_dir(&stages).unwrap();
    fs::set_permissions(&stages, fs::Permissions::from_mode(0o755)).unwrap();

    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.system_tmp = true;
    run.paths = vec![target.clone()];
    assert!(sweep(&run).is_err());
    assert!(target.exists());

    fs::set_permissions(&stages, fs::Permissions::from_mode(0o700)).unwrap();
    let report = sweep(&run).unwrap();
    assert_eq!(report.removed.len(), 1);
    assert!(!target.exists());
}

#[test]
fn system_tmp_cli_accepts_expired_with_root_system_tmp() {
    let fx = Fx::new("sys-tmp-cli");
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--root",
            "system-tmp",
            "--deadline-ms",
            "5000",
        ])
        .env("HOME", &fx.root)
        .env("DISK_MAGICIAN_STATE_DIR", &fx.root)
        .output()
        .unwrap();
    assert_ne!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    if body["roots"].is_array() {
        body = body["roots"][0].clone(); // macOS: /tmp and the per-user temp dir
    }
    assert_eq!(body["clean"], false);
    assert!(body["report"].is_object());
}

#[test]
fn blind_plan_is_incomplete_even_without_a_repository_candidate() {
    let fx = Fx::new("blind-no-repo");
    let mut run = clean_run(&fx, age());
    run.clean = false;
    let planned = Plan {
        blind: true,
        ..Plan::default()
    };
    let report = apply(&run, &planned).unwrap();
    assert!(!report.complete());
}

#[cfg(target_os = "linux")]
#[test]
fn cli_open_directory_deferral_has_success_receipt() {
    let candidate = Fx::new("cli-open-only");
    let state = Fx::new("cli-open-state");
    assert!(Command::new("touch")
        .args(["-d", "2 hours ago"])
        .arg(&candidate.root)
        .status()
        .unwrap()
        .success());
    let mut holder = Command::new("sleep")
        .arg("30")
        .current_dir(&candidate.root)
        .spawn()
        .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--root",
            "system-tmp",
            "--clean",
            "--min-hours",
            "1",
            "--path",
        ])
        .arg(&candidate.root)
        .env("HOME", &state.root)
        .env("DISK_MAGICIAN_STATE_DIR", &state.root)
        .env(
            "DISK_MAGICIAN_DELETION_LOG",
            state.root.join("deletions.log"),
        )
        .output()
        .unwrap();
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["status"], "expired_sweep");
    assert_eq!(body["report"]["deferred"][0][1], "deferred:open-file");
    assert!(candidate.root.exists());
    let receipts = state.root.join("receipts/tmp_sweep");
    let path = fs::read_dir(receipts)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let receipt: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(receipt["outcome"], "success");
}

#[cfg(target_os = "linux")]
#[test]
fn cli_unreadable_subtree_reports_partial_without_a_known_git_repo() {
    let candidate = Fx::new("cli-blind");
    let state = Fx::new("cli-blind-state");
    let hidden = candidate.root.join("unreadable");
    fs::create_dir(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&hidden).is_ok() {
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--root",
            "system-tmp",
            "--path",
        ])
        .arg(&candidate.root)
        .env("HOME", &state.root)
        .env("DISK_MAGICIAN_STATE_DIR", &state.root)
        .output();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(75));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "partial");
    assert_eq!(report["report"]["kept"]["incomplete-alternates-scan"], 1);
    let receipt = fs::read_dir(state.root.join("receipts/tmp_sweep"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let body: serde_json::Value =
        serde_json::from_slice(&fs::read(receipt.path()).unwrap()).unwrap();
    assert_eq!(body["outcome"], "partial");
}

// ---- read-only reclaim report ----

fn set_mtime(path: &Path, ns: i64) {
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    let ts = libc::timespec {
        tv_sec: ns.div_euclid(1_000_000_000),
        tv_nsec: ns.rem_euclid(1_000_000_000),
    };
    let times = [ts, ts];
    assert_eq!(
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        },
        0
    );
}

fn units_of(fx: &Fx, cutoff: i64) -> serde_json::Value {
    let run = run_for(fx, cutoff);
    apply(&run, &plan(&run).unwrap()).unwrap().summary()
}

fn unit<'a>(summary: &'a serde_json::Value, path: &Path) -> &'a serde_json::Value {
    summary["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["path"] == path.to_str().unwrap())
        .unwrap_or_else(|| panic!("no unit {} in {summary}", path.display()))
}

#[test]
fn expired_uses_content_mtime_for_age() {
    let fx = Fx::new("content-mtime");
    let edge = [
        fx.file("edge/before"),
        fx.file("edge/at"),
        fx.file("edge/after"),
    ];
    let meta = fx.file("meta/old");
    let cutoff = age();
    for (file, delta) in edge.iter().zip([-1, 0, 1]) {
        set_mtime(file, cutoff + delta);
    }
    set_mtime(&meta, cutoff - 5_000_000_000);
    fs::set_permissions(&meta, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(fx.root.join("meta/tmp"), b"y").unwrap();
    fs::remove_file(fx.root.join("meta/tmp")).unwrap();
    let summary = units_of(&fx, cutoff);
    let e = unit(&summary, &fx.root.join("edge"));
    assert_eq!(
        (e["files"].as_u64(), e["old_files"].as_u64()),
        (Some(3), Some(1))
    );
    assert_eq!(e["newest_content_ns"].as_i64(), Some(cutoff + 1));
    let m = unit(&summary, &fx.root.join("meta"));
    assert!(m["newest_content_ns"].as_i64().unwrap() < cutoff, "{m}");
    assert!(m["newest_metadata_ns"].as_i64().unwrap() > cutoff, "{m}");
    assert_eq!(m["old_files"], 1);
    assert_eq!(m["disposition"], "eligible", "{m}");
}

#[test]
fn expired_accounts_for_old_bytes_and_gaps() {
    let fx = Fx::new("accounting");
    let a = fx.file("elig/a");
    fs::write(&a, vec![7u8; 100_000]).unwrap();
    fs::hard_link(&a, fx.root.join("elig/a-link")).unwrap();
    init(&fx.root.join("held/repo"));
    fx.file("blind/ok");
    fx.file("blind/locked/x");
    let locked = fx.root.join("blind/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0)).unwrap();
    let cutoff = age();
    fx.file("mixed/recent");
    set_mtime(&fx.file("mixed/old"), cutoff - 5_000_000_000);
    let summary = units_of(&fx, cutoff);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    let e = unit(&summary, &fx.root.join("elig"));
    assert_eq!(e["disposition"], "eligible");
    assert_eq!(e["files"], 1, "hardlinks inside a unit count once: {e}");
    let bytes = e["bytes"].as_u64().unwrap();
    assert!(bytes >= 100_000);
    assert_eq!(
        (e["old_bytes"].as_u64(), e["eligible_bytes"].as_u64()),
        (Some(bytes), Some(bytes))
    );
    let h = unit(&summary, &fx.root.join("held"));
    assert!(
        h["disposition"].as_str().unwrap().starts_with("kept:"),
        "{h}"
    );
    assert!(
        h["bytes"].as_u64().unwrap() > 0 && h["eligible_bytes"] == 0,
        "{h}"
    );
    let b = unit(&summary, &fx.root.join("blind"));
    assert!(b["gaps"][0].as_str().unwrap().contains("locked"), "{b}");
    let m = unit(&summary, &fx.root.join("mixed"));
    assert!(
        m["old_bytes"].as_u64().unwrap() > 0 && m["eligible_bytes"] == 0,
        "{m}"
    );
    assert_eq!(m["files"], 2);
    let t = &summary["totals"];
    assert_eq!(t["eligible_bytes"].as_u64().unwrap(), bytes);
    assert_eq!(t["gap_units"], 1);
}

fn user_tmp_fixture(name: &str) -> (PathBuf, PathBuf) {
    let base = fs::canonicalize(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let stale = base.join("user-tmp/stale-dir");
    fs::create_dir_all(&stale).unwrap();
    let three_hours = Duration::from_secs(3 * 3600);
    let dir = fs::File::open(&stale).unwrap();
    dir.set_modified(SystemTime::now() - three_hours).unwrap();
    (base, stale)
}

#[test]
fn per_user_temp_root_is_swept_beside_tmp() {
    let (base, stale) = user_tmp_fixture("per-user-tmp");
    let sweep = |clean: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
        command.args(["scratch-sweep", "--expired", "--root", "system-tmp"]);
        command.args(["--min-hours", "1", "--path"]).arg(&stale);
        command.args(["--clean"].iter().take(usize::from(clean)));
        command
            .env("HOME", &base)
            .env("DISK_MAGICIAN_STATE_DIR", &base)
            .env("DISK_MAGICIAN_DELETION_LOG", base.join("deletions.log"))
            .env(
                "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
                base.join("user-tmp"),
            )
            .output()
            .unwrap()
    };
    let dry = sweep(false);
    assert_eq!(
        dry.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(body["report"]["would_remove"][0], stale.to_str().unwrap());
    assert!(stale.exists());
    let clean = sweep(true);
    assert_eq!(
        clean.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert!(!stale.exists());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn per_user_temp_root_is_indexed_under_its_own_key() {
    let (base, _) = user_tmp_fixture("per-user-index");
    let index = |root: &str| {
        Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args(["scratch-index", "refresh", "--root", root])
            .env("DISK_MAGICIAN_STATE_DIR", &base)
            .env(
                "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
                base.join("user-tmp"),
            )
            .output()
            .unwrap()
    };
    let out = index("user-tmp");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["root"], base.join("user-tmp").to_str().unwrap());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn lsof_var_alias_of_a_private_path_counts_as_open() {
    let fx = Fx::new("fake-lsof-private");
    // macOS lsof prints /var/... for sockets under /private/var/...
    let lsof = fake_lsof(&fx, "printf 'p1\\nn/var/folders/x/T/dir/sock\\n'\nexit 0");
    assert!(open_paths_with(Path::new("/private/var/folders/x/T/dir"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/private/var/folders/x/T/di"), &lsof).unwrap());
    assert!(!open_paths_with(Path::new("/private/var/folders/y/T/dir"), &lsof).unwrap());
}

fn user_tmp_sweep(base: &Path, args: &[&Path], clean: bool) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
    command.args(["scratch-sweep", "--expired", "--root", "system-tmp"]);
    command.args(["--min-hours", "1"]);
    command.args(["--clean"].iter().take(usize::from(clean)));
    for path in args {
        command.arg("--path").arg(path);
    }
    command
        .env("HOME", base)
        .env("DISK_MAGICIAN_STATE_DIR", base)
        .env("DISK_MAGICIAN_DELETION_LOG", base.join("deletions.log"))
        .env(
            "DISK_MAGICIAN_DARWIN_USER_TEMP_DIR_OVERRIDE",
            base.join("user-tmp"),
        )
        .output()
        .unwrap()
}

#[test]
fn a_path_outside_every_temp_root_rejects_the_whole_run_before_any_removal() {
    let (base, stale) = user_tmp_fixture("unmatched-path");
    let outside = base.join("elsewhere/dir");
    fs::create_dir_all(&outside).unwrap();
    let out = user_tmp_sweep(&base, &[&stale, &outside], true);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stale.exists(),
        "a matching path was removed before the unmatched one was rejected"
    );
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn a_symlinked_spelling_of_a_temp_root_still_selects_that_root() {
    let (base, stale) = user_tmp_fixture("alias-path");
    let alias = base.join("alias");
    std::os::unix::fs::symlink(base.join("user-tmp"), &alias).unwrap();
    let spelled = alias.join("stale-dir");
    let out = user_tmp_sweep(&base, &[&spelled], false);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["report"]["would_remove"][0], stale.to_str().unwrap());
    fs::remove_dir_all(&base).unwrap();
}

/// Clears the macOS user-immutable flag on drop so fixtures can be removed.
#[cfg(target_os = "macos")]
struct Unlock(Vec<PathBuf>);
#[cfg(target_os = "macos")]
impl Drop for Unlock {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = Command::new("chflags").arg("nouchg").arg(path).status();
        }
    }
}

/// `chflags uchg` makes rename and unlink fail with EPERM, as the system
/// `sunlnk` directories in the macOS per-user temp dir do.
#[cfg(target_os = "macos")]
#[test]
fn eperm_on_one_candidate_is_deferred_and_the_rest_are_removed() {
    let fx = Fx::new("eperm-candidate");
    fs::create_dir_all(fx.root.join("plain")).unwrap();
    fs::create_dir_all(fx.root.join("stuck")).unwrap();
    let locked_file = fx.file("nested/locked-file");
    let flag = |path: &Path| {
        assert!(Command::new("chflags")
            .arg("uchg")
            .arg(path)
            .status()
            .unwrap()
            .success())
    };
    flag(&fx.root.join("stuck"));
    flag(&locked_file);
    let _unlock = Unlock(vec![fx.root.join("stuck"), locked_file.clone()]);

    let mut run = clean_run(&fx, age());
    run.system_tmp = true;
    let report = sweep(&run).unwrap();

    assert_eq!(report.removed.len(), 1, "{:?}", report.summary());
    assert!(!fx.root.join("plain").exists());
    let reason = |name: &str| {
        let path = fx.root.join(name);
        report
            .deferred
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, r)| r.clone())
    };
    assert_eq!(
        reason("stuck").as_deref(),
        Some("deferred:permission-denied")
    );
    assert_eq!(
        reason("nested").as_deref(),
        Some("deferred:restored:permission-denied")
    );
    assert!(fx.root.join("stuck").exists() && locked_file.exists());
    assert!(report.complete(), "{:?}", report.summary());
    let stages = fx
        .root
        .join(format!(".diskm-expired-{}", unsafe { libc::geteuid() }));
    assert_eq!(
        fs::read_dir(stages).unwrap().count(),
        0,
        "leftover stage state"
    );
}

#[cfg(target_os = "macos")]
fn chflags(flag: &str, path: &Path) {
    assert!(Command::new("chflags")
        .arg(flag)
        .arg(path)
        .status()
        .unwrap()
        .success());
}

/// A refused deletion that already removed part of the tree must still leave
/// a deletion-log row for what is gone, and the unit is not counted removed.
#[cfg(target_os = "macos")]
#[test]
fn partial_deletion_before_eperm_is_logged_and_not_counted_removed() {
    let fx = Fx::new("eperm-partial");
    for n in 0..40 {
        fs::write(
            fx.file("part/keep").with_file_name(format!("plain-{n}")),
            vec![b'x'; 8192],
        )
        .unwrap();
    }
    let locked = fx.root.join("part/keep");
    chflags("uchg", &locked);
    let _unlock = Unlock(vec![locked.clone()]);

    let mut run = clean_run(&fx, age());
    run.system_tmp = true;
    let report = sweep(&run).unwrap();

    assert!(report.removed.is_empty(), "{:?}", report.summary());
    assert!(report.complete());
    let left = fs::read_dir(fx.root.join("part")).unwrap().count();
    eprintln!("entries left after the refused deletion: {left} of 41");
    let log = rows(&fx);
    if left < 41 {
        assert_eq!(log.len(), 1, "{log:?}");
        let cols: Vec<_> = log[0].split('\t').collect();
        assert_eq!(cols[2], "remove");
        assert!(cols[3].parse::<u64>().unwrap() > 0, "{log:?}");
        assert_eq!(cols[4], fx.root.join("part").to_str().unwrap());
    } else {
        assert!(
            log.is_empty(),
            "nothing was removed, nothing to log: {log:?}"
        );
    }
}

/// A run that died after logging the partial deletion and before restoring is
/// resumed by the next run; the row is logged once, not twice.
#[cfg(target_os = "macos")]
#[test]
fn resumed_partial_deletion_logs_its_row_once() {
    let fx = Fx::new("eperm-resume");
    let nonce = format!("{}-1", dead_pid());
    let dir = fx.root.join(".diskm-expired");
    let item = dir.join(&nonce).join("item");
    fs::create_dir_all(&item).unwrap();
    fs::write(item.join("locked"), b"x").unwrap();
    let locked = item.join("locked");
    chflags("uchg", &locked);
    let _unlock = Unlock(vec![locked]);
    let info = fs::symlink_metadata(&item).unwrap();
    let original = fx.root.join("part");
    let intent = Intent {
        state: "deleting".into(),
        original: "part".into(),
        device: info.dev(),
        inode: info.ino(),
        newest: 0,
        bytes: 1 << 20,
        row: format!(
            "2026-11-22T00:00:00Z\tdiskm-expired\tremove\t1024\t{}\t{nonce}\n",
            original.display()
        ),
    };
    for round in 0..2 {
        if round == 1 {
            // The crash again: the remainder goes back into the stage.
            fs::create_dir_all(dir.join(&nonce)).unwrap();
            fs::rename(&original, &item).unwrap();
        }
        let intent_file = dir.join(format!("{nonce}.intent"));
        fs::write(intent_file, serde_json::to_vec(&intent).unwrap()).unwrap();
        let report = sweep(&clean_run(&fx, age())).unwrap();
        assert!(report.removed.is_empty(), "{:?}", report.summary());
        assert!(original.join("locked").exists(), "{:?}", report.summary());
    }
    assert_eq!(rows(&fx).len(), 1, "{:?}", rows(&fx));
}
/// Negative control: a repository hidden in an unreadable directory may borrow
/// the lender, so the lender stays held and the report names that directory.
fn hidden_borrower_holds_lender(name: &str, link: fn(&Path, &Path, &Path)) {
    let fx = Fx::new(name);
    let (lender, bare) = lender_with_bare(&fx);
    let hidden = fx.root.join("hidden");
    link(&lender, &hidden, &fx.root);
    chmod(&hidden, 0o000);
    let _restore = RestorePerms(vec![hidden.clone()]);
    if fs::read_dir(&hidden).is_ok() {
        return;
    }
    fx.file("evidence/e");
    let cutoff = age();
    fx.file("fresh/f");
    let run = git_run(&fx, cutoff, Some(bare.clone()));
    let planned = plan(&run).unwrap();
    assert!(!planned.removals.contains(&fx.root.join("lender")));
    assert!(
        why(&planned, "incomplete-alternates-scan"),
        "{:?}",
        planned.kept
    );
    let report = apply(&run, &planned).unwrap().summary();
    let sources = unit(&report, &fx.root.join("lender"))["unreadable_sources"].clone();
    let named = sources
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s.as_str());
    assert!(
        named
            .clone()
            .any(|s| s.starts_with(hidden.to_str().unwrap())),
        "{sources}"
    );
    // Units held for unrelated reasons do not blame the unreadable directory.
    for other in ["fresh", "evidence"] {
        let unrelated = &unit(&report, &fx.root.join(other))["unreadable_sources"];
        assert!(unrelated.is_null(), "{other}: {report}");
    }
    assert_eq!(report["unreadable_sources"], sources, "{report}");
    let mut clean = git_run(&fx, cutoff, Some(bare));
    clean.clean = true;
    let swept = apply(&clean, &plan(&clean).unwrap()).unwrap();
    assert!(swept.removed.is_empty(), "{:?}", swept.removed);
    assert!(lender.exists());
}

#[test]
fn hidden_absolute_borrower_holds_lender_and_is_named() {
    hidden_borrower_holds_lender("hidden-abs", |lender, hidden, _| {
        init(&hidden.join("b"));
        borrow_from(&hidden.join("b/.git"), lender);
    });
}

#[test]
fn hidden_relative_borrower_holds_lender_and_is_named() {
    hidden_borrower_holds_lender("hidden-rel", |lender, hidden, _| {
        init(&hidden.join("b"));
        borrow_relative(&hidden.join("b/.git"), &lender.join(".git/objects"));
    });
}

#[test]
fn hidden_linked_worktree_holds_lender_and_is_named() {
    hidden_borrower_holds_lender("hidden-wt", |lender, hidden, _| {
        fs::create_dir_all(hidden).unwrap();
        git(
            lender,
            &[
                "worktree",
                "add",
                "-q",
                hidden.join("wt").to_str().unwrap(),
                "-b",
                "wt",
            ],
        );
    });
}

#[test]
fn fully_readable_run_reports_no_unreadable_sources() {
    let fx = Fx::new("no-sources");
    fx.file("plain/f");
    let report = units_of(&fx, age());
    let plain = unit(&report, &fx.root.join("plain"));
    assert!(plain["unreadable_sources"].is_null(), "{report}");
}

#[test]
fn mirrors_and_worldarchitect_unknown_are_umbrellas_judged_per_child() {
    let fx = Fx::new("umbrella-mirrors");
    fx.file("mirrors/stale-id/payload");
    init(&fx.root.join("mirrors/guarded-id/sub/repo"));
    fx.file("worldarchitect.ai/unknown/stale-x/payload");
    init(&fx.root.join("worldarchitect.ai/unknown/guarded-x/sub/repo"));
    let cutoff = age();
    fx.file("mirrors/fresh-id/recent");
    fx.file("worldarchitect.ai/unknown/fresh-x/recent");

    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    for (unit, why) in [
        ("mirrors/fresh-id", "kept:fresh"),
        ("worldarchitect.ai/unknown/fresh-x", "kept:fresh"),
        ("mirrors/guarded-id", "kept:protected-descendant"),
        (
            "worldarchitect.ai/unknown/guarded-x",
            "kept:protected-descendant",
        ),
    ] {
        assert!(
            kept(&planned, &fx.root.join(unit))
                .unwrap()
                .starts_with(why),
            "{unit}"
        );
    }
    let report = apply(&run, &planned).unwrap();
    let mut removed: Vec<PathBuf> = report.removed.iter().map(|(p, _)| p.clone()).collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            fx.root.join("mirrors/stale-id"),
            fx.root.join("worldarchitect.ai/unknown/stale-x"),
        ]
    );
    assert!(fx.root.join("mirrors/fresh-id/recent").exists());
    assert!(fx.root.join("mirrors/guarded-id/sub/repo/.git").exists());
    assert!(fx
        .root
        .join("worldarchitect.ai/unknown/fresh-x/recent")
        .exists());
    assert!(fx
        .root
        .join("worldarchitect.ai/unknown/guarded-x/sub/repo/.git")
        .exists());
}

fn mtime_of(path: &Path) -> i64 {
    let m = fs::symlink_metadata(path).unwrap();
    m.mtime() * 1_000_000_000 + m.mtime_nsec()
}

#[test]
fn expired_removes_old_content_despite_recent_metadata() {
    let fx = Fx::new("old-content-new-ctime");
    let file = fx.file("u/sub/f");
    let cutoff = age();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir(fx.root.join("u/new-empty-dir")).unwrap();
    let report = sweep(&clean_run(&fx, cutoff)).unwrap();
    assert!(!fx.root.join("u").exists(), "{:?}", report.deferred);
    assert_eq!(rows(&fx).len(), 1);
}

#[test]
fn expired_recent_regular_file_anywhere_keeps_the_unit() {
    let fx = Fx::new("recent-file-anywhere");
    fx.file("u/a/old");
    fx.file("u/b/c/old");
    let cutoff = age();
    let fresh = fx.file("u/b/c/d/fresh");
    let dir = fresh.parent().unwrap();
    for d in [dir, dir.parent().unwrap()] {
        set_mtime(d, cutoff - 5_000_000_000);
    }
    let plan = planned(&fx, cutoff);
    assert!(plan.removals.is_empty(), "{:?}", plan.removals);
    assert_eq!(kept(&plan, &fx.root.join("u")), Some("kept:fresh"));
}

#[test]
fn expired_unit_without_regular_files_keeps_metadata_age() {
    let fx = Fx::new("no-regular-files");
    fs::create_dir_all(fx.root.join("u/empty")).unwrap();
    let cutoff = age();
    fs::create_dir(fx.root.join("u/new")).unwrap();
    assert_eq!(
        kept(&planned(&fx, cutoff), &fx.root.join("u")),
        Some("kept:fresh")
    );
}

#[test]
fn expired_write_restoring_old_mtime_between_plan_and_stage_defers() {
    let fx = Fx::new("restored-mtime-before-stage");
    let file = fx.file("u/f");
    let cutoff = age();
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals, vec![fx.root.join("u")]);
    let old = mtime_of(&file);
    fs::write(&file, b"rewritten").unwrap();
    set_mtime(&file, old);
    let report = apply(&run, &planned).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"rewritten");
    assert_eq!(
        report.deferred,
        vec![(fx.root.join("u"), "deferred:changed".into())]
    );
}

#[test]
fn expired_descendant_added_or_replaced_after_plan_defers() {
    for replace in [false, true] {
        let fx = Fx::new(if replace {
            "replaced-after-plan"
        } else {
            "added-after-plan"
        });
        fx.file("u/sub/f");
        let outside = fx.root.parent().unwrap().join(format!("{}-new", now_ns()));
        let cutoff = age();
        let run = clean_run(&fx, cutoff);
        let planned = plan(&run).unwrap();
        assert_eq!(planned.removals, vec![fx.root.join("u")]);
        let sub = fx.root.join("u/sub");
        let old = mtime_of(&sub);
        fs::write(&outside, b"new").unwrap();
        set_mtime(&outside, cutoff - 5_000_000_000);
        let target = sub.join(if replace { "f" } else { "g" });
        fs::rename(&outside, &target).unwrap();
        set_mtime(&sub, old);
        let report = apply(&run, &planned).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            report.deferred,
            vec![(fx.root.join("u"), "deferred:changed".into())]
        );
    }
}

#[test]
fn expired_staged_write_restoring_old_mtime_restores() {
    let fx = Fx::new("restored-mtime-staged");
    fx.file("u/f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.after_stage = Box::new(|_, item| {
        let f = item.join("f");
        let old = mtime_of(&f);
        fs::write(&f, b"rewritten").unwrap();
        set_mtime(&f, old);
    });
    let report = sweep(&run).unwrap();
    assert_eq!(fs::read(fx.root.join("u/f")).unwrap(), b"rewritten");
    assert_eq!(
        report.deferred,
        vec![(fx.root.join("u"), "deferred:restored:fresh-content".into())]
    );
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_staged_top_level_file_write_restoring_old_mtime_restores() {
    let fx = Fx::new("restored-mtime-staged-file");
    fx.file("f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    run.hooks.after_stage = Box::new(|_, item| {
        let old = mtime_of(item);
        fs::write(item, b"rewritten").unwrap();
        set_mtime(item, old);
    });
    let report = sweep(&run).unwrap();
    assert_eq!(fs::read(fx.root.join("f")).unwrap(), b"rewritten");
    assert_eq!(
        report.deferred,
        vec![(fx.root.join("f"), "deferred:restored:fresh-content".into())]
    );
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_top_level_file_write_restoring_old_mtime_before_rename_defers() {
    let fx = Fx::new("restored-mtime-before-rename");
    let file = fx.file("f");
    let cutoff = age();
    let mut run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    assert_eq!(planned.removals, vec![file.clone()]);
    let once = std::sync::atomic::AtomicBool::new(true);
    run.hooks.open = Box::new(move |paths| {
        if once.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let old = mtime_of(paths[0]);
            fs::write(paths[0], b"rewritten").unwrap();
            set_mtime(paths[0], old);
        }
        Ok(false)
    });
    let report = apply(&run, &planned).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"rewritten");
    assert_eq!(report.deferred, vec![(file, "deferred:changed".into())]);
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_recovery_restores_a_downtime_write_with_old_mtime() {
    let fx = Fx::new("restored-mtime-recovery");
    let (item, nonce) = stage(&fx, dead_pid(), "deleting", "late", true);
    let old = mtime_of(&item.join("f"));
    set_newest(&fx, &nonce, now_ns());
    std::thread::sleep(Duration::from_millis(50));
    fs::write(item.join("f"), b"authored while down").unwrap();
    set_mtime(&item.join("f"), old);
    let cutoff = age();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert_eq!(
        fs::read(fx.root.join("late/f")).unwrap(),
        b"authored while down"
    );
    assert!(rows(&fx).is_empty());
}

fn future_dated_unit(fx: &Fx) -> i64 {
    fx.file("u/old");
    fs::create_dir(fx.root.join("u/later")).unwrap();
    set_mtime(&fx.root.join("u/later"), now_ns() + 86_400_000_000_000);
    age()
}

#[test]
fn expired_future_dated_dir_with_write_after_plan_is_preserved() {
    let fx = Fx::new("future-dir-after-plan");
    let run = clean_run(&fx, future_dated_unit(&fx));
    let planned = plan(&run).unwrap();
    fs::write(fx.root.join("u/fresh"), b"new").unwrap();
    apply(&run, &planned).unwrap();
    assert_eq!(fs::read(fx.root.join("u/fresh")).unwrap(), b"new");
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_future_dated_dir_with_write_after_staging_is_preserved() {
    let fx = Fx::new("future-dir-after-stage");
    let mut run = clean_run(&fx, future_dated_unit(&fx));
    run.hooks.after_stage = Box::new(|_, item| fs::write(item.join("fresh"), b"new").unwrap());
    sweep(&run).unwrap();
    // Never staged (so no write lands) or restored with the write: either way kept.
    assert!(fx.root.join("u/old").exists());
    let fresh = fx.root.join("u/fresh");
    assert!(!fresh.exists() || fs::read(&fresh).unwrap() == b"new");
    assert!(rows(&fx).is_empty());
}

#[test]
fn expired_future_dated_dir_with_write_during_recovery_is_preserved() {
    let fx = Fx::new("future-dir-recovery");
    let cutoff = future_dated_unit(&fx);
    let mut run = clean_run(&fx, cutoff);
    run.hooks.crash = Box::new(|point| point == "staged");
    let _ = sweep(&run);
    let dir = fx.root.join(".diskm-expired");
    let mut fresh = fx.root.join("u/fresh");
    for entry in fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(nonce) = name.strip_suffix(".intent") {
            // Interrupted mid-deletion, as finish() leaves it, by a now-dead process.
            let mut intent: Intent =
                serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            intent.state = "deleting".into();
            fs::write(entry.path(), serde_json::to_vec(&intent).unwrap()).unwrap();
            let dead = nonce.replacen(
                &format!("{}-", std::process::id()),
                &format!("{}-", dead_pid()),
                1,
            );
            fs::rename(dir.join(nonce), dir.join(&dead)).unwrap();
            fs::rename(entry.path(), dir.join(format!("{dead}.intent"))).unwrap();
            fresh = dir.join(dead).join("item/fresh");
        }
    }
    fs::write(&fresh, b"new").unwrap();
    sweep(&clean_run(&fx, cutoff)).unwrap();
    assert_eq!(fs::read(fx.root.join("u/fresh")).unwrap(), b"new");
    assert!(rows(&fx).is_empty());
}

/// A hardlinked file rewritten (old mtime restored) while the plan walk is
/// between its two links: the walk saw one link stale and the other changed.
#[test]
fn expired_hardlink_rewritten_mid_walk_is_kept() {
    let fx = Fx::new("hardlink-mid-walk");
    let probe = fx.root.join("atime-probe");
    fs::create_dir(&probe).unwrap();
    set_mtime(&probe, now_ns() - 10_000_000_000);
    let at = |p: &Path| {
        fs::metadata(p)
            .map(|m| (m.atime(), m.atime_nsec()))
            .unwrap()
    };
    let before = at(&probe);
    fs::read_dir(&probe).unwrap().for_each(drop);
    if at(&probe) == before {
        return; // directory reads leave no atime (noatime, APFS): no sync point
    }
    fs::remove_dir(&probe).unwrap();
    let u = fx.root.join("u");
    fs::create_dir(&u).unwrap();
    // Names whose directory order puts the slow subdirectory between the links.
    let (a, q, b) = (0..)
        .map(|i| {
            (
                u.join(format!("a{i}")),
                u.join(format!("q{i}")),
                u.join(format!("b{i}")),
            )
        })
        .find(|(a, q, b)| {
            fs::write(a, b"x").unwrap();
            fs::hard_link(a, b).unwrap();
            fs::create_dir(q).unwrap();
            let order: Vec<_> = fs::read_dir(&u)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            let at = |p: &PathBuf| order.iter().position(|o| o == p).unwrap();
            let fit = (at(a) < at(q)) == (at(q) < at(b));
            if !fit {
                for p in [a, b] {
                    fs::remove_file(p).unwrap();
                }
                fs::remove_dir(q).unwrap();
            }
            fit
        })
        .unwrap();
    for i in 0..20_000 {
        fs::write(q.join(i.to_string()), b"x").unwrap();
    }
    let cutoff = age();
    set_mtime(&q, cutoff - 10_000_000_000); // old atime: the walk's read_dir renews it
    let (old, link, dir) = (mtime_of(&a), a.clone(), q.clone());
    let writer = std::thread::spawn(move || {
        let (before, until) = (at(&dir), Instant::now() + Duration::from_secs(60));
        while at(&dir) == before {
            assert!(
                Instant::now() < until,
                "the walk never read the subdirectory"
            );
        }
        fs::write(&link, b"rewritten").unwrap();
        set_mtime(&link, old);
    });
    let run = clean_run(&fx, cutoff);
    let planned = plan(&run).unwrap();
    writer.join().unwrap();
    let report = apply(&run, &planned).unwrap();
    assert_eq!(fs::read(&b).unwrap(), b"rewritten", "{:?}", report.deferred);
    assert!(rows(&fx).is_empty());
}
