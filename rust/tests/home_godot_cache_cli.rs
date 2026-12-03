use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    base: PathBuf,
    home: PathBuf,
    scratch: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let base = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "diskm-home-godot-{}-{}",
                std::process::id(),
                std::thread::current().name().unwrap_or("test")
            ));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let scratch = home.join("scratch");
        let state = home.join("state");
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&state).unwrap();
        Self {
            base,
            home,
            scratch,
            state,
        }
    }

    fn project(
        &self,
        name: &str,
        cache_files: &[(&str, bool)],
        dirty: bool,
        source: Option<&[u8]>,
        source_path: &str,
    ) -> (PathBuf, String) {
        let project = self.scratch.join(format!("wyrm-{name}/worldai_2d"));
        let imported = project.join(".godot/imported");
        fs::create_dir_all(&imported).unwrap();
        fs::write(project.join("project.godot"), "config_version=5\n").unwrap();
        fs::write(project.join(".gitignore"), ".godot/imported/\n").unwrap();
        if let Some(source) = source {
            let source_file = project.join(source_path);
            fs::create_dir_all(source_file.parent().unwrap()).unwrap();
            fs::write(source_file, source).unwrap();
        }
        fs::write(
            project.join("asset.png.import"),
            format!(
                "[remap]\ndest_files=[\"res://.godot/imported/asset-hash.ctex\"]\n[deps]\nsource_file=\"res://{source_path}\"\n"
            ),
        )
        .unwrap();
        fs::write(project.join("README.md"), "clean source\n").unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["config", "user.name", "Disk Magician test"]);
        git(
            &project,
            &["config", "user.email", "diskm-test@example.invalid"],
        );
        git(
            &project,
            &[
                "add",
                ".gitignore",
                "project.godot",
                "asset.png.import",
                "README.md",
            ],
        );
        if source_file_exists(&project, source_path) {
            git(&project, &["add", source_path]);
        }
        git(&project, &["commit", "-qm", "source"]);
        let head = git(&project, &["rev-parse", "HEAD"]).trim().to_owned();
        for (name, recent) in cache_files {
            fs::write(imported.join(name), b"generated").unwrap();
            touch(imported.join(name), !recent);
        }
        if dirty {
            fs::write(project.join("README.md"), "modified source\n").unwrap();
        }
        (imported, head)
    }

    fn configure(&self, entries: Vec<Value>) {
        let config = self.home.join(".config/disk-magician/config.json");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            config,
            json!({"home_godot_cache_candidates":entries}).to_string(),
        )
        .unwrap();
    }

    fn add_nested_project(&self, imported: &Path) -> String {
        let project = imported.parent().and_then(Path::parent).unwrap();
        let nested = project.join("assets/nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("project.godot"), "config_version=5\n").unwrap();
        fs::write(nested.join("asset.png"), b"nested project source").unwrap();
        fs::write(
            nested.join("asset.png.import"),
            "[remap]\ndest_files=[\"res://.godot/imported/nested-hash.ctex\"]\n[deps]\nsource_file=\"res://asset.png\"\n",
        )
        .unwrap();
        git(&project, &["add", "assets/nested"]);
        git(&project, &["commit", "-qm", "nested Godot project"]);
        git(&project, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    fn run(&self, clean: bool) -> Value {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskm"));
        command
            .env("HOME", &self.home)
            .env("DISK_MAGICIAN_STATE_DIR", &self.state)
            .env_remove("DISK_MAGICIAN_CONFIG")
            .env_remove("XDG_CONFIG_HOME")
            .args([
                "home-godot-cache",
                "--min-hours",
                "12",
                "--deadline-ms",
                "30000",
            ]);
        if clean {
            command.arg("--clean");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn source_file_exists(project: &Path, source_path: &str) -> bool {
    project.join(source_path).is_file()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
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

fn touch(path: PathBuf, old: bool) {
    if !old {
        return;
    }
    let output = Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success());
}

fn entry(path: &Path, head: &str) -> Value {
    json!({"path":path,"source_head":head})
}

#[test]
fn clean_removes_only_old_source_backed_idle_import_cache() {
    let fx = Fixture::new();
    let (eligible, eligible_head) = fx.project(
        "eligible",
        &[("asset-hash.ctex", false), ("asset-hash.md5", false)],
        false,
        Some(b"source asset"),
        "asset.png",
    );
    let (fresh, _fresh_head) = fx.project(
        "fresh",
        &[("asset-hash.ctex", true)],
        false,
        Some(b"source asset"),
        "asset.png",
    );
    let (dirty, dirty_head) = fx.project(
        "dirty",
        &[("asset-hash.ctex", false)],
        true,
        Some(b"source asset"),
        "asset.png",
    );
    let (unmatched, unmatched_head) = fx.project(
        "unmatched",
        &[
            ("historical-output.ctex", false),
            ("historical-output.md5", false),
        ],
        false,
        Some(b"source asset"),
        "asset.png",
    );
    let lfs = b"version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 11\n";
    let (lfs_cache, lfs_head) = fx.project(
        "lfs",
        &[("asset-hash.ctex", false)],
        false,
        Some(lfs),
        "asset.png",
    );
    let (missing, missing_head) = fx.project(
        "missing",
        &[("asset-hash.ctex", false)],
        false,
        None,
        "missing.png",
    );
    let target = fx.scratch.join("wyrm-link/worldai_2d");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("project.godot"), "config_version=5\n").unwrap();
    std::os::unix::fs::symlink(unmatched.parent().unwrap(), target.join(".godot")).unwrap();
    let linked_cache = target.join(".godot/imported");

    let (held, _) = fx.project(
        "held",
        &[("asset-hash.ctex", false)],
        false,
        Some(b"source asset"),
        "asset.png",
    );
    fs::write(
        fx.state.join("evidence-holds.json"),
        json!({held.to_str().unwrap(): "manual"}).to_string(),
    )
    .unwrap();
    fx.configure(vec![
        entry(&held, &"0".repeat(40)),
        entry(&eligible, &eligible_head),
        entry(&fresh, &"0".repeat(40)),
        entry(&dirty, &dirty_head),
        entry(&unmatched, &unmatched_head),
        entry(&lfs_cache, &lfs_head),
        entry(&missing, &missing_head),
        entry(&linked_cache, &unmatched_head),
    ]);

    let preview = fx.run(false);
    let report = &preview["report"];
    assert_eq!(
        disposition(report, &held),
        Some("kept:protected-subtree:pr-evidence")
    );
    assert!(
        report["would_remove"]
            .as_array()
            .unwrap()
            .contains(&json!(eligible)),
        "old source-backed cache should qualify: {report}"
    );
    assert!(
        !report["would_remove"]
            .as_array()
            .unwrap()
            .contains(&json!(fresh)),
        "fresh cache should be held: {report}"
    );
    assert!(
        disposition(report, &fresh) == Some("kept:fresh"),
        "fresh cache must skip expensive source Git/open validation: {report}"
    );
    assert!(
        !report["would_remove"]
            .as_array()
            .unwrap()
            .contains(&json!(linked_cache)),
        "cache beneath a symlink ancestor must be held: {report}"
    );
    let dispositions: Vec<_> = report["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|unit| {
            (
                unit["path"].as_str().unwrap(),
                unit["disposition"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(dispositions.iter().any(
        |(path, reason)| *path == dirty.to_str().unwrap() && reason.contains("source-changed")
    ));
    assert!(dispositions
        .iter()
        .any(|(path, reason)| *path == unmatched.to_str().unwrap()
            && reason.contains("unmatched-import")));
    assert!(dispositions
        .iter()
        .any(|(path, reason)| *path == lfs_cache.to_str().unwrap()
            && reason.contains("source-import-map-empty")));
    assert!(dispositions
        .iter()
        .any(|(path, reason)| *path == missing.to_str().unwrap()
            && reason.contains("source-import-map-empty")));
    assert!(dispositions
        .iter()
        .any(|(path, _)| *path == linked_cache.to_str().unwrap()));

    let applied = fx.run(true);
    assert!(
        applied["report"]["removed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[0] == json!(eligible)),
        "eligible cache was not removed: {applied}"
    );
    assert!(!eligible.exists());
    assert!(fresh.exists());
    assert!(dirty.exists());
    assert!(unmatched.exists());
    assert!(lfs_cache.exists());
    assert!(missing.exists());
    assert!(linked_cache.exists());
}

#[test]
fn nested_godot_import_sidecar_cannot_authorize_outer_cache_output() {
    let fx = Fixture::new();
    let (cache, _) = fx.project(
        "nested-collision",
        &[("nested-hash.ctex", false)],
        false,
        Some(b"root project source"),
        "asset.png",
    );
    let head = fx.add_nested_project(&cache);
    fx.configure(vec![entry(&cache, &head)]);

    let preview = fx.run(false);
    let report = &preview["report"];
    assert!(
        !report["would_remove"]
            .as_array()
            .unwrap()
            .contains(&json!(cache)),
        "nested project output must not authorize the parent cache: {report}"
    );
    assert!(
        report["units"].as_array().unwrap().iter().any(|unit| {
            unit["path"] == json!(cache) && unit["disposition"] == "kept:unmatched-import"
        }),
        "cache should be rejected when only a nested project maps its output: {report}"
    );
}

#[test]
fn configured_cache_parent_traversal_is_rejected() {
    let fx = Fixture::new();
    let (cache, head) = fx.project(
        "path-check",
        &[("asset-hash.ctex", false)],
        false,
        Some(b"source asset"),
        "asset.png",
    );
    let outside = fx
        .scratch
        .join("wyrm-path-check/../../outside/.godot/imported");
    fx.configure(vec![entry(&outside, &head)]);
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .env("HOME", &fx.home)
        .env("DISK_MAGICIAN_STATE_DIR", &fx.state)
        .env_remove("DISK_MAGICIAN_CONFIG")
        .env_remove("XDG_CONFIG_HOME")
        .args(["home-godot-cache"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid Wyrm Godot cache"));
    assert!(cache.exists());
}

#[test]
fn staged_godot_cache_is_restored_after_interrupted_apply() {
    let fx = Fixture::new();
    let (cache, head) = fx.project(
        "recovery",
        &[("asset-hash.ctex", false)],
        false,
        Some(b"source asset"),
        "asset.png",
    );
    let (root, device) = diskm_shadow::home_godot_cache::root(&fx.home).unwrap();
    let mut run = diskm_shadow::scratch_expired::Run::new(&root, device, i64::MAX);
    run.clean = true;
    run.home_cache_candidates = Some(vec![diskm_shadow::home_godot_cache::Candidate {
        path: cache.clone(),
        source_head: head,
    }]);
    run.deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    run.log = fx.state.join("deletions.log");
    run.holds = fx.state.join("evidence-holds.json");
    run.hooks.crash = Box::new(|point| point == "staged");
    let planned = diskm_shadow::scratch_expired::plan(&run).unwrap();
    assert!(
        planned.removals.contains(&cache),
        "home cache was not qualified: {:?}",
        planned.kept
    );
    assert!(diskm_shadow::scratch_expired::apply(&run, &planned).is_err());
    assert!(!cache.exists());

    let stages = root.join(".diskm-home-godot-expired");
    let intent = fs::read_dir(&stages)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "intent")
        })
        .unwrap();
    let stage = intent.with_extension("");
    let stem = intent.file_stem().unwrap().to_string_lossy();
    let (_, suffix) = stem.split_once('-').unwrap();
    let recovered_stem = format!("2147483647-{suffix}");
    fs::rename(&intent, stages.join(format!("{recovered_stem}.intent"))).unwrap();
    fs::rename(&stage, stages.join(&recovered_stem)).unwrap();
    // Enrollment may be withdrawn while the process is down. Recovery may
    // restore only to the exact original parent captured when it staged.
    run.home_cache_candidates = Some(vec![]);
    run.hooks.crash = Box::new(|_| false);
    let report =
        diskm_shadow::scratch_expired::apply(&run, &diskm_shadow::scratch_expired::Plan::default())
            .unwrap();
    assert!(cache.exists());
    assert!(
        report.deferred.iter().any(|(path, _)| path == &cache),
        "cache wasn't reported as restored"
    );
}

#[test]
fn staged_godot_cache_is_not_restored_into_replaced_parent() {
    let fx = Fixture::new();
    let (cache, head) = fx.project(
        "replaced-parent",
        &[("asset-hash.ctex", false)],
        false,
        Some(b"source asset"),
        "asset.png",
    );
    let parent = cache.parent().unwrap().to_path_buf();
    let (root, device) = diskm_shadow::home_godot_cache::root(&fx.home).unwrap();
    let mut run = diskm_shadow::scratch_expired::Run::new(&root, device, i64::MAX);
    run.clean = true;
    run.home_cache_candidates = Some(vec![diskm_shadow::home_godot_cache::Candidate {
        path: cache.clone(),
        source_head: head,
    }]);
    run.deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    run.log = fx.state.join("deletions.log");
    run.holds = fx.state.join("evidence-holds.json");
    run.hooks.crash = Box::new(|point| point == "staged");
    let planned = diskm_shadow::scratch_expired::plan(&run).unwrap();
    assert!(planned.removals.contains(&cache));
    assert!(diskm_shadow::scratch_expired::apply(&run, &planned).is_err());
    assert!(!cache.exists());

    let stages = root.join(".diskm-home-godot-expired");
    let intent = fs::read_dir(&stages)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "intent")
        })
        .unwrap();
    let stage = intent.with_extension("");
    let stem = intent.file_stem().unwrap().to_string_lossy();
    let (_, suffix) = stem.split_once('-').unwrap();
    let recovered_stem = format!("2147483647-{suffix}");
    fs::rename(&intent, stages.join(format!("{recovered_stem}.intent"))).unwrap();
    fs::rename(&stage, stages.join(&recovered_stem)).unwrap();

    run.home_cache_candidates = Some(vec![]);
    run.hooks.crash = Box::new(|_| false);
    let recovered_intent = stages.join(format!("{recovered_stem}.intent"));
    let original_record: Value =
        serde_json::from_slice(&fs::read(&recovered_intent).unwrap()).unwrap();
    let mut missing_identity = original_record.clone();
    missing_identity["parent_identity"] = Value::Null;
    fs::write(
        &recovered_intent,
        serde_json::to_vec(&missing_identity).unwrap(),
    )
    .unwrap();
    let missing =
        diskm_shadow::scratch_expired::apply(&run, &diskm_shadow::scratch_expired::Plan::default())
            .unwrap();
    assert!(
        !cache.exists(),
        "missing identity must not authorize restore"
    );
    assert!(missing
        .deferred
        .iter()
        .any(|(path, reason)| { path == &cache && reason.contains("restore-parent-identity") }));
    assert!(stages.join(&recovered_stem).join("item").exists());

    fs::write(
        &recovered_intent,
        serde_json::to_vec(&original_record).unwrap(),
    )
    .unwrap();
    // Keep the old directory alive under another name so the filesystem cannot
    // recycle its inode for this replacement.
    fs::rename(&parent, parent.with_file_name(".godot-retired")).unwrap();
    fs::create_dir(&parent).unwrap();
    let report =
        diskm_shadow::scratch_expired::apply(&run, &diskm_shadow::scratch_expired::Plan::default())
            .unwrap();
    assert!(
        !cache.exists(),
        "must not restore into a replacement parent"
    );
    assert!(
        report
            .deferred
            .iter()
            .any(|(path, reason)| { path == &cache && reason.contains("restore-parent-identity") }),
        "replacement parent must be reported and stage retained: {}",
        report.summary()
    );
    assert!(stages.join(recovered_stem).join("item").exists());
}

fn disposition<'a>(report: &'a Value, path: &Path) -> Option<&'a str> {
    report["units"].as_array()?.iter().find_map(|unit| {
        (unit["path"] == path.to_string_lossy().as_ref())
            .then(|| unit["disposition"].as_str())
            .flatten()
    })
}
