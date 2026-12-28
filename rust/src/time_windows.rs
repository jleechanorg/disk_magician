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

/// Bounded scan budget for `scan`, `scratch-qualify`, `scratch-sweep` and
/// manifest qualification. `--deadline-ms` overrides it.
pub const SCAN_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Budget for `scratch-index refresh`. `--deadline-ms` overrides it.
pub const INDEX_REFRESH_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Upper bound for one subtree verification inside preview.
pub const PREVIEW_CHECK_WINDOW: Duration = Duration::from_secs(30 * 60);

/// Open-file probe (`lsof`) timeout during staged removal.
pub const OPEN_FILE_PROBE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Scratch volume identity probe (`diskutil`/`blkid`) timeout.
pub const VOLUME_PROBE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Poll interval while waiting on any probe subprocess.
pub const PROBE_POLL: Duration = Duration::from_millis(20);

/// Default `history` window in days (7 or 30 are supported).
pub const HISTORY_DAYS: u32 = 7;

/// Age after which the reclaim report is flagged stale, in hours.
/// `DISK_MAGICIAN_LEDGER_STALE_HOURS` overrides it.
pub const LEDGER_STALE_HOURS: f64 = 48.0;

/// A snapshot older than this is reported stale by `status`.
pub const SNAPSHOT_STALE_AFTER: Duration = Duration::from_secs(36 * 60 * 60);

/// Scheduler cadences and run budgets. Templates in `launchd/` and `systemd/`
/// carry `@<NAME>_SECONDS@` placeholders that `scripts/render_template.py`
/// fills from `diskm time-windows`.
pub const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
pub const SCRATCH_PRESSURE_INTERVAL: Duration = Duration::from_secs(20 * 60);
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

/// Shared by all pane queries for one sweep report (operator request, Dec 15).
pub const RECORDER_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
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

/// Receipts older than this are reported stale by cleanup-health.
pub const CLEANUP_HEALTH_RECEIPT_STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// Allow small clock differences between a host and its receipt producer.
pub const CLEANUP_HEALTH_CLOCK_SKEW_TOLERANCE: Duration = Duration::from_secs(5 * 60);
pub const CLEANUP_HEALTH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Every window above, by placeholder name.
pub fn listing() -> Vec<(&'static str, Duration)> {
    let hours = |h: u32| Duration::from_secs(u64::from(h) * 3600);
    vec![
        ("CONTENT_FLOOR", hours(CONTENT_FLOOR_HOURS)),
        ("COMPLETED_BUILD_FLOOR", hours(COMPLETED_BUILD_HOURS)),
        ("SCAN_DEADLINE", SCAN_DEADLINE),
        ("INDEX_REFRESH_DEADLINE", INDEX_REFRESH_DEADLINE),
        ("PREVIEW_CHECK_WINDOW", PREVIEW_CHECK_WINDOW),
        ("OPEN_FILE_PROBE_TIMEOUT", OPEN_FILE_PROBE_TIMEOUT),
        ("VOLUME_PROBE_TIMEOUT", VOLUME_PROBE_TIMEOUT),
        ("PROBE_POLL", PROBE_POLL),
        (
            "HISTORY",
            Duration::from_secs(u64::from(HISTORY_DAYS) * 86_400),
        ),
        (
            "LEDGER_STALE",
            Duration::from_secs_f64(LEDGER_STALE_HOURS * 3600.0),
        ),
        ("SNAPSHOT_STALE_AFTER", SNAPSHOT_STALE_AFTER),
        ("SNAPSHOT_INTERVAL", SNAPSHOT_INTERVAL),
        ("SCRATCH_PRESSURE_INTERVAL", SCRATCH_PRESSURE_INTERVAL),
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
        ("RECORDER_PROBE_TIMEOUT", RECORDER_PROBE_TIMEOUT),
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
        (
            "CLEANUP_HEALTH_RECEIPT_STALE_AFTER",
            CLEANUP_HEALTH_RECEIPT_STALE_AFTER,
        ),
        (
            "CLEANUP_HEALTH_CLOCK_SKEW_TOLERANCE",
            CLEANUP_HEALTH_CLOCK_SKEW_TOLERANCE,
        ),
        ("CLEANUP_HEALTH_INTERVAL", CLEANUP_HEALTH_INTERVAL),
    ]
}
