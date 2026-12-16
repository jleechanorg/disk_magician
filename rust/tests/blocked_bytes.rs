use diskm_shadow::scratch_expired::{sweep, Hooks, Report, Run};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "diskm-blocked-bytes-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn unit(&self, name: &str, payload: &[u8]) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("payload"), payload).unwrap();
        dir
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn blocked(summary: &Value) -> &Value {
    &summary["blocked_bytes_by_reason"]
}

#[test]
fn blocked_totals_include_units_beyond_the_capped_path_list() {
    let units = (0..501)
        .map(|i| {
            json!({
                "path": format!("/scratch/unit-{i}"),
                "bytes": 4096,
                "eligible_bytes": 0,
                "disposition": "kept:fresh",
                "gaps": []
            })
        })
        .collect();
    let summary = Report {
        units,
        ..Report::default()
    }
    .summary();

    assert_eq!(summary["units"].as_array().unwrap().len(), 500);
    assert_eq!(summary["truncated"]["units"], 1);
    assert_eq!(blocked(&summary)["kept:fresh"], 501 * 4096);
    assert_eq!(
        summary["blocked_gib_by_reason"]["kept:fresh"],
        501.0 * 4096.0 / 1_073_741_824.0
    );
}

#[test]
fn eligible_and_removed_units_do_not_count_as_blocked() {
    let removed = PathBuf::from("/scratch/removed");
    let summary = Report {
        removed: vec![(removed.clone(), 8192)],
        units: vec![
            json!({
                "path": removed,
                "bytes": 8192,
                "eligible_bytes": 8192,
                "disposition": "eligible",
                "gaps": []
            }),
            json!({
                "path": "/scratch/still-eligible",
                "bytes": 4096,
                "eligible_bytes": 4096,
                "disposition": "eligible",
                "gaps": []
            }),
        ],
        ..Report::default()
    }
    .summary();

    assert_eq!(blocked(&summary), &json!({}));
}

#[test]
fn sweep_counts_final_open_file_and_fresh_reasons_not_planned_eligible_bytes() {
    let fx = Fixture::new();
    let open = fx.unit("open", b"open payload");
    let fresh = fx.unit("fresh", b"fresh payload");
    let removed = fx.unit("removed", b"removed payload");
    let fresh_file = fresh.join("payload");
    fs::OpenOptions::new()
        .write(true)
        .open(&fresh_file)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(30))
        .unwrap();

    let open_for_probe = open.clone();
    let mut run = Run::new(
        &fx.0,
        fs::metadata(&fx.0).unwrap().dev(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64
            + 1_000_000_000,
    );
    run.clean = true;
    run.system_tmp = true;
    run.paths = vec![open.clone(), fresh.clone(), removed.clone()];
    run.deadline = Instant::now() + Duration::from_secs(30);
    run.log = fx.0.join("deletions.log");
    run.holds = fx.0.join("holds.json");
    run.hooks = Hooks {
        open: Box::new(move |paths, _| Ok(paths.iter().any(|path| **path == open_for_probe))),
        ..Hooks::default()
    };

    let report = sweep(&run).unwrap();
    let summary = report.summary();
    let units = summary["units"].as_array().unwrap();
    let open_bytes = units
        .iter()
        .find(|unit| unit["path"] == open.to_string_lossy().as_ref())
        .unwrap()["bytes"]
        .as_u64()
        .unwrap();
    let fresh_bytes = units
        .iter()
        .find(|unit| unit["path"] == fresh.to_string_lossy().as_ref())
        .unwrap()["bytes"]
        .as_u64()
        .unwrap();

    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].0, removed);
    assert_eq!(
        report.deferred,
        vec![(open.clone(), "deferred:open-file".into())]
    );
    assert_eq!(report.kept.get("kept:fresh"), Some(&1));
    assert_eq!(blocked(&summary)["deferred:open-file"], open_bytes);
    assert_eq!(blocked(&summary)["kept:fresh"], fresh_bytes);
    assert_eq!(blocked(&summary).as_object().unwrap().len(), 2);
    assert_eq!(
        units
            .iter()
            .find(|unit| unit["path"] == open.to_string_lossy().as_ref())
            .unwrap()["eligible_bytes"],
        0
    );
}

#[test]
fn empty_directories_and_symlinks_have_no_regular_file_payload() {
    let fx = Fixture::new();
    let unit = fx.0.join("empty");
    fs::create_dir_all(unit.join("child")).unwrap();
    std::os::unix::fs::symlink("child", unit.join("alias")).unwrap();
    let mut run = Run::new(&fx.0, fs::metadata(&fx.0).unwrap().dev(), 0);
    run.holds = fx.0.join("absent.json");
    let summary = sweep(&run).unwrap().summary();
    assert_eq!(summary["blocked_bytes_by_reason"]["kept:fresh"], 0);
    assert_eq!(summary["units"][0]["files"], 0);
}
