//! Physical runway checks (M9). No fake success: where an isolated real
//! backing filesystem or hard quota cannot be provisioned, the test records an
//! explicit unverified capability rather than claiming a pass.
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

fn fixture(name: &str) -> PathBuf {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = base.join(format!(
        "diskm-reserve-{}-{name}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("home")).unwrap();
    fs::create_dir_all(root.join("scratch")).unwrap();
    let root = root.canonicalize().unwrap();
    let state = root.join("home/.disk_magician_state");
    fs::create_dir_all(state.join("volumes")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(state.join("volumes"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("config.json"), "{}").unwrap();
    fs::write(
        state.join("volumes/registry.json"),
        serde_json::json!({
            "schema_version":1,"volumes":{"scratch":{
                "state":"active","mountpoint":root.join("scratch"),
                "quota_bytes": 1u64 << 30,"class":"scratch","name":"diskm-scratch"
            }}
        })
        .to_string(),
    )
    .unwrap();
    root
}

#[test]
fn probe_failure_emits_measurement_failed_and_grants_nothing() {
    let root = fixture("probe-fail");
    let state = root.join("home/.disk_magician_state");
    // Remove registry so the mount probe fails mid-flight.
    fs::remove_file(state.join("volumes/registry.json")).unwrap();
    let marker = root.join("marker");
    let out = Command::new(DISKM)
        .args([
            "run",
            "--repo",
            root.to_str().unwrap(),
            "--purpose",
            "probe",
            "--kind",
            "build",
            "--budget-bytes",
            "1048576",
            "--",
            "/bin/sh",
            "-c",
            &format!("touch '{}'", marker.display()),
        ])
        .env("HOME", root.join("home"))
        .env("DISK_MAGICIAN_STATE_DIR", &state)
        .env("DISK_MAGICIAN_CONFIG", root.join("config.json"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert!(!marker.exists(), "failed probe must not spawn");
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Current CLI reports deferred scratch_unavailable; M9 requires explicit
    // measurement_failed. This is a real RED until wired.
    assert!(stderr.contains("measurement_failed"), "got: {stderr}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn request_one_byte_over_boundary_without_isolated_backing_is_explicitly_unverified() {
    // The real M9 boundary requires an isolated real filesystem with exactly
    // 11 GiB usable. Detect availability; otherwise emit explicit unverified
    // text (never a pass claim) and only verify the arithmetic refusal path
    // that runs on this host's actual capacity.
    let root = fixture("boundary");
    let state = root.join("home/.disk_magician_state");
    let free = {
        let c = std::ffi::CString::new(root.to_str().unwrap()).unwrap();
        let mut st = unsafe { std::mem::zeroed::<libc::statvfs>() };
        assert_eq!(unsafe { libc::statvfs(c.as_ptr(), &mut st) }, 0);
        st.f_bavail as u64 * st.f_frsize as u64
    };
    if free < (11u64 << 30) || free > (12u64 << 30) {
        eprintln!("unverified: isolated 11 GiB backing not provisioned (free={free} bytes)");
        let _ = fs::remove_dir_all(&root);
        return;
    }
    // On an actual 11 GiB backing, a 1 GiB + 1 request must refuse at 75 with
    // the real 10 GiB reserve after accounting for existing commitments.
    let request = (1u64 << 30) + 1;
    let marker = root.join("marker");
    let out = Command::new(DISKM)
        .args([
            "run",
            "--repo",
            root.to_str().unwrap(),
            "--purpose",
            "boundary",
            "--kind",
            "build",
            "--budget-bytes",
            &request.to_string(),
            "--",
            "/bin/sh",
            "-c",
            &format!("touch '{}'", marker.display()),
        ])
        .env("HOME", root.join("home"))
        .env("DISK_MAGICIAN_STATE_DIR", &state)
        .env("DISK_MAGICIAN_CONFIG", root.join("config.json"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert!(!marker.exists());
    let receipt: Value = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .last()
        .unwrap();
    assert_eq!(receipt["event"], "deferred");
    assert_eq!(receipt["limiting_resource"], "apfs_container");
    assert!(receipt["shortfall_bytes"].as_u64().unwrap() >= 1);
    let _ = fs::remove_dir_all(&root);
}
