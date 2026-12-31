//! Every default time window, defined once. Callers may override a window per
//! invocation through its documented flag or variable; no other source file,
//! scheduler template or document may restate these values.

use std::time::Duration;

/// Content-inactivity floor for disposable cleanup, in hours
/// (approved redesign 2026-12-28). `--min-hours` may raise it per invocation.
pub const AUTOMATIC_CLEANUP_MIN_HOURS: u32 = 4;
pub const CONTENT_FLOOR_HOURS: u32 = AUTOMATIC_CLEANUP_MIN_HOURS;
/// Inactivity floor after finish for verified `--kind build` runs. The four-hour
/// automatic minimum supersedes the prior shorter exception.
pub const COMPLETED_BUILD_HOURS: u32 = CONTENT_FLOOR_HOURS;
pub const EVIDENCE_BACKUP_HOURS: u32 = 48;

/// Absolute minimum for automatic disposable cleanup, including CLI overrides.
/// Reject automatic cleanup windows below the operator-approved minimum.
pub fn validate_automatic_min_hours(hours: u32) -> Result<u32, String> {
    if hours < AUTOMATIC_CLEANUP_MIN_HOURS {
        Err(format!(
            "automatic cleanup minimum must be at least {AUTOMATIC_CLEANUP_MIN_HOURS} hours"
        ))
    } else {
        Ok(hours)
    }
}

/// The floor for one run: `DISK_MAGICIAN_CONTENT_FLOOR_HOURS` when it parses to a
/// sane hour count at or above the automatic minimum, otherwise
/// `CONTENT_FLOOR_HOURS`. `--min-hours` may raise this value.
pub fn resolved_content_floor_hours() -> u32 {
    std::env::var("DISK_MAGICIAN_CONTENT_FLOOR_HOURS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|hours| (AUTOMATIC_CLEANUP_MIN_HOURS..=8760).contains(hours))
        .unwrap_or(CONTENT_FLOOR_HOURS)
}

/// Bounded discovery budget for `scratch-sweep`. `--deadline-ms` overrides it.
pub const SCAN_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Open-file probe (`lsof`) timeout during staged removal.
pub const OPEN_FILE_PROBE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Scratch volume identity probe (`diskutil`/`blkid`) timeout.
pub const VOLUME_PROBE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Poll interval while waiting on any probe subprocess.
pub const PROBE_POLL: Duration = Duration::from_millis(20);

/// Age after which the reclaim report is flagged stale, in hours.
/// `DISK_MAGICIAN_LEDGER_STALE_HOURS` overrides it.
pub const LEDGER_STALE_HOURS: f64 = 48.0;

// Keep process checks responsive even when output accounting backs off.
pub const RUN_CHILD_POLL: Duration = Duration::from_millis(200);
pub const RUN_SCAN_MAX_DELAY: Duration = Duration::from_secs(6);
pub const RUN_SCAN_NEAR_LIMIT: Duration = Duration::from_secs(1);

/// Scheduler cadences and run budgets. Templates in `launchd/` and `systemd/`
/// carry `@<NAME>_SECONDS@` placeholders that `scripts/render_template.py`
/// fills from `diskm time-windows`.
// Dec 30 Mac CPU relief: leave alert sampling and hourly Scratch expiry intact.
pub const MAC_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(4 * 3600);
pub const MAC_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(8 * 3600);
pub const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
pub const WRITER_SAMPLE_INTERVAL: Duration = Duration::from_secs(15);
pub const SCRATCH_PRESSURE_INTERVAL: Duration = Duration::from_secs(20 * 60);
/// Scheduled pressure-sweep cadence. Separate from SCRATCH_PRESSURE_INTERVAL,
/// which also bounds how long a growth observation stays current for
/// writers/intervention. Raised from the 20-minute pressure interval after
/// the 2026-12-30 CPU audit: each sweep takes 90-460s, so a 20-minute timer
/// ran almost continuously and overlapped the hourly sweeps.
pub const SCRATCH_PRESSURE_SCHEDULE_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub const TEMP_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub const STATE_COMMIT_INTERVAL: Duration = Duration::from_secs(30 * 60);
pub const EVIDENCE_HOLDS_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub const SERVICE_SHUTDOWN_GRACE: Duration = Duration::from_secs(5 * 60);
pub const SCRATCH_RECLAIM_TIMEOUT: Duration = SCAN_DEADLINE.saturating_add(SERVICE_SHUTDOWN_GRACE);
pub const EXPIRED_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub const EXPIRED_SWEEP_DEADLINE: Duration = Duration::from_secs(60 * 60);
/// Service shutdown grace allows durable receipts and final staged-tree handling
/// to finish after the one-hour work deadline.
pub const EXPIRED_SWEEP_SERVICE_TIMEOUT: Duration =
    EXPIRED_SWEEP_DEADLINE.saturating_add(SERVICE_SHUTDOWN_GRACE);

/// Timeout for one `git ls-remote` probe during expired-sweep Git protection.
pub const GIT_REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Timeout for a cmux notification query.
pub const CMUX_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum time one incident notification adapter may block a pressure tick.
pub const INCIDENT_SENDER_TIMEOUT: Duration = Duration::from_secs(45);
/// Default `worktree-archive` uses the shared disposable-content floor.
pub const WORKTREE_ARCHIVE_FLOOR_HOURS: u32 = CONTENT_FLOOR_HOURS;
pub const WORKTREE_HYGIENE_INTERVAL: Duration = EXPIRED_SWEEP_INTERVAL;

/// Standing retention floor for agent session-store pruning, in days
/// (operator decision 2026-12-24, lowered from 90: only files strictly older than this
/// floor are eligible).
pub const SESSION_STORE_FLOOR_DAYS: u32 = 30;
/// Default retention for enumerated Gemini-generated text and media artifacts.
pub const GEMINI_ARTIFACT_FLOOR_DAYS: u32 = 7;
pub const SESSION_PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Every window above, by placeholder name.
pub fn listing() -> Vec<(&'static str, Duration)> {
    let hours = |h: u32| Duration::from_secs(u64::from(h) * 3600);
    vec![
        ("CONTENT_FLOOR", hours(CONTENT_FLOOR_HOURS)),
        ("EVIDENCE_BACKUP", hours(EVIDENCE_BACKUP_HOURS)),
        ("COMPLETED_BUILD_FLOOR", hours(COMPLETED_BUILD_HOURS)),
        ("SCAN_DEADLINE", SCAN_DEADLINE),
        ("OPEN_FILE_PROBE_TIMEOUT", OPEN_FILE_PROBE_TIMEOUT),
        ("VOLUME_PROBE_TIMEOUT", VOLUME_PROBE_TIMEOUT),
        ("PROBE_POLL", PROBE_POLL),
        (
            "LEDGER_STALE",
            Duration::from_secs_f64(LEDGER_STALE_HOURS * 3600.0),
        ),
        ("SNAPSHOT_INTERVAL", SNAPSHOT_INTERVAL),
        ("MAC_MAINTENANCE_INTERVAL", MAC_MAINTENANCE_INTERVAL),
        ("MAC_SNAPSHOT_INTERVAL", MAC_SNAPSHOT_INTERVAL),
        ("WRITER_SAMPLE_INTERVAL", WRITER_SAMPLE_INTERVAL),
        ("SCRATCH_PRESSURE_INTERVAL", SCRATCH_PRESSURE_INTERVAL),
        (
            "SCRATCH_PRESSURE_SCHEDULE_INTERVAL",
            SCRATCH_PRESSURE_SCHEDULE_INTERVAL,
        ),
        ("TEMP_SWEEP_INTERVAL", TEMP_SWEEP_INTERVAL),
        ("STATE_COMMIT_INTERVAL", STATE_COMMIT_INTERVAL),
        ("EVIDENCE_HOLDS_INTERVAL", EVIDENCE_HOLDS_INTERVAL),
        ("SERVICE_SHUTDOWN_GRACE", SERVICE_SHUTDOWN_GRACE),
        ("SCRATCH_RECLAIM_TIMEOUT", SCRATCH_RECLAIM_TIMEOUT),
        ("EXPIRED_SWEEP_INTERVAL", EXPIRED_SWEEP_INTERVAL),
        ("EXPIRED_SWEEP_DEADLINE", EXPIRED_SWEEP_DEADLINE),
        (
            "EXPIRED_SWEEP_SERVICE_TIMEOUT",
            EXPIRED_SWEEP_SERVICE_TIMEOUT,
        ),
        ("GIT_REMOTE_PROBE_TIMEOUT", GIT_REMOTE_PROBE_TIMEOUT),
        ("CMUX_PROBE_TIMEOUT", CMUX_PROBE_TIMEOUT),
        ("INCIDENT_SENDER_TIMEOUT", INCIDENT_SENDER_TIMEOUT),
        ("WORKTREE_FLOOR", hours(WORKTREE_ARCHIVE_FLOOR_HOURS)),
        ("WORKTREE_HYGIENE_INTERVAL", WORKTREE_HYGIENE_INTERVAL),
        (
            "SESSION_STORE_FLOOR",
            Duration::from_secs(u64::from(SESSION_STORE_FLOOR_DAYS) * 86_400),
        ),
        (
            "GEMINI_ARTIFACT_FLOOR",
            Duration::from_secs(u64::from(GEMINI_ARTIFACT_FLOOR_DAYS) * 86_400),
        ),
        ("SESSION_PRUNE_INTERVAL", SESSION_PRUNE_INTERVAL),
    ]
}
