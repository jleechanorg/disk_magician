use diskm_shadow::scratch_sweep;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
#[test]
fn outputs_followup_is_limited_to_unscoped_registered_scratch_expiration() {
    let defaults = scratch_sweep::Options::default();
    assert!(!scratch_sweep::output_followup(&defaults));
    assert!(scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        ..defaults.clone()
    }));
    assert!(scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        clean: true,
        ..defaults.clone()
    }));
    assert!(!scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        paths: vec![PathBuf::from("/registered-scratch/runs/one/output.mp4")],
        ..defaults.clone()
    }));
    assert!(!scratch_sweep::output_followup(&scratch_sweep::Options {
        expired: true,
        system_tmp: true,
        ..defaults.clone()
    }));
}

#[test]
fn early_build_release_requires_exact_scoped_approval() {
    for args in [
        vec!["--expired", "--release-build", "DELETION APPROVED"],
        vec!["--expired", "--release-build", "yes", "--path", "/unused"],
        vec!["--release-build", "DELETION APPROVED", "--path", "/unused"],
        vec![
            "--expired",
            "--release-build",
            "DELETION APPROVED",
            "--root",
            "system-tmp",
            "--path",
            "/unused",
        ],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .arg("scratch-sweep")
            .args(args)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--release-build requires"));
    }
}

#[test]
fn verified_backup_is_scoped_to_one_approved_build_path() {
    for (args, expected) in [
        (
            vec!["--verified-backup", "/backup"],
            "--verified-backup requires --release-build",
        ),
        (
            vec![
                "--expired",
                "--release-build",
                "DELETION APPROVED",
                "--verified-backup",
                "/backup",
                "--path",
                "/run-one",
                "--path",
                "/run-two",
            ],
            "--verified-backup requires exactly one --path",
        ),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .arg("scratch-sweep")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&result.stderr).contains(expected));
    }
}

#[test]
fn local_curated_backup_verifies_source_and_private_copy() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!(
            "diskm-build-backup-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let _cleanup = Cleanup(base.clone());
    let source = base.join("run");
    let backup = base.join("private");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&backup).unwrap();
    std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o700)).unwrap();
    let relative = "pack/artifact.bin";
    let bytes = b"curated recovery file";
    for root in [&source, &backup] {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(bytes));
    std::fs::write(
        backup.join("contents.json"),
        serde_json::json!({relative: [bytes.len(), digest]}).to_string(),
    )
    .unwrap();
    let proof = diskm_shadow::build_backup::verify(&source, &backup).unwrap();
    assert_eq!(proof.len(), 64);

    std::fs::write(source.join(relative), b"source changed").unwrap();
    assert!(diskm_shadow::build_backup::verify(&source, &backup).is_err());
}

#[test]
fn directory_timeout_reserves_time_for_independent_file_expiry() {
    let mut opts = scratch_sweep::Options {
        expired: true,
        deadline: Duration::from_millis(300),
        ..Default::default()
    };
    assert_eq!(
        opts.deadline - scratch_sweep::directory_budget(&opts),
        Duration::from_millis(100)
    );
    opts.paths.push(PathBuf::from("/exact"));
    assert_eq!(scratch_sweep::directory_budget(&opts), opts.deadline);
    opts.paths.clear();
    opts.system_tmp = true;
    assert_eq!(scratch_sweep::directory_budget(&opts), opts.deadline);
}

#[test]
fn reject_old_modes_and_combinations() {
    for args in [
        vec!["--large-files"],
        vec!["--outputs", "--expired"],
        vec!["--outputs", "--root", "system-tmp"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .arg("scratch-sweep")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
    }
}

#[test]
fn owner_handoff_requires_exact_expired_run_without_early_release() {
    for args in [
        vec![],
        vec!["--expired"],
        vec!["--path", "/one"],
        vec!["--expired", "--path", "/one", "--path", "/two"],
        vec!["--expired", "--path", "/one", "--root", "system-tmp"],
        vec![
            "--expired",
            "--path",
            "/one",
            "--release-build",
            "DELETION APPROVED",
        ],
        vec![
            "--expired",
            "--path",
            "/one",
            "--verified-handoff",
            "/other",
        ],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_diskm"))
            .args(["scratch-sweep", "--verified-handoff", "/receipt"])
            .args(args)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("--verified-handoff requires"));
    }
}

#[test]
fn hourly_contention_preserves_hint_and_reports_unknown_host_without_df() {
    use std::{fs, os::fd::AsRawFd};
    let state = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!(
            "hourly-locked-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    fs::create_dir(&state).unwrap();
    let lock = fs::File::create(state.join("scratch-clean.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let hint = state.join("scratch-resume.json");
    fs::write(&hint, br#""B""#).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .env_clear()
        .env("HOME", &state)
        .env("DISK_MAGICIAN_STATE_DIR", &state)
        .env("DISK_MAGICIAN_TRIGGER", "scratch-expired-timer")
        .env("PATH", &state)
        .args([
            "scratch-sweep",
            "--expired",
            "--clean",
            "--deadline-ms",
            "80",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(75), "{result:?}");
    let body: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(body["status"], "scratch_cleanup_lock_timeout");
    assert_eq!(
        body["host_goal"],
        serde_json::json!({"target_bytes":214748364800_u64,
         "before_bytes":null,"after_bytes":null,"deficit_bytes":null,"net_bytes":null})
    );
    let pressure_lock = fs::File::create(state.join("pressure.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(pressure_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let result = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .env_clear()
        .env("HOME", &state)
        .env("DISK_MAGICIAN_STATE_DIR", &state)
        .env("DISK_MAGICIAN_TRIGGER", "scratch-pressure-timer")
        .env("PATH", "/usr/bin:/bin")
        .args(["scratch-sweep", "--clean", "--deadline-ms", "80"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(75), "{result:?}");
    let body: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(body["status"], "pressure_lock_timeout");
    let goal = &body["host_goal"];
    let before = goal["before_bytes"].as_i64().unwrap();
    let after = goal["after_bytes"].as_i64().unwrap();
    assert_eq!(goal["net_bytes"], after - before);

    assert_eq!(fs::read(&hint).unwrap(), br#""B""#);
    fs::remove_dir_all(state).unwrap();
}
