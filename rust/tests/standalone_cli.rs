use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_diskm"))
        .args(args)
        .env_remove("DISKM_HOST_OPERATIONS")
        .output()
        .unwrap()
}

#[test]
fn unknown_commands_return_usage_error_without_forwarding() {
    let out = run(&["not-a-command"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unrecognized subcommand 'not-a-command'"),
        "{stderr}"
    );
    assert!(!stderr.contains("host operations"), "{stderr}");
}

#[test]
fn help_lists_independent_commands_only() {
    let out = run(&["--help"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("inventory"));
    assert!(text.contains("review"));
    assert!(!text.contains("operations-help"));
}

#[test]
fn source_has_no_legacy_dependency() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo = manifest.parent().unwrap();
    assert!(
        !repo.join("archive").try_exists().unwrap(),
        "retired tree present"
    );
    let deploy = repo.join("scripts/deploy_native.sh");
    let mut paths = vec![deploy.clone(), manifest.join("Cargo.toml")];
    for entry in std::fs::read_dir(manifest.join("src")).unwrap() {
        paths.push(entry.unwrap().path());
    }
    for path in paths {
        let text = std::fs::read_to_string(&path).unwrap();
        for token in [
            "DISKM_HOST_OPERATIONS",
            "operations_revision",
            "operations_sha256",
            "archive/rust",
            "archive/scripts",
        ] {
            assert!(!text.contains(token), "{path:?} retains {token}");
        }
    }
    let deploy = std::fs::read_to_string(deploy).unwrap();
    assert!(!deploy.contains("cargo build"));
    assert!(deploy.contains("manifest digest mismatch"));
    assert!(deploy.contains("clean-ci-independent-build"));
}
