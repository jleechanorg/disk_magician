use super::*;
use crate::scratch_dir::create_contained;

#[test]
fn exact_worktree_owner_clearance_releases_only_matching_native_lease() {
    use std::os::unix::fs::MetadataExt;

    let root = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("diskm-clearance-{}", std::process::id()));
    if std::env::var_os("DISKM_WORKTREE_CLEARANCE_CHILD").is_none() {
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "scratch_lease::creator_tests::exact_worktree_owner_clearance_releases_only_matching_native_lease"])
            .env("DISKM_WORKTREE_CLEARANCE_CHILD", &root)
            .env("DISK_MAGICIAN_STATE_DIR", root.join("state"))
            .current_dir(&root)
            .status().unwrap();
        assert!(status.success() && root.join("checked").exists());
        fs::remove_dir_all(root).unwrap();
        return;
    }
    let root = std::env::current_dir().unwrap();
    let checkout = root.join("checkout");
    fs::create_dir(&checkout).unwrap();
    let metadata = fs::symlink_metadata(&checkout).unwrap();
    let state = root.join("state");
    fs::create_dir_all(state.join("worktree_leases")).unwrap();
    fs::create_dir(state.join("owner-clearances")).unwrap();
    let record_path = state.join("worktree_leases/native.json");
    let record = serde_json::json!({
        "creator":"worktree-new", "kind":"worktree", "pending":false,
        "path":checkout, "checkout_dev":metadata.dev(), "checkout_ino":metadata.ino(),
        "owner":{"pid":std::process::id(),"uid":unsafe { libc::geteuid() },"command":"test"},
        "owners":[{"pid":std::process::id(),"uid":unsafe { libc::geteuid() },"command":"test"}]
    });
    let bytes = serde_json::to_vec(&record).unwrap();
    fs::write(&record_path, &bytes).unwrap();
    let approval = state.join("owner-clearances/native.sha256");
    fs::write(
        &approval,
        format!("APPROVED {:x}\n", Sha256::digest(&bytes)),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&approval, fs::Permissions::from_mode(0o600)).unwrap();
    let live = |strict| {
        matches!(
            legacy_lease(&checkout, None, strict).unwrap(),
            Some(LegacyLease::Worktree { owner_live: true })
        )
    };
    assert!(matches!(
        legacy_lease(&checkout, None, false).unwrap(),
        Some(LegacyLease::Worktree { owner_live: false })
    ));
    assert!(live(true));
    let other = state.join("worktree_leases/another.json");
    fs::write(&other, &bytes).unwrap();
    assert!(live(false));
    fs::remove_file(other).unwrap();
    fs::write(&record_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    assert!(live(false));
    fs::write(&record_path, &bytes).unwrap();
    fs::remove_file(&approval).unwrap();
    std::os::unix::fs::symlink("/dev/null", &approval).unwrap();
    assert!(live(false));
    fs::write(root.join("checked"), b"ok").unwrap();
}

#[test]
fn shared_identity_on_an_isolated_filesystem() {
    // A child process isolates the state directory from other parallel tests.
    const CASE: &str = "scratch_lease::creator_tests::shared_identity_on_an_isolated_filesystem";
    let root = std::env::temp_dir().join(format!("diskm-creator-unit-{}", std::process::id()));
    if std::env::var_os("DISKM_CREATOR_UNIT_CHILD").is_none() {
        fs::create_dir(&root).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CASE])
            .env("DISKM_CREATOR_UNIT_CHILD", &root)
            .env_remove("DISKM_CREATOR")
            .env("DISK_MAGICIAN_STATE_DIR", root.join("state"))
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(root.join("checked").is_file());
        fs::remove_dir_all(root).unwrap();
        assert!(status.success());
        return;
    }
    let root = std::env::current_dir().unwrap();
    assert_eq!(
        root,
        fs::canonicalize(std::env::var_os("DISKM_CREATOR_UNIT_CHILD").unwrap()).unwrap()
    );
    assert_eq!(
        root.parent().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    let path = root.join("shared/notes");
    let inspect = || shared_creator(&path, Some(root.clone()), io::ErrorKind::NotFound.into());
    let created = create_contained(&root, &path).unwrap();
    assert_eq!(created.len(), 2);
    for directory in created {
        record_shared_creator(directory, &creator(Some("original"))).unwrap();
    }
    assert!(create_contained(&root, &path).unwrap().is_empty());
    let result: serde_json::Value = serde_json::from_str(&inspect().unwrap()).unwrap();
    assert!(result["lease"].is_null());
    assert_eq!(result["attribution"], "unverified");
    assert_eq!(result["creator"]["label"], "original");
    let broken = root.join("broken");
    let entry = create_contained(&root, &broken).unwrap().pop().unwrap();
    let key = creator_record_path(&broken, &entry.metadata).unwrap();
    fs::write(&key, b"{").unwrap();
    assert!(shared_creator(&broken, Some(root.clone()), io::ErrorKind::NotFound.into()).is_err());
    fs::rename(&path, root.join("old")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(inspect().is_err());
    fs::write(root.join("checked"), b"ok").unwrap();
}

#[test]
fn recorded_owner_group_distinguishes_none_from_unreadable() {
    // Missing sidecar is None (older lease); a corrupt or unreadable one must
    // be Unknown so liveness treats it as live instead of absent. Run in a
    // child with its own state dir so the real state stays untouched.
    const CASE: &str =
        "scratch_lease::creator_tests::recorded_owner_group_distinguishes_none_from_unreadable";
    let root = std::env::temp_dir().join(format!("diskm-group-record-{}", std::process::id()));
    if std::env::var_os("DISKM_GROUP_UNIT_CHILD").is_none() {
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CASE])
            .env("DISKM_GROUP_UNIT_CHILD", &root)
            .env("DISK_MAGICIAN_STATE_DIR", root.join("state"))
            .status()
            .unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(status.success());
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("DISKM_GROUP_UNIT_CHILD").unwrap());
    fs::create_dir_all(&root).unwrap();
    let bundle = root.join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let record = owner_group_record(&bundle).unwrap();
    assert!(matches!(recorded_owner_group(&bundle), RecordedGroup::None));
    fs::write(&record, b"not-a-number\n").unwrap();
    assert!(matches!(
        recorded_owner_group(&bundle),
        RecordedGroup::Unknown
    ));
    fs::write(&record, b"12345\n").unwrap();
    assert!(matches!(
        recorded_owner_group(&bundle),
        RecordedGroup::Group(12345)
    ));
}
