use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn denied_rename_leaves_no_stage_or_recovery_work() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("diskm-denied-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let parent = root.join("locked");
    fs::create_dir(&parent).unwrap();
    let relative = Path::new("locked/output");
    let file = root.join(relative);
    fs::write(&file, b"keep").unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let metadata = fs::metadata(&root).unwrap();
    let stage = OsStr::new(".diskm-remove-123-root-1");
    let result = remove_exact(
        &root,
        (metadata.dev(), metadata.ino()),
        BatchItem {
            relative,
            expected: FileIdentity::read(&fs::metadata(&file).unwrap()),
            stage_name: stage,
            expected_sha256: None,
        },
        None,
        |_| Ok(()),
    );
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fs::read(file).unwrap(), b"keep");
    assert!(!root.join(stage).exists());
    fs::remove_dir_all(root).unwrap();
    assert!(
        matches!(result, Ok(Outcome::PermissionDenied)),
        "{result:?}"
    );
}
