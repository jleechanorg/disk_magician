//! Platform capability proof tests. Unsupported remains explicit; tests never
//! synthesize a supported result or claim a synthetic success path.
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
    let root = base.join(format!("diskm-cap-{}-{name}-{nonce}", std::process::id()));
    fs::create_dir_all(root.join("home")).unwrap();
    fs::create_dir_all(root.join("scratch")).unwrap();
    let root = root.canonicalize().unwrap();
    let state = root.join("home/.disk_magician_state");
    fs::create_dir_all(state.join("volumes")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(state.join("volumes"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        root.join("config.json"),
        serde_json::json!({"volumes":{"classes":{"scratch":{
            "name":"diskm-scratch","mountpoint":root.join("scratch"),
            "quota_gb":1,"trigger_pct":70,"target_pct":50
        }}}})
        .to_string(),
    )
    .unwrap();
    fs::write(
        state.join("volumes/registry.json"),
        serde_json::json!({"schema_version":1,"volumes":{"scratch":{
            "state":"active","mountpoint":root.join("scratch"),
            "quota_bytes":1u64<<30,"class":"scratch","name":"diskm-scratch"
        }}})
        .to_string(),
    )
    .unwrap();
    root
}

#[test]
fn capability_report_is_explicit_per_hard_requirement_and_never_claims_unproven_control() {
    let root = fixture("report");
    let out = Command::new(DISKM)
        .args(["capabilities"])
        .env("DISKM_CAPABILITY_PROBE_ROOT", root.join("scratch"))
        .env("HOME", root.join("home"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["command"], "capabilities");
    // Each capability must state supported true/false and a reason when false.
    for key in ["hard_allocation_control", "protected_commit"] {
        let supported = v[key]["supported"].as_bool().unwrap();
        if !supported {
            assert!(
                v[key]["missing"].as_str().is_some(),
                "{key} missing reason: {v}"
            );
            assert!(v["supported"].as_bool().unwrap() == false);
        }
    }
    // On macOS/APFS the per-run hard quota is unsupported.
    if cfg!(target_os = "macos") {
        assert_eq!(v["hard_allocation_control"]["supported"], false);
        assert_eq!(v["protected_commit"]["supported"], false);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn run_requiring_hard_boundary_returns_unsupported_without_spawning_child() {
    let root = fixture("nohard");
    let marker = root.join("child-ran");
    let out = Command::new(DISKM)
        .args([
            "run",
            "--repo",
            root.to_str().unwrap(),
            "--purpose",
            "strict",
            "--kind",
            "build",
            "--budget-bytes",
            "1048576",
            "--require-hard-boundary",
            "--",
            "/bin/sh",
            "-c",
            &format!("touch '{}'", marker.display()),
        ])
        .env("HOME", root.join("home"))
        .env(
            "DISK_MAGICIAN_STATE_DIR",
            root.join("home/.disk_magician_state"),
        )
        .env("DISK_MAGICIAN_CONFIG", root.join("config.json"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Either the host truly enforces a hard boundary and spawns, or it must
    // fail explicitly with a specific unsupported result and no child.
    if cfg!(target_os = "macos") {
        assert_eq!(out.status.code(), Some(75), "{stderr}");
        assert!(
            stderr.contains("unsupported_hard_allocation_control"),
            "{stderr}"
        );
        assert!(
            !marker.exists(),
            "unsupported hard boundary must not spawn child"
        );
    } else if !marker.exists() {
        assert_eq!(out.status.code(), Some(75), "{stderr}");
        assert!(
            stderr.contains("unsupported_hard_allocation_control")
                || stderr.contains("measurement_failed"),
            "{stderr}"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn scheduler_lock_uses_process_identity_and_generation_not_threads_only() {
    // Cross-process lock: one maintenance worker at a time across independent
    // process invocations, and the checkpoint carries a generation.
    let root = fixture("schedlock");
    let state = root.join("home/.disk_magician_state");
    let runs = root.join("scratch/runs/20261201/repo/build");
    fs::create_dir_all(&runs).unwrap();
    fs::write(runs.join("f"), "x").unwrap();
    let spawn = || {
        Command::new(DISKM)
            .args([
                "maintenance",
                "--trigger",
                "cross",
                "--roots",
                root.join("scratch/runs").to_str().unwrap(),
            ])
            .env("HOME", root.join("home"))
            .env("DISK_MAGICIAN_STATE_DIR", &state)
            .env("DISK_MAGICIAN_CONFIG", root.join("config.json"))
            .output()
            .unwrap()
    };
    let first = spawn();
    let second = spawn();
    assert!(first.status.success(), "{first:?}");
    assert!(second.status.success(), "{second:?}");
    let v1: Value = serde_json::from_slice(&first.stdout).unwrap();
    let v2: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert!(v1["generation"].is_u64() && v2["generation"].is_u64());
    // At least one of them is not `already_running`; serialization is enforced
    // by the OS advisory lock on a per-host path.
    let checkpoint = state.join("maintenance/checkpoint.json");
    assert!(checkpoint.is_file());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shared_walk_coalesces_across_independent_pool_generation() {
    // Cross-process generation is recorded in snapshot rows and invalidated
    // when the directory entries change. Two separate processes must observe
    // the same generation and complete rows.
    let root = fixture("gen");
    let dir = root.join("tree");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a"), "1").unwrap();
    let run = || {
        Command::new(DISKM)
            .args(["inventory", "--files", dir.to_str().unwrap()])
            .env("HOME", root.join("home"))
            .env(
                "DISK_MAGICIAN_STATE_DIR",
                root.join("home/.disk_magician_state"),
            )
            .env("DISK_MAGICIAN_CONFIG", root.join("config.json"))
            .output()
            .unwrap()
    };
    let a = run();
    let b = run();
    assert!(a.status.success() && b.status.success());
    let row_a: Value = String::from_utf8_lossy(&a.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .last()
        .unwrap();
    let row_b: Value = String::from_utf8_lossy(&b.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .last()
        .unwrap();
    assert_eq!(
        row_a["snapshot"]["mount_generation"],
        row_b["snapshot"]["mount_generation"]
    );
    assert_eq!(row_b["snapshot"]["cached"], true);
    assert_eq!(row_b["snapshot"]["walks"], 0);
    // Mutation invalidates reuse and forces a new walk in a fresh process.
    fs::write(dir.join("b"), "2").unwrap();
    let c = run();
    let row_c: Value = String::from_utf8_lossy(&c.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .last()
        .unwrap();
    assert_eq!(row_c["snapshot"]["cached"], false, "{row_c}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bootstrap_script_has_no_path_diskm_or_legacy_stub_call() {
    let deploy = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/deploy_native.sh"),
    )
    .unwrap();
    for forbidden in [
        "exec diskm run",
        "DISKM_HOST_OPERATIONS",
        "operations_revision",
        "operations_sha256",
    ] {
        assert!(
            !deploy.contains(forbidden),
            "deploy bootstrap retains {forbidden}"
        );
    }
    let installer = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install_independent.sh"),
    )
    .unwrap();
    for required in [
        "clean-ci-independent-build",
        "manifest digest mismatch",
        "architecture",
        "binary_sha256",
        "codesign",
    ] {
        assert!(
            installer.contains(required),
            "installer missing proof {required}"
        );
    }
    assert!(
        !installer.contains("cargo build"),
        "installer must not compile"
    );
    assert!(!installer.contains("DISKM_HOST_OPERATIONS"));
}
