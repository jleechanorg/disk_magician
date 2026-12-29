use super::*;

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
fn sparse_file_uses_apparent_bytes_for_budget_and_no_physical_credit() {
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
    let usage = allocated_tree_usage(&root).unwrap();
    assert!(usage.budget_bytes >= 2 * 1024 * 1024);
    assert_eq!(usage.physical_bytes, 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hardlinks_do_not_receive_physical_credit() {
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
    let usage = allocated_tree_usage(&root).unwrap();
    assert!(usage.budget_bytes >= meta.len() * 2);
    assert_eq!(usage.physical_bytes, 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn external_hardlink_receives_no_physical_credit() {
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
    let usage = allocated_tree_usage(&root).unwrap();
    assert_eq!(usage.physical_bytes, 0);
    fs::remove_dir_all(&root).unwrap();
    fs::remove_file(outside).unwrap();
}
