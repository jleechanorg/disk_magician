use diskm_shadow::growth;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

fn temp_dir() -> PathBuf {
    let path = std::env::temp_dir().join(format!("diskm-growth-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn reports_positive_allocated_growth_and_baseline_age() {
    let temp = temp_dir();
    let home = temp.join("home");
    let state = temp.join("state");
    fs::create_dir_all(home.join("pr6-standalone")).unwrap();
    fs::write(home.join("pr6-standalone/result"), b"old").unwrap();
    let first = growth::run(&home, &state, UNIX_EPOCH + Duration::from_secs(1_000)).unwrap();
    assert_eq!(first["status"], "baseline_created");
    fs::write(home.join("pr6-standalone/result"), vec![7; 128 * 1024]).unwrap();
    let next = growth::run(&home, &state, UNIX_EPOCH + Duration::from_secs(1_600)).unwrap();
    assert_eq!(next["baseline_age_seconds"], 600);
    assert!(next["growth"].as_array().unwrap().iter().any(|row| {
        row["path"].as_str().unwrap().ends_with("pr6-standalone")
            && row["growth_bytes"].as_u64().unwrap() > 0
    }));
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn stale_baseline_is_reported_as_stale() {
    let temp = temp_dir();
    let home = temp.join("home");
    let state = temp.join("state");
    fs::create_dir_all(&home).unwrap();
    growth::run(&home, &state, UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    let report = growth::run(&home, &state, UNIX_EPOCH + Duration::from_secs(200_000)).unwrap();
    assert_eq!(report["baseline_fresh"], false);
    fs::remove_dir_all(temp).unwrap();
}
