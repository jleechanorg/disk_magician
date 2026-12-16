use serde_json::Value;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "diskm-home-clean-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap()
        ));
        fs::create_dir(&base).unwrap();
        for name in ["home", "state", "outside"] {
            fs::create_dir(base.join(name)).unwrap();
        }
        fs::write(base.join("config.json"), "{}").unwrap();
        Self(base)
    }
    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
    fn run(&self, paths: &[&Path], args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_diskm"));
        c.arg("home-clean")
            .env("HOME", self.home())
            .env("DISK_MAGICIAN_STATE_DIR", self.0.join("state"))
            .env("DISK_MAGICIAN_CONFIG", self.0.join("config.json"))
            .env("DISK_MAGICIAN_DELETION_LOG", self.0.join("deletions.log"));
        for p in paths {
            c.arg("--path").arg(p);
        }
        c.args(args).output().unwrap()
    }
    fn stale(&self, name: &str) -> PathBuf {
        let p = self.home().join(name);
        fs::create_dir_all(&p).unwrap();
        let f = p.join("finished.log");
        fs::write(&f, b"finished").unwrap();
        for x in [&f, &p] {
            fs::File::open(x)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(10 * 86400))
                .unwrap();
        }
        p
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn report(o: Output) -> Value {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}
#[test]
fn preview_then_clean_only_the_requested_directory() {
    let f = Fixture::new();
    let other = f.stale("elsewhere");
    for name in ["old-paper", "trial/grades"] {
        let p = f.stale(name);
        let preview = report(f.run(&[&p], &["--min-hours", "12"]));
        assert!(p.exists());
        assert_eq!(preview["report"]["would_remove"], serde_json::json!([p]));
        let result = report(f.run(&[&p], &["--min-hours", "12", "--clean"]));
        assert_eq!(result["report"]["removed"].as_array().unwrap().len(), 1);
        assert!(!p.exists());
        assert!(other.join("finished.log").exists());
        assert!(fs::read_to_string(f.0.join("deletions.log"))
            .unwrap()
            .contains(p.to_str().unwrap()));
    }
}
#[test]
fn rejects_broad_and_ambiguous_targets() {
    let f = Fixture::new();
    let p = f.stale("paper");
    let q = f.stale("other");
    let link = f.home().join("link");
    symlink(&p, &link).unwrap();
    let hidden = f.stale(".secret");
    for paths in [
        vec![],
        vec![p.as_path(), q.as_path()],
        vec![&f.home()],
        vec![&f.0.join("outside")],
        vec![Path::new("paper")],
        vec![&link],
        vec![&hidden],
        vec![&f.home().join("missing")],
        vec![&f.stale("memory/logs")],
        vec![&f.home().join("other/../paper")],
    ] {
        assert!(!f.run(&paths, &["--clean"]).status.success(), "{paths:?}");
    }
    assert!(!f
        .run(&[&p], &["--root", "system-tmp", "--clean"])
        .status
        .success());
    assert!(p.exists() && q.exists() && hidden.exists());
}
#[test]
fn respects_content_protection_and_open_files() {
    let f = Fixture::new();
    for name in ["memory", "MEMORY.md", "data.sqlite3", "cache.db", ".git"] {
        let p = f.stale(&format!("case-{name}"));
        let file = p.join(name);
        fs::write(&file, "preserve").unwrap();
        for x in [&file, &p] {
            fs::File::open(x)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(10 * 86400))
                .unwrap();
        }
        f.run(&[&p], &["--clean"]);
        assert!(file.exists(), "{name}");
    }
    let p = f.stale("fresh");
    fs::write(p.join("new"), "new").unwrap();
    f.run(&[&p], &["--clean"]);
    assert!(p.exists());
    let p = f.stale("busy");
    let _open = fs::File::open(p.join("finished.log")).unwrap();
    f.run(&[&p], &["--clean"]);
    assert!(p.exists());
    let p = f.stale("held");
    fs::write(
        f.0.join("state/evidence-holds.json"),
        serde_json::to_vec(&serde_json::json!({p.to_str().unwrap():"manual: test"})).unwrap(),
    )
    .unwrap();
    f.run(&[&p], &["--clean"]);
    assert!(p.exists());
}

#[test]
fn does_not_follow_aliased_ancestors_or_cross_git_boundaries() {
    let f = Fixture::new();
    let p = f.stale("parent/paper");
    let link = f.home().join("alias");
    symlink(p.parent().unwrap(), &link).unwrap();
    f.run(&[&link.join("paper")], &["--clean"]);
    assert!(p.join("finished.log").exists());
    fs::create_dir(f.home().join("parent/.git")).unwrap();
    f.run(&[&p], &["--clean"]);
    assert!(p.join("finished.log").exists());
    let nested = f.stale("other/nested/.git");
    f.run(&[&f.home().join("other")], &["--clean"]);
    assert!(nested.join("finished.log").exists());
}

#[test]
fn never_sweeps_a_sibling_or_follows_a_child_link() {
    let f = Fixture::new();
    let p = f.stale("selected");
    let sibling = f.stale("keep");
    symlink(&sibling, p.join("points-out")).unwrap();
    f.run(&[&p], &["--clean"]);
    assert!(sibling.join("finished.log").exists());
    let p = f.stale("stateful");
    fs::write(f.0.join("state/evidence-holds.json"), b"not json").unwrap();
    f.run(&[&p], &["--clean"]);
    assert!(p.exists());
}

#[test]
fn refuses_unsafe_staging_and_invalid_lease_data() {
    let f = Fixture::new();
    let p = f.stale("paper");
    symlink(
        f.0.join("outside"),
        f.home().join(".diskm-home-clean-expired"),
    )
    .unwrap();
    assert!(!f.run(&[&p], &["--clean"]).status.success());
    assert!(p.exists());
    assert_eq!(fs::read_dir(f.0.join("outside")).unwrap().count(), 0);
    let leases = f.0.join("state/worktree_leases");
    fs::create_dir_all(&leases).unwrap();
    fs::write(leases.join("broken.json"), "invalid").unwrap();
    let result = report(f.run(&[&p], &[]));
    assert_eq!(result["report"]["would_remove"], serde_json::json!([]));
}
