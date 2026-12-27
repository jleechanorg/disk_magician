//! PR text that links into the legacy home Scratch root must hold it.
use diskm_shadow::evidence_holds::{default_roots, extract};

#[test]
fn pr_links_into_home_scratch_are_held() {
    let dir = std::env::temp_dir().join(format!("diskm-home-holds-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("run1")).unwrap();
    // This binary holds one test, so no other thread reads the variable.
    std::env::set_var("DISK_MAGICIAN_HOME_SCRATCH_OVERRIDE", &dir);
    let held = extract("evidence: ~/scratch/run1/shot.png", &default_roots());
    let want = std::fs::canonicalize(&dir).unwrap().join("run1");
    assert!(held.iter().any(|p| p.starts_with(&want)), "{held:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
