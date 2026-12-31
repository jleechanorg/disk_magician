use super::*;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn missing_lease_is_reported_without_making_the_sweep_partial() {
    assert!(!incomplete_reason("deferred:lease-unavailable"));
    assert!(incomplete_reason("incomplete:lease-record"));
}

static OBSERVED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counted_observation(_: &Path) {
    OBSERVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn candidates(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

#[test]
fn resume_hint_rotates_current_discovery_and_ignores_missing_or_stale_paths() {
    let mut paths = candidates(&["A", "B", "C"]);
    resume_order(&mut paths, Some(Path::new("B")));
    assert_eq!(paths, candidates(&["B", "C", "A"]));
    let unrotated = candidates(&["A", "B", "C"]);
    let mut paths = unrotated.clone();
    resume_order(&mut paths, None);
    assert_eq!(paths, unrotated);
    resume_order(&mut paths, Some(PathBuf::from("gone").as_path()));
    assert_eq!(paths, unrotated);
}

#[test]
fn resume_hint_checkpoint_round_trips_under_output_root() {
    let output_root =
        std::env::var_os("OUTPUT_ROOT").map_or_else(std::env::temp_dir, PathBuf::from);
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = output_root.join(format!(
        "scratch-resume-test-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("scratch-resume.json");

    crate::preview::write_checkpoint(&path, &Some("B")).unwrap();
    assert_eq!(read_resume_hint(&path), Some(PathBuf::from("B")));

    crate::preview::write_checkpoint(&path, &Option::<&str>::None).unwrap();
    assert_eq!(read_resume_hint(&path), None);
    fs::write(&path, b"invalid JSON").unwrap();
    assert_eq!(read_resume_hint(&path), None);
    let root = dir.join("scratch");
    for name in ["A", "B", "C"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    let mut run = Run::new(&root, fs::metadata(&root).unwrap().dev(), 0);
    run.holds = dir.join("unused-holds.json");
    run.resume_hint = Some(path.clone());
    run.deadline = Instant::now();
    assert!(plan(&run).unwrap().timed_out);
    assert_eq!(read_resume_hint(&path), Some(root.join("B")));
    run.deadline = Instant::now() + Duration::from_secs(10);
    let next = plan(&run).unwrap();
    assert!(!next.timed_out);
    assert_eq!(next.units[0]["path"], json!(root.join("B")));
    assert_eq!(fs::read(&path).unwrap(), b"null");
    let single = dir.join("single");
    fs::create_dir_all(single.join("A")).unwrap();
    run.root = single.clone();
    run.deadline = Instant::now();
    assert!(plan(&run).unwrap().timed_out);
    assert_eq!(read_resume_hint(&path), Some(single.join("A")));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scheduled_handoffs_follow_local_work_and_rotate_after_timeout() {
    let mut run = Run::new(Path::new("/scratch"), 0, 0);
    let paths = candidates(&["slow", "local", "next"]);
    let bytes = BTreeMap::from([
        (paths[0].clone(), 100),
        (paths[1].clone(), 1),
        (paths[2].clone(), 50),
    ]);
    for p in [&paths[0], &paths[2]] {
        run.scheduled.insert(p.clone(), None);
    }
    let mut first = paths.clone();
    order_removals(&run, &mut first, &bytes);
    assert_eq!(first, candidates(&["local", "slow", "next"]));
    let mut second = paths;
    resume_order(&mut second, Some(&first[2]));
    order_removals(&run, &mut second, &bytes);
    assert_eq!(second, candidates(&["local", "next", "slow"]));
}

#[test]
fn scheduled_manual_hold_is_measured_once_and_kept() {
    use serde_json::json;
    use std::time::Duration;

    let base = std::env::var_os("OUTPUT_ROOT").map_or_else(std::env::temp_dir, PathBuf::from);
    let dir = base.join(format!("scratch-hold-prefilter-{}", std::process::id()));
    let root = dir.join("scratch");
    let run_root = root.join("runs/2026/project");
    let held = run_root.join("held");
    let clear = run_root.join("clear");
    fs::create_dir_all(&held).unwrap();
    fs::create_dir_all(&clear).unwrap();
    fs::write(held.join("large"), [0; 4096]).unwrap();
    fs::write(clear.join("small"), b"ok").unwrap();
    let holds = dir.join("evidence-holds.json");
    fs::write(
        &holds,
        json!({held.to_string_lossy().to_string():"manual:operator"}).to_string(),
    )
    .unwrap();
    let resume = dir.join("resume.json");
    OBSERVED.store(0, std::sync::atomic::Ordering::Relaxed);
    let mut run = Run::new(&root, fs::metadata(&root).unwrap().dev(), 0);
    run.holds = holds;
    run.resume_hint = Some(resume);
    run.deadline = Instant::now() + Duration::from_secs(5);
    run.hooks.before_observe = Some(counted_observation);

    let plan = plan(&run).unwrap();
    assert_eq!(OBSERVED.load(std::sync::atomic::Ordering::Relaxed), 2);
    let unit = plan
        .units
        .iter()
        .find(|unit| unit["path"] == json!(held))
        .unwrap();
    assert_ne!(unit["measurement"], "skipped");
    assert!(unit["bytes"].as_u64().unwrap() >= 4096);
    assert!(plan
        .kept
        .contains(&(held, "kept:protected-subtree:pr-evidence".into())));
    fs::remove_dir_all(dir).unwrap();
}
