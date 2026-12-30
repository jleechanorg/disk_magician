use super::*;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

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
