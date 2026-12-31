use super::*;

#[test]
fn growth_or_missing_capacity_preempts_backoff() {
    assert!(!rescan_early(Some(100), Some(96), 9));
    assert!(rescan_early(Some(100), Some(95), 9));
    assert!(rescan_early(Some(100), Some(99), 1));
    assert!(!rescan_early(Some(100), Some(100), 0));
    assert!(rescan_early(Some(100), Some(99), 0));
    assert!(!rescan_early(Some(100), Some(110), u64::MAX));
    assert!(rescan_early(Some(100), None, 100));
    assert!(rescan_early(None, Some(100), 100));
}

#[test]
fn scan_delay_backs_off_with_scan_cost_and_caps_near_budget() {
    use std::time::Duration;

    assert_eq!(
        scan_delay(Duration::ZERO, 0, 100),
        Duration::from_millis(200)
    );
    assert_eq!(
        scan_delay(Duration::from_millis(100), 0, 100),
        Duration::from_millis(1200)
    );
    assert_eq!(
        scan_delay(Duration::from_secs(1), 0, 100),
        Duration::from_secs(6)
    );
    assert_eq!(
        scan_delay(Duration::from_millis(100), 899, 1000),
        Duration::from_millis(1200)
    );
    assert_eq!(
        scan_delay(Duration::from_secs(1), 900, 1000),
        Duration::from_secs(1)
    );

    let budget = u64::MAX;
    let cap_at = budget - budget / 10;
    assert_eq!(
        scan_delay(Duration::from_millis(100), cap_at - 1, budget),
        Duration::from_millis(1200)
    );
    assert_eq!(
        scan_delay(Duration::from_millis(100), cap_at, budget),
        Duration::from_secs(1)
    );
}

#[test]
fn disappearing_fixture_still_counts_siblings_and_requires_root() {
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("accounting-{}", std::process::id()));
    let fixture = root.join("fixture");
    fs::create_dir_all(&fixture).unwrap();
    fs::write(root.join("output"), [1; 8192]).unwrap();
    let size = measure_tree(&root, |path| {
        if path == fixture {
            fs::remove_dir(path).unwrap();
        }
    })
    .unwrap();
    assert!(size >= 8192);
    assert!(!fixture.exists());
    fs::remove_dir_all(&root).unwrap();
    assert_eq!(
        allocated_tree(&root).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn sparse_file_budget_uses_allocated_bytes_not_apparent_length() {
    use std::os::unix::fs::MetadataExt;
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("accounting-sparse-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let file = root.join("sparse");
    fs::File::create(&file)
        .unwrap()
        .set_len(2 * 1024 * 1024)
        .unwrap();
    let usage = allocated_tree_usage(&root, None).unwrap();
    let metadata = fs::metadata(&file).unwrap();
    assert_eq!(metadata.len(), 2 * 1024 * 1024);
    assert_eq!(usage.budget_bytes, metadata.blocks() * 512);
    assert_eq!(usage.physical_bytes, 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hardlinks_are_charged_once_and_receive_no_physical_credit() {
    use std::os::unix::fs::MetadataExt;
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("accounting-hardlink-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let first = root.join("first");
    let second = root.join("second");
    fs::write(&first, [9; 8192]).unwrap();
    fs::hard_link(&first, &second).unwrap();
    let meta = fs::metadata(&first).unwrap();
    let usage = allocated_tree_usage(&root, None).unwrap();
    assert_eq!(usage.budget_bytes, meta.blocks() * 512);
    assert_eq!(usage.physical_bytes, 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn external_hardlink_receives_no_physical_credit() {
    use std::os::unix::fs::MetadataExt;
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!(
            "accounting-external-hardlink-{}",
            std::process::id()
        ));
    fs::create_dir_all(&root).unwrap();
    let outside = root.with_extension("outside");
    let inside = root.join("inside");
    fs::write(&inside, [7; 8192]).unwrap();
    fs::hard_link(&inside, &outside).unwrap();
    let usage = allocated_tree_usage(&root, None).unwrap();
    let meta = fs::metadata(&inside).unwrap();
    assert_eq!(usage.budget_bytes, meta.blocks() * 512);
    assert_eq!(usage.physical_bytes, 0);
    fs::remove_dir_all(&root).unwrap();
    fs::remove_file(outside).unwrap();
}

#[test]
fn optional_sibling_record_file_counts_toward_budget_and_physical_usage() {
    use std::os::unix::fs::MetadataExt;

    let base = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("accounting-record-{}", std::process::id()));
    let record = root.with_file_name(format!(
        "{}.records.jsonl",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("output"), [1; 8192]).unwrap();
    assert!(
        !record.exists(),
        "record channel is opt-in and not precreated"
    );
    let without_record = allocated_tree_usage(&root, None).unwrap();
    fs::write(&record, b"{\"event\":\"producer\"}\n").unwrap();
    let usage = allocated_tree_usage(&root, Some(&record)).unwrap();
    let output_meta = fs::metadata(root.join("output")).unwrap();
    let record_meta = fs::metadata(&record).unwrap();
    assert!(usage.budget_bytes >= without_record.budget_bytes + record_meta.len());
    assert_eq!(
        usage.physical_bytes,
        output_meta.blocks().saturating_mul(512) + record_meta.blocks().saturating_mul(512)
    );
    fs::remove_file(record).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn browser_profile_and_record_file_share_bundle_budget() {
    use std::os::unix::fs::MetadataExt;

    let base = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!("accounting-browser-{}-bundle", std::process::id()));
    let record = root.with_file_name(format!(
        "{}.records.jsonl",
        root.file_name().unwrap().to_string_lossy()
    ));
    let profile = root.with_file_name(format!(
        "{}.browser-profile",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("output"), [1; 4096]).unwrap();
    assert!(
        !profile.exists(),
        "browser profile is lazy until the child uses it"
    );
    fs::write(&record, b"{\"event\":\"producer\"}\n").unwrap();
    fs::create_dir_all(profile.join("Default/Network")).unwrap();
    fs::write(profile.join("Default/Network/Cookies"), [2; 32 * 1024]).unwrap();

    let usage = allocated_tree_usage(&root, Some(&record)).unwrap();
    let output_meta = fs::metadata(root.join("output")).unwrap();
    let record_meta = fs::metadata(&record).unwrap();
    let cookie_meta = fs::metadata(profile.join("Default/Network/Cookies")).unwrap();
    assert!(usage.budget_bytes >= output_meta.len() + record_meta.len() + cookie_meta.len());
    assert_eq!(
        usage.physical_bytes,
        output_meta.blocks().saturating_mul(512)
            + record_meta.blocks().saturating_mul(512)
            + cookie_meta.blocks().saturating_mul(512)
    );
    fs::remove_file(record).unwrap();
    fs::remove_dir_all(profile).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn browser_profile_symlink_is_rejected() {
    use std::os::unix::fs::symlink;

    let base = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!(
        "accounting-browser-symlink-{}-bundle",
        std::process::id()
    ));
    let target = base.join(format!("accounting-browser-target-{}", std::process::id()));
    let profile = root.with_file_name(format!(
        "{}.browser-profile",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("Cookies"), [2; 32 * 1024]).unwrap();
    symlink(&target, &profile).unwrap();

    assert!(
        allocated_tree_usage(&root, None).is_err(),
        "profile traversal must fail closed on a symlink"
    );
    fs::remove_file(profile).unwrap();
    fs::remove_dir_all(target).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn mixed_output_is_identified_without_moving_files() {
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("mixed-{}", std::process::id()));
    fs::create_dir_all(root.join("Default/Network")).unwrap();
    let db = root.join("Default/Network/Cookies");
    let log = root.join("events.jsonl");
    fs::write(&db, b"browser").unwrap();
    fs::write(&log, b"{}\n").unwrap();
    assert_eq!(
        allocated_tree_usage(&root, None).unwrap().channels(),
        serde_json::json!({"record":false,"profile":false,"misplaced_record":true,"misplaced_profile":true})
    );
    assert!(db.exists() && log.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn split_counts_shared_blocks_once_and_excludes_intermediates_from_handoff() {
    let dir = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("split-{}", std::process::id()));
    let root = dir.join("proof");
    let build = dir.join("objects");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir(&build).unwrap();
    let proof = root.join("result");
    fs::write(&proof, b"proof").unwrap();
    fs::hard_link(&proof, build.join("link")).unwrap();
    let artifact = build.join("large");
    fs::File::create(&artifact)
        .unwrap()
        .set_len(11_000_000)
        .unwrap();
    let inode = build.metadata().unwrap().ino();
    let measure = || measure_tree_usage_with(&root, None, Some((&build, inode)), &mut |_| {});
    let usage = measure().unwrap();
    assert_eq!(usage.apparent_bytes, 5);
    assert_eq!(
        usage.budget_bytes,
        (proof.metadata().unwrap().blocks() + artifact.metadata().unwrap().blocks()) * 512
    );
    fs::rename(&build, dir.join("original")).unwrap();
    assert!(measure().is_err());
    fs::create_dir(&build).unwrap();
    assert!(measure().is_err());
    fs::remove_dir_all(dir).unwrap();
}
