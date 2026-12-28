use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::symlink;
use std::time::{Duration, Instant};
#[test]
fn private_offload_checks_policy_and_pinned_readback() {
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .canonicalize()
        .unwrap()
        .join(format!("private-offload-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let rel = Path::new("shot.png");
    let g = root.join("gcloud");
    fs::write(root.join(rel), b"test").unwrap();
    let digest = format!("{:x}", Sha256::digest(b"test"));
    let policy = PrivateMedia {
        bucket: "private".into(),
        prefix: "proof".into(),
        durable: false,
        reviewed: [(rel.to_path_buf(), digest)].into(),
    };
    let upload = || policy.upload(&root, rel, &g, Instant::now() + Duration::from_secs(5));
    // Execute a checked-in read-only stub. A concurrent fork can inherit a
    // writable script descriptor and make Linux reject exec with ETXTBSY.
    symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/unit/private_gcloud.sh"),
        &g,
    )
    .unwrap();
    let mode = root.join("mode");
    fs::write(&mode, "ok").unwrap();
    assert!(upload().unwrap().ends_with("#42"));
    for bad in ["public", "retention", "corrupt", "acl", "upload"] {
        fs::write(&mode, bad).unwrap();
        assert!(upload().is_err(), "{bad}");
        assert_eq!(fs::read(root.join(rel)).unwrap(), b"test");
    }
    fs::write(mode, "ok").unwrap();
    fs::write(root.join(rel), b"edit").unwrap();
    assert!(upload().is_err());
}

/// Operator-only integration check. Sends only this fixed, non-sensitive payload.
#[test]
#[ignore = "requires private GCS test destination and gcloud authentication"]
fn private_offload_live_canary() {
    let root = PathBuf::from(std::env::var_os("OUTPUT_ROOT").unwrap())
        .canonicalize()
        .unwrap();
    let rel = Path::new("private-offload-canary.txt");
    let bytes = b"Disk Magician private handoff canary v1\n";
    fs::write(root.join(rel), bytes).unwrap();
    let policy = PrivateMedia {
        bucket: std::env::var("DISKM_PRIVATE_TEST_BUCKET").unwrap(),
        prefix: "disk-magician/verification".to_string(),
        durable: true,
        reviewed: [(rel.to_owned(), format!("{:x}", Sha256::digest(bytes)))].into(),
    };
    let pinned = policy
        .upload(
            &root,
            rel,
            Path::new("gcloud"),
            Instant::now() + crate::time_windows::SCAN_DEADLINE,
        )
        .unwrap();
    assert!(pinned.contains('#'));
    println!("canary {pinned}");
}
