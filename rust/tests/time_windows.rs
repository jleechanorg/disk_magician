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
    "launchd/com.jleechanorg.disk-magician-log-rotate.plist.template",
    "launchd/com.jleechanorg.disk-magician-git-packs.plist.template",
    "systemd/diskm-session-prune.service.in",
    "systemd/diskm-session-prune.timer.in",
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
            !command.contains("--min-days"),
            "{template} overrides central floor"
        );
        assert!(
            !command.contains("--min-hours"),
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
            if template.starts_with("launchd/") {
                let args: Vec<_> = text
                    .lines()
                    .filter_map(|line| {
                        line.trim()
                            .strip_prefix("<string>")?
                            .strip_suffix("</string>")
                    })
                    .collect();
                args.windows(3)
                    .any(|a| a == ["@HOME@/.local/bin/diskm", "worktree-archive", "--clean"])
            } else {
                text.contains("ExecStart=\"%h/.local/bin/diskm\" worktree-archive --clean")
            },
            "{template} must archive"
        );
        assert!(
            text.contains("WORKTREE_APPROVED") && !text.contains("worktree-slim"),
            "{template} needs standing approval"
        );
    }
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

#[test]
fn backup_jobs_can_resolve_the_installed_cloud_client() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (mac, linux) in [
        ("scratch-expired", "scratch-expired"),
        ("scratch-pressure", "scratch-reclaim"),
        ("session-prune", "session-prune"),
    ] {
        for (path, dir) in [
            (
                format!("launchd/com.jleechanorg.disk-magician-{mac}.plist.template"),
                "/opt/homebrew/bin",
            ),
            (format!("systemd/diskm-{linux}.service.in"), "/snap/bin"),
        ] {
            let text = std::fs::read_to_string(repo.join(&path)).unwrap();
            assert!(
                text.contains("PATH") && text.contains(dir) && text.contains("/usr/sbin"),
                "{path} must include {dir} and /usr/sbin for cloud and mount tools"
            );
        }
    }
}

#[test]
fn launchd_maintenance_serializes_without_blocking_manual_commands() {
    use std::os::fd::AsRawFd;
    use std::process::Stdio;
    use std::time::Duration;
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("launchd-slot-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let f = std::fs::File::create(dir.join("launchd-maintenance.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskm"));
    cmd.arg("time-windows")
        .stdout(Stdio::null())
        .env("DISK_MAGICIAN_STATE_DIR", &dir);
    let mut child = cmd.env("DISKM_BACKGROUND", "1").spawn().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(child.try_wait().unwrap().is_none());
    assert!(cmd
        .env_remove("DISKM_BACKGROUND")
        .status()
        .unwrap()
        .success());
    drop(f);
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn installed_config_and_environment_control_effective_windows() {
    let base = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("window-{}.json", std::process::id()));
    let check = |config: &str, env: Option<(&str, &str)>| {
        std::fs::write(&base, config).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_diskm"));
        cmd.arg("time-windows")
            .env("DISK_MAGICIAN_CONFIG", &base)
            .env_remove("DISK_MAGICIAN_CONTENT_FLOOR_HOURS")
            .env_remove("DISK_MAGICIAN_EVIDENCE_BACKUP_HOURS");
        if let Some((f, b)) = env {
            cmd.env("DISK_MAGICIAN_CONTENT_FLOOR_HOURS", f)
                .env("DISK_MAGICIAN_EVIDENCE_BACKUP_HOURS", b);
        }
        cmd.output().unwrap()
    };
    let cfg = r#"{"content_floor_hours":8,"evidence_backup_hours":72}"#;
    for (doc, vars, f, b) in [
        ("{}", None, 4, 48),
        (cfg, None, 8, 72),
        (cfg, Some(("6", "36")), 6, 36),
    ] {
        let out = check(doc, vars);
        assert!(out.status.success(), "{:?}", out.stderr);
        let q: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        for key in [
            "CONTENT_FLOOR_SECONDS",
            "WORKTREE_FLOOR_SECONDS",
            "COMPLETED_BUILD_FLOOR_SECONDS",
        ] {
            assert_eq!(q[key], f * 3600);
        }
        assert_eq!(q["EVIDENCE_BACKUP_SECONDS"], b * 3600);
    }
    for bad in [
        "null",
        r#"{"content_floor_hours":0}"#,
        r#"{"content_floor_hours":6,"evidence_backup_hours":5}"#,
        r#"{"evidence_backup_hours":"oops"}"#,
    ] {
        assert!(!check(bad, None).status.success());
    }
    for bad in ["bogus", "", "0", "1", "3", "99999", "-5"] {
        assert!(!check(cfg, Some((bad, "12"))).status.success());
    }
    std::fs::remove_file(base).unwrap();
}
