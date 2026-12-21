use super::*;

#[test]
fn interrupted_large_file_audit_is_only_replayed_once_on_clean() {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .canonicalize()
        .unwrap()
        .join(format!(
            "diskm-audit-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let attempt = base.join("sweeps/test");
    let root = base.join("scratch");
    let log = base.join("deletions.log");
    fs::create_dir_all(&attempt).unwrap();
    fs::create_dir(&root).unwrap();
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let audit = format!("file.mp4\t.diskm-remove-{pid}-test\n");
    let record = json!({
        "version":1, "root":{"path":root,"dev":0,"ino":0},
        "manifest_sha256":"test","target_used_bytes":1,"filesystem_id":"test",
        "pending_paths":[],"receipts":[],"status":"in_progress","pending_audit":[log,audit]
    });
    fs::write(
        attempt.join("resume.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let mut opts = Options {
        large_files: true,
        ..Options::default()
    };
    assert!(recover_before_sweep(&base, &root, &opts)
        .unwrap()
        .is_empty());
    assert!(!log.exists());
    opts.clean = true;
    opts.paths.push(root.join("other.log"));
    let recovery = recover_before_sweep(&base, &root, &opts).unwrap();
    assert_eq!(recovery[0]["audit_replayed"], true, "{recovery:?}");
    opts.paths.clear();
    assert!(recover_before_sweep(&base, &root, &opts)
        .unwrap()
        .is_empty());
    assert_eq!(fs::read_to_string(log).unwrap(), audit);
    fs::remove_dir_all(base).unwrap();
}
