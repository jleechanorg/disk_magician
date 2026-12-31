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
    assert!(stderr.contains("unknown command"), "{stderr}");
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
    for path in ["src/main.rs", "../scripts/deploy_native.sh"] {
        let text = std::fs::read_to_string(std::path::Path::new("rust").join(path))
            .or_else(|_| {
                std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
            })
            .unwrap();
        for token in [
            "DISKM_HOST_OPERATIONS",
            "operations_revision",
            "operations_sha256",
            "archive/rust",
        ] {
            assert!(!text.contains(token), "{path} retains {token}");
        }
    }
    let deploy = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/deploy_native.sh"),
    )
    .unwrap();
    assert!(!deploy.contains("cargo build"));
    assert!(deploy.contains("manifest digest mismatch"));
    assert!(deploy.contains("clean-ci-independent-build"));
}
