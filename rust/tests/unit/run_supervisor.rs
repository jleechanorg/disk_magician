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
