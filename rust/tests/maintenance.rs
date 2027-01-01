use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
fn fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("diskm-test"));
    let root = base.join(format!(
        "gap-{}-{}-{}",
        name,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("home/.disk_magician_state")).unwrap();
    let root = root.canonicalize().unwrap();
    let home = root.join("home");
    let state = home.join(".disk_magician_state");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    (root, home, state)
}
#[test]
fn out_of_scope_cleanup_is_explicit_unsupported_and_never_deletes() {
    let (root, home, state) = fixture("scope");
    let unit = root.join("unit");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("data"), "x").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args([
            "scratch-sweep",
            "--expired",
            "--clean",
            "--path",
            unit.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("DISK_MAGICIAN_STATE_DIR", &state)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(unit.exists(), "unsupported cleanup must not delete");
    let _ = fs::remove_dir_all(&root);
}
