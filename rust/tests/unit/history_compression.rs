use super::*;
#[test]
fn compress_history_roundtrip_and_hold() {
    let base = std::env::var_os("OUTPUT_ROOT").map_or_else(std::env::temp_dir, PathBuf::from);
    let root = base
        .canonicalize()
        .unwrap()
        .join(format!("history-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let path = root.join("old.json");
    let gz = path.with_extension("json.gz");
    let bytes = serde_json::to_vec(&json!({"data":"abc".repeat(20000)})).unwrap();
    fs::write(&path, &bytes).unwrap();
    let holds = root.join("evidence-holds.json");
    fs::write(
        &holds,
        serde_json::to_vec(&json!({path.to_str().unwrap():"manual"})).unwrap(),
    )
    .unwrap();
    let convert = || {
        compress_record(
            &root,
            &path,
            &root.join("audit"),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        )
        .unwrap()
    };
    assert_eq!(convert(), 0);
    assert!(path.exists());
    fs::write(&holds, b"{}").unwrap();
    assert!(convert() > 0);
    assert!(!path.exists());
    assert_eq!(
        std::process::Command::new("gzip")
            .arg("-dc")
            .arg(&gz)
            .output()
            .unwrap()
            .stdout,
        bytes
    );
    fs::write(&path, b"different").unwrap();
    assert_eq!(convert(), 0);
    assert_eq!(fs::read(&path).unwrap(), b"different");
    fs::remove_dir_all(root).unwrap();
}
