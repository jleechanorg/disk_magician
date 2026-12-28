use diskm_shadow::scratch_sweep::Options;
use diskm_shadow::time_windows::{CONTENT_FLOOR_HOURS, SCAN_DEADLINE};
use std::process::Command;

#[test]
fn sweep_defaults_come_from_time_windows() {
    let options = Options::default();
    assert_eq!(options.min_hours, CONTENT_FLOOR_HOURS);
    assert_eq!(options.build_hours, 4);
    assert_eq!(
        options.build_hours,
        diskm_shadow::time_windows::COMPLETED_BUILD_HOURS
    );
    assert_eq!(options.deadline, SCAN_DEADLINE);
    assert_eq!(options.limit, 1000);
}

#[test]
fn templates_do_not_restate_the_content_floor() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let output = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["grep", "-n", "--", "--min-hours", "launchd", "systemd"])
        .output()
        .unwrap();
    let found = String::from_utf8_lossy(&output.stdout);
    assert!(
        found.trim().is_empty(),
        "templates restate --min-hours:\n{found}"
    );
}

/// Active native scheduler templates: their windows must be placeholders.
const ACTIVE_TEMPLATES: &[&str] = &[
    "launchd/com.jleechanorg.disk-magician-snapshot.plist.template",
    "launchd/com.jleechanorg.disk-magician-scratch-pressure.plist.template",
    "launchd/com.jleechanorg.disk-magician-tmp-scratch.plist.template",
    "launchd/com.jleechanorg.disk-magician-state-commit.plist.template",
    "launchd/com.jleechanorg.disk-magician-evidence-holds.plist.template",
    "systemd/disk-magician-snapshot.timer.in",
    "systemd/disk-magician-state-commit.timer.in",
    "systemd/disk-magician-evidence-holds.timer.in",
    "systemd/diskm-temp-clean.timer.in",
    "systemd/diskm-scratch-reclaim.timer.in",
    "systemd/diskm-scratch-reclaim.service.in",
    "launchd/com.jleechanorg.disk-magician-scratch-expired.plist.template",
    "systemd/diskm-scratch-expired.service.in",
    "systemd/diskm-scratch-expired.timer.in",
    "launchd/com.jleechanorg.disk-magician-worktree-hygiene.plist.template",
    "systemd/disk-magician-worktree-hygiene.service.in",
    "systemd/disk-magician-worktree-hygiene.timer.in",
    "launchd/com.jleechanorg.disk-magician-session-prune.plist.template",
    "launchd/com.jleechanorg.disk-magician-cleanup-health.plist.template",
    "launchd/com.jleechanorg.disk-magician-log-rotate.plist.template",
    "systemd/diskm-session-prune.service.in",
    "systemd/diskm-session-prune.timer.in",
    "systemd/diskm-cleanup-health.service.in",
    "systemd/diskm-cleanup-health.timer.in",
];

#[test]
fn active_templates_take_every_window_from_time_windows() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let names: Vec<String> = diskm_shadow::time_windows::listing()
        .into_iter()
        .map(|(name, _)| format!("@{name}_SECONDS@"))
        .collect();
    for template in ACTIVE_TEMPLATES {
        let text = std::fs::read_to_string(root.join(template)).unwrap();
        for line in text.lines() {
            let window_line = line.contains("<integer>")
                || line.starts_with("OnBootSec=")
                || line.starts_with("OnUnitActiveSec=")
                || line.starts_with("OnCalendar=")
                || line.starts_with("TimeoutStartSec=");
            if window_line {
                assert!(
                    names.iter().any(|name| line.contains(name)),
                    "{template}: window not taken from time_windows: {line}"
                );
            }
        }
    }
}

#[test]
fn expired_sweep_windows_are_listed() {
    let listing: std::collections::HashMap<_, _> =
        diskm_shadow::time_windows::listing().into_iter().collect();
    let secs = |name: &str| listing[name].as_secs();
    assert_eq!(secs("EXPIRED_SWEEP_INTERVAL"), 3600);
    assert_eq!(secs("EXPIRED_SWEEP_DEADLINE"), 3600);
    assert_eq!(secs("SCAN_DEADLINE"), 1800);
    assert_eq!(secs("INDEX_REFRESH_DEADLINE"), 1800);
    assert_eq!(secs("PREVIEW_CHECK_WINDOW"), 1800);
    assert_eq!(secs("OPEN_FILE_PROBE_TIMEOUT"), 1800);
    assert_eq!(secs("VOLUME_PROBE_TIMEOUT"), 1800);
    assert_eq!(secs("GIT_REMOTE_PROBE_TIMEOUT"), 1800);
    assert_eq!(secs("SERVICE_SHUTDOWN_GRACE"), 300);
    assert_eq!(secs("EXPIRED_SWEEP_SERVICE_TIMEOUT"), 3900);
    assert_eq!(secs("SCRATCH_RECLAIM_TIMEOUT"), 2100);
    assert_eq!(secs("COMPLETED_BUILD_FLOOR"), 14_400);
    assert_eq!(secs("SESSION_STORE_FLOOR"), 30 * 86_400);
    assert_eq!(secs("SESSION_PRUNE_INTERVAL"), 3600);
}

#[test]
fn expired_templates_run_the_expired_sweep() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    for template in [
        "launchd/com.jleechanorg.disk-magician-scratch-expired.plist.template",
        "systemd/diskm-scratch-expired.service.in",
        "launchd/com.jleechanorg.disk-magician-tmp-scratch.plist.template",
        "systemd/diskm-temp-clean.service.in",
    ] {
        let text = read(template);
        assert!(
            text.contains("scratch-sweep")
                && text.contains("--expired")
                && text.contains("--clean"),
            "{template} must run scratch-sweep --expired --clean"
        );
    }
    for template in [
        "launchd/com.jleechanorg.disk-magician-tmp-scratch.plist.template",
        "systemd/diskm-temp-clean.service.in",
    ] {
        let text = read(template);
        assert!(
            text.contains("--root") && text.contains("system-tmp"),
            "{template} must target --root system-tmp"
        );
    }
    for template in [
        "systemd/diskm-scratch-expired.service.in",
        "systemd/diskm-temp-clean.service.in",
    ] {
        assert!(
            read(template).contains("TimeoutStartSec=@EXPIRED_SWEEP_SERVICE_TIMEOUT_SECONDS@"),
            "{template} must leave time for the one-hour operation and receipt grace"
        );
    }
    let timer = read("systemd/diskm-scratch-expired.timer.in");
    for key in ["OnBootSec=", "OnUnitActiveSec="] {
        assert!(
            timer
                .lines()
                .any(|l| l.starts_with(key) && l.contains("@EXPIRED_SWEEP_INTERVAL_SECONDS@")),
            "timer {key} must use the interval placeholder"
        );
    }
    assert!(
        !timer.contains("scratch-sweep"),
        "a timer carries no command"
    );
}

#[test]
fn worktree_hygiene_windows_are_exposed_by_cli() {
    let output = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .arg("time-windows")
        .output()
        .unwrap();
    assert!(output.status.success(), "diskm time-windows failed");
    let windows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(windows["WORKTREE_FLOOR_SECONDS"], 14_400);
    assert_eq!(windows["WORKTREE_HYGIENE_INTERVAL_SECONDS"], 3_600);
}

#[test]
fn installed_worktree_schedulers_inherit_the_central_floor() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for template in [
        "launchd/com.jleechanorg.disk-magician-worktree-hygiene.plist.template",
        "systemd/disk-magician-worktree-hygiene.service.in",
    ] {
        let command = std::fs::read_to_string(root.join(template)).unwrap();
        assert!(
            command.contains("worktree-archive"),
            "{template} must run archive"
        );
        assert!(
            !command.contains("worktree-archive --min-days"),
            "{template} overrides central floor"
        );
        assert!(
            !command.contains("worktree-archive --min-hours"),
            "{template} overrides central floor"
        );
    }
}

#[test]
fn installed_worktree_schedulers_archive_with_standing_approval() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for template in [
        "launchd/com.jleechanorg.disk-magician-worktree-hygiene.plist.template",
        "systemd/disk-magician-worktree-hygiene.service.in",
    ] {
        let text = std::fs::read_to_string(root.join(template)).unwrap();
        assert!(
            text.contains("worktree-archive --clean"),
            "{template} must archive"
        );
        assert!(
            text.contains("WORKTREE_APPROVED"),
            "{template} needs standing approval"
        );
    }
}

#[test]
fn cleanup_health_window_and_templates_exist_and_render_validly() {
    let listing: std::collections::HashMap<_, _> =
        diskm_shadow::time_windows::listing().into_iter().collect();
    assert_eq!(listing["CLEANUP_HEALTH_INTERVAL"].as_secs(), 3600);
    assert_eq!(
        listing["CLEANUP_HEALTH_RECEIPT_STALE_AFTER"].as_secs(),
        86_400
    );
    assert_eq!(
        listing["CLEANUP_HEALTH_CLOCK_SKEW_TOLERANCE"].as_secs(),
        300
    );
    let out = Command::new(env!("CARGO_BIN_EXE_diskm"))
        .arg("time-windows")
        .output()
        .unwrap();
    assert!(out.status.success());
    let windows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(windows["CLEANUP_HEALTH_INTERVAL_SECONDS"], 3600);
    assert_eq!(
        windows["CLEANUP_HEALTH_RECEIPT_STALE_AFTER_SECONDS"],
        86_400
    );
    assert_eq!(windows["CLEANUP_HEALTH_CLOCK_SKEW_TOLERANCE_SECONDS"], 300);

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for template in [
        "launchd/com.jleechanorg.disk-magician-cleanup-health.plist.template",
        "launchd/com.jleechanorg.disk-magician-log-rotate.plist.template",
        "systemd/diskm-cleanup-health.timer.in",
    ] {
        let text = std::fs::read_to_string(root.join(template)).unwrap();
        assert!(!text.is_empty(), "{template}");
        assert!(
            text.contains("@CLEANUP_HEALTH_INTERVAL_SECONDS@"),
            "{template}"
        );
    }
    let systemd_files = [
        "systemd/diskm-cleanup-health.service.in",
        "systemd/diskm-cleanup-health.timer.in",
    ];
    for template in systemd_files {
        let text = std::fs::read_to_string(root.join(template)).unwrap();
        assert!(!text.contains("rotate-logs"), "{template}");
    }
    assert!(
        !root.join("systemd/diskm-log-rotate.service.in").exists(),
        "log rotation is macOS-only"
    );
}

#[test]
fn cleanup_health_plists_render_and_parse() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for template in [
        "launchd/com.jleechanorg.disk-magician-cleanup-health.plist.template",
        "launchd/com.jleechanorg.disk-magician-log-rotate.plist.template",
    ] {
        let text = std::fs::read_to_string(root.join(template)).unwrap();
        assert!(text.starts_with("<?xml"), "{template}");
        assert!(
            text.contains("<plist version=\"1.0\">") && text.contains("</plist>"),
            "{template}"
        );
        let out = test_output().join(format!(
            "diskm-render-{}-{}.plist",
            std::process::id(),
            template.len()
        ));
        let status = Command::new("python3")
            .arg(root.join("scripts/render_template.py"))
            .arg(root.join(template))
            .arg(&out)
            .arg("--diskm")
            .arg(env!("CARGO_BIN_EXE_diskm"))
            .status()
            .unwrap();
        assert!(status.success(), "failed to render {template}");
        let rendered = std::fs::read_to_string(&out).unwrap();
        assert!(
            !rendered.contains('@'),
            "unfilled placeholder in {template}"
        );
        let expected = if template.contains("cleanup-health") {
            "cleanup-health"
        } else {
            "rotate-logs"
        };
        assert!(
            rendered.contains(&format!("<string>{expected}</string>")),
            "{template}"
        );
        if expected == "cleanup-health" {
            let home = std::env::var("HOME").unwrap();
            assert!(rendered.contains("<string>--state-dir</string>"));
            assert!(rendered.contains(&format!("<string>{home}/.disk_magician_state</string>")));
            assert!(rendered.contains("<string>/System/Volumes/Data</string>"));
            assert!(rendered.contains("<string>--log-dir</string>"));
            assert!(rendered.contains(&format!("<string>{home}/Library/Logs</string>")));
            assert!(rendered.contains("<string>--json</string>"));
        } else {
            assert!(rendered.contains("<string>--clean</string>"));
            assert!(rendered.contains("<string>--json</string>"));
        }
        let status = Command::new("python3")
            .args([
                "-c",
                "import plistlib,sys; plistlib.load(open(sys.argv[1],'rb'))",
            ])
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success(), "{template} did not parse as plist");
        let _ = std::fs::remove_file(&out);
    }
}

#[test]
fn cleanup_health_systemd_renders_paths_and_service_flags() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let rendered = test_output().join(format!(
        "diskm-render-{}-cleanup-health.service",
        std::process::id()
    ));
    let status = Command::new("python3")
        .arg(root.join("scripts/render_template.py"))
        .arg(root.join("systemd/diskm-cleanup-health.service.in"))
        .arg(&rendered)
        .arg("--diskm")
        .arg(env!("CARGO_BIN_EXE_diskm"))
        .arg("--set")
        .arg("STATE_PATH=/state with spaces")
        .arg("--set")
        .arg("ROOT_PATH=/")
        .status()
        .unwrap();
    assert!(status.success());
    let text = std::fs::read_to_string(&rendered).unwrap();
    assert!(!text.contains('@'), "unfilled systemd placeholder: {text}");
    assert!(
        text.contains("cleanup-health --state-dir \"/state with spaces\" --root \"/\" --json"),
        "{text}"
    );
    assert!(
        text.contains("Environment=\"DISK_MAGICIAN_STATE_DIR=/state with spaces\""),
        "{text}"
    );
    assert!(
        text.contains("DISK_MAGICIAN_TRIGGER=cleanup-health-timer"),
        "{text}"
    );
    assert!(!text.contains("rotate-logs"), "log rotation is macOS-only");
    let _ = std::fs::remove_file(&rendered);
}

#[test]
fn content_floor_env_var_reaches_a_real_run() {
    // A real subprocess proves the variable is read, without depending on a Scratch
    // volume being configured (CI has none, and `scratch-qualify` errors out there).
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let run = |value: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskm"));
        cmd.current_dir(&root)
            .arg("time-windows")
            .stdout(std::process::Stdio::piped());
        match value {
            Some(v) => cmd.env("DISK_MAGICIAN_CONTENT_FLOOR_HOURS", v),
            None => cmd.env_remove("DISK_MAGICIAN_CONTENT_FLOOR_HOURS"),
        };
        assert!(
            cmd.output().unwrap().status.success(),
            "time-windows failed"
        );
        String::from_utf8_lossy(&cmd.output().unwrap().stdout).to_string()
    };
    assert!(run(None).contains("CONTENT_FLOOR_SECONDS"));
    // Malformed and out-of-range values must not change the reported window.
    for bad in ["bogus", "", "0", "1", "3", "99999", "-5"] {
        assert!(
            run(Some(bad)).contains("14400"),
            "value {bad:?} must fall back to 4 h"
        );
    }
}

#[test]
fn malformed_floor_env_falls_back_to_the_constant() {
    use diskm_shadow::time_windows::{resolved_content_floor_hours, CONTENT_FLOOR_HOURS};
    for bad in ["", "bogus", "0", "1", "3", "99999"] {
        // SAFETY: single-threaded assertion helper; no other thread reads this var.
        std::env::set_var("DISK_MAGICIAN_CONTENT_FLOOR_HOURS", bad);
        assert_eq!(
            resolved_content_floor_hours(),
            CONTENT_FLOOR_HOURS,
            "value {bad:?} must fall back to the constant"
        );
    }
    std::env::set_var("DISK_MAGICIAN_CONTENT_FLOOR_HOURS", "6");
    assert_eq!(resolved_content_floor_hours(), 6);
    std::env::remove_var("DISK_MAGICIAN_CONTENT_FLOOR_HOURS");
}

#[test]
fn automatic_cleanup_floor_is_absolute_and_override_can_only_raise_it() {
    use diskm_shadow::time_windows::{
        validate_automatic_min_hours, AUTOMATIC_CLEANUP_MIN_HOURS, CONTENT_FLOOR_HOURS,
    };
    assert_eq!(CONTENT_FLOOR_HOURS, 4);
    assert_eq!(CONTENT_FLOOR_HOURS, AUTOMATIC_CLEANUP_MIN_HOURS);
    assert!(validate_automatic_min_hours(3).is_err());
    assert_eq!(validate_automatic_min_hours(4).unwrap(), 4);
    assert_eq!(validate_automatic_min_hours(48).unwrap(), 48);
}

#[test]
fn expired_service_has_terminal_receipt_headroom() {
    let template = include_str!("../../systemd/diskm-scratch-expired.service.in");
    let listing: std::collections::HashMap<_, _> =
        diskm_shadow::time_windows::listing().into_iter().collect();
    assert!(template.contains("TimeoutStartSec=@EXPIRED_SWEEP_SERVICE_TIMEOUT_SECONDS@"));
    assert!(listing["EXPIRED_SWEEP_SERVICE_TIMEOUT"] > listing["EXPIRED_SWEEP_DEADLINE"]);
}

fn test_output() -> std::path::PathBuf {
    std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}
