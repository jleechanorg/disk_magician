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
