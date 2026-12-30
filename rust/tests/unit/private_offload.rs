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
        retention_days: 7,
        audience_sha256: audience_hash(
            "gs://private",
            &serde_json::json!([{"type":"project","id":"test"}]),
            &[
                serde_json::json!({"bindings":[]}),
                serde_json::json!({"bindings":[]}),
            ],
        )
        .unwrap(),
        reviewed: [(rel.to_path_buf(), digest)].into(),
    };
    let expected = FileIdentity::read(&fs::metadata(root.join(rel)).unwrap());
    let upload = || {
        policy.upload(
            &root,
            rel,
            &g,
            Instant::now() + Duration::from_secs(5),
            expected,
        )
    };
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
    assert!(
        policy
            .upload_retention(
                &root,
                rel,
                &g,
                Instant::now() + Duration::from_secs(5),
                expected,
                60
            )
            .is_err(),
        "seven-day evidence policy cannot satisfy a 60-day session request"
    );
    let durable = PrivateMedia {
        bucket: policy.bucket.clone(),
        prefix: policy.prefix.clone(),
        durable: true,
        retention_days: 7,
        audience_sha256: policy.audience_sha256.clone(),
        reviewed: policy.reviewed.clone(),
    };
    assert!(
        durable
            .upload(
                &root,
                rel,
                &g,
                Instant::now() + Duration::from_secs(5),
                expected
            )
            .is_err(),
        "durable evidence policy is not accepted as a seven-day route"
    );
    for bad in [
        "late-public",
        "late-retention",
        "late-acl",
        "public",
        "retention",
        "corrupt",
        "acl",
        "upload",
        "audience",
    ] {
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
        durable: false,
        retention_days: 60,
        audience_sha256: std::env::var("DISKM_PRIVATE_TEST_AUDIENCE").unwrap(),
        reviewed: [(rel.to_owned(), format!("{:x}", Sha256::digest(bytes)))].into(),
    };
    let pinned = policy
        .upload_retention(
            &root,
            rel,
            Path::new("gcloud"),
            Instant::now() + crate::time_windows::SCAN_DEADLINE,
            FileIdentity::read(&fs::metadata(root.join(rel)).unwrap()),
            60,
        )
        .unwrap();
    assert!(pinned.contains('#'));
    println!("canary {pinned}");
}

#[test]
fn private_retention_rejects_filtered_or_earlier_expiry() {
    use serde_json::json;
    let mut info = json!({"lifecycle_config":{"rule":[{"action":{"type":"Delete"},"condition":{"age":7,"matchesPrefix":["proof/"]}}]}});
    assert!(private_retention(&info, "proof/file", false, 7));
    assert!(!private_retention(&info, "proof/file", true, 7));
    info["lifecycle_config"]["rule"][0]["condition"]["matchesSuffix"] = json!([".zip"]);
    assert!(!private_retention(&info, "proof/file", false, 7));
    info["lifecycle_config"]["rule"][0]["condition"]
        .as_object_mut()
        .unwrap()
        .remove("matchesSuffix");
    info["lifecycle_config"]["rule"]
        .as_array_mut()
        .unwrap()
        .push(json!({"action":{"type":"Delete"},"condition":{"age":1}}));
    assert!(!private_retention(&info, "proof/file", false, 7));
    let sixty = json!({"lifecycle_config":{"rule":[{"action":{"type":"Delete"},"condition":{"age":60,"matchesPrefix":["proof/"]}}]}});
    assert!(private_retention(&sixty, "proof/file", false, 60));
    assert!(!private_retention(&sixty, "proof/file", false, 7));
}

#[test]
fn reviewed_bytes_in_swapped_directory_do_not_authorize_original() {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .canonicalize()
        .unwrap()
        .join(format!("private-exchange-{}", std::process::id()));
    let captures = base.join("captures");
    fs::create_dir_all(&captures).unwrap();
    let rel = Path::new("captures/shot.png");
    fs::write(base.join(rel), b"original").unwrap();
    let identity = FileIdentity::read(&fs::metadata(base.join(rel)).unwrap());
    fs::rename(&captures, base.join("saved")).unwrap();
    fs::create_dir(&captures).unwrap();
    fs::write(base.join(rel), b"reviewed").unwrap();
    let policy = PrivateMedia {
        bucket: "private".into(),
        prefix: "proof".into(),
        durable: false,
        retention_days: 7,
        audience_sha256: audience_hash(
            "gs://private",
            &serde_json::json!([{"type":"project","id":"test"}]),
            &[
                serde_json::json!({"bindings":[]}),
                serde_json::json!({"bindings":[]}),
            ],
        )
        .unwrap(),
        reviewed: [(rel.to_owned(), format!("{:x}", Sha256::digest(b"reviewed")))].into(),
    };
    let error = policy
        .upload(
            &base,
            rel,
            Path::new("not-invoked"),
            Instant::now() + Duration::from_secs(5),
            identity,
        )
        .unwrap_err();
    assert!(error.to_string().contains("identity"));
    assert_eq!(fs::read(base.join("saved/shot.png")).unwrap(), b"original");
}

#[test]
fn reviewed_archive_retry_uses_stable_generation_and_streams_bytes() {
    let root = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .canonicalize()
        .unwrap()
        .join(format!("private-archive-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let rel = Path::new("shot.png");
    fs::write(root.join(rel), b"test").unwrap();
    let g = root.join("gcloud");
    symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/unit/private_gcloud.sh"),
        &g,
    )
    .unwrap();
    fs::write(root.join("mode"), "retry").unwrap();
    let digest = format!("{:x}", Sha256::digest(b"test"));
    let manifest = format!("{:x}", Sha256::digest(b"approved manifest"));
    let policy = PrivateMedia {
        bucket: "private".into(),
        prefix: "proof".into(),
        durable: false,
        retention_days: 7,
        audience_sha256: audience_hash(
            "gs://private",
            &serde_json::json!([{"type":"project","id":"test"}]),
            &[
                serde_json::json!({"bindings":[]}),
                serde_json::json!({"bindings":[]}),
            ],
        )
        .unwrap(),
        reviewed: [(rel.to_path_buf(), digest.clone())].into(),
    };
    let end = Instant::now() + Duration::from_secs(5);
    let first =
        archive_reviewed_with_policy(&root, "run-1", rel, &digest, &manifest, end, (&policy, &g))
            .unwrap();
    let again =
        archive_reviewed_with_policy(&root, "run-1", rel, &digest, &manifest, end, (&policy, &g))
            .unwrap();
    assert!(root.join("uploaded").is_dir());
    assert_eq!(first, again);
    assert!(first.ends_with("#42"));
}
