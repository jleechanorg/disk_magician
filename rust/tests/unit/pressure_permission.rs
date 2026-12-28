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
        relative,
        FileIdentity::read(&fs::metadata(&file).unwrap()),
        stage,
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

#[test]
fn opened_after_qualification_is_restored_by_the_staged_probe() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("diskm-late-open-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let relative = Path::new("output");
    let path = root.join(relative);
    fs::write(&path, b"keep").unwrap();
    let metadata = fs::metadata(&root).unwrap();
    let expected = FileIdentity::read(&fs::metadata(&path).unwrap());
    let mut reader = Command::new("sleep")
        .arg("60")
        .stdin(File::open(&path).unwrap())
        .spawn()
        .unwrap();
    let stage = OsStr::new(".diskm-remove-123-root-2");
    let result = remove_exact(
        &root,
        (metadata.dev(), metadata.ino()),
        relative,
        expected,
        stage,
        None,
        |_| Ok(()),
    );
    let _ = reader.kill();
    reader.wait().unwrap();
    assert!(
        matches!(result, Ok(Outcome::DeferredOpen { .. })),
        "{result:?}"
    );
    assert_eq!(fs::read(path).unwrap(), b"keep");
    assert!(!root.join(stage).exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scoped_probe_passes_every_path_and_rejects_partial_results() {
    let probe = |code| {
        run_lsof(
            Path::new("/bin/sh"),
            &["-c", code, "probe"],
            &[Path::new("/first"), Path::new("/second name")],
            true,
            Duration::from_secs(10),
        )
    };
    assert_eq!(
        probe(
            r#"test "$#" = 2 && test "$1" = /first && test "$2" = "/second name" && exit 1; exit 2"#
        )
        .unwrap(),
        None
    );
    assert!(probe("echo 42; exit 1").is_err());
    assert!(probe("echo failed >&2; exit 1").is_err());
    assert!(probe("exit 0").is_err());
}
