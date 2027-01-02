//! Pressure and hourly jobs share the same transactional cleaner.
use crate::{job_receipt, preview, scratch_lease};
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

pub fn disposable_output(path: &Path) -> bool {
    if path.to_str().is_none() {
        return false;
    }
    if path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy().to_ascii_lowercase();
        name.starts_with('.')
            || matches!(name.as_str(), "evidence" | "memory" | "memories")
            || crate::session_prune::has_db_ext(&name)
            || [
                ".sqlite",
                ".env",
                "secret",
                "credential",
                "token",
                "private-key",
            ]
            .iter()
            .any(|needle| name.contains(needle))
    }) {
        return false;
    }
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    const OUTPUTS: &[&str] = &[
        "png", "jpg", "jpeg", "webp", "gif", "mp4", "mov", "webm", "mkv", "wav", "mp3", "flac",
    ];
    OUTPUTS
        .iter()
        .any(|suffix| extension.eq_ignore_ascii_case(suffix))
}

#[derive(Clone)]
pub struct Options {
    pub clean: bool,
    pub system_tmp: bool,
    pub tmp_root: Option<PathBuf>,
    pub min_hours: u32,
    pub build_hours: u32,
    pub verified_backup: Option<PathBuf>,
    pub verified_handoff: Option<PathBuf>,
    pub deadline: Duration,
    pub paths: Vec<PathBuf>,
    /// Hourly mode: remove every expired folder of the registered Scratch
    /// root, whatever the capacity.
    pub expired: bool,
    pub outputs: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            clean: false,
            system_tmp: false,
            tmp_root: None,
            min_hours: crate::time_windows::CONTENT_FLOOR_HOURS,
            build_hours: crate::time_windows::COMPLETED_BUILD_HOURS,
            verified_backup: None,
            verified_handoff: None,
            deadline: crate::time_windows::SCAN_DEADLINE,
            paths: Vec::new(),
            expired: false,
            outputs: false,
        }
    }
}

pub fn directory_budget(options: &Options) -> Duration {
    if output_followup(options) {
        options.deadline - (options.deadline / 3).min(crate::time_windows::SCAN_DEADLINE)
    } else {
        options.deadline
    }
}

pub fn output_followup(options: &Options) -> bool {
    options.expired && !options.system_tmp && options.paths.is_empty()
}

pub fn run(options: &Options) -> io::Result<(Value, bool)> {
    if !options.system_tmp || options.tmp_root.is_some() {
        return run_root(options);
    }
    let roots = scratch_lease::temp_roots()?;
    let resolve = |path: &PathBuf| match (path.parent().map(fs::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.clone(),
    };
    let paths: Vec<_> = options.paths.iter().map(resolve).collect();
    if (paths.iter()).any(|path| !roots.iter().any(|root| path.starts_with(root))) {
        let reason = "not an exact expired Scratch candidate";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, reason));
    }
    let deadline = Instant::now() + options.deadline;
    let (mut reports, mut complete) = (Vec::new(), true);
    for root in roots {
        let own: Vec<_> = (paths.iter())
            .filter(|path| path.starts_with(&root))
            .cloned()
            .collect();
        if own.is_empty() && !paths.is_empty() {
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            complete = false;
            reports.push(json!({"root":root,"status":"deadline","removed":0}));
            continue;
        }
        let (report, done) = run_root(&Options {
            tmp_root: Some(root),
            paths: own,
            deadline: remaining,
            ..options.clone()
        })?;
        reports.push(report);
        complete &= done;
    }
    Ok(match reports.len() {
        1 => (reports.remove(0), complete),
        _ => (json!({"roots": reports}), complete),
    })
}

// A cleanup objective only. Job admission and intervention use their own reserve.
const HOST_TARGET: u64 = 200 << 30;

fn host_available(sample: &Value, host: &str) -> Option<u64> {
    sample["constraints"]
        .as_array()?
        .iter()
        .find(|pool| pool["path"] == host)?["df_available_bytes"]
        .as_u64()
}

fn pressure_due(sample: &Value, available: Option<u64>) -> bool {
    sample["percent"].as_f64().is_some_and(|p| p >= 70.0)
        || available.is_some_and(|free| free < HOST_TARGET)
}

// Launchd already runs hourly expiry. Avoid a duplicate full inventory on
// each pressure sample unless a constrained pool reaches the admission floor.
fn emergency_scan(sample: &Value) -> bool {
    sample["free_bytes"]
        .as_u64()
        .is_some_and(|free| free <= crate::run_admission::SAFETY_RESERVE)
}

fn goal_report(before: Option<u64>, after: Option<u64>) -> Value {
    json!({"target_bytes":HOST_TARGET,"before_bytes":before,"after_bytes":after,
        "deficit_bytes":after.map(|n| HOST_TARGET.saturating_sub(n)),
        "net_bytes":before.zip(after).map(|(a,b)| i128::from(b) - i128::from(a))})
}

fn timer_scope(options: &Options, trigger: &str) -> bool {
    options.clean
        && !options.system_tmp
        && !options.outputs
        && options.paths.is_empty()
        && (matches!(trigger, "timer" | "scratch-pressure-timer")
            || (trigger == "scratch-expired-timer" && options.expired))
}

pub(crate) fn scheduled_full(options: &Options) -> bool {
    timer_scope(
        options,
        &std::env::var("DISK_MAGICIAN_TRIGGER").unwrap_or_default(),
    )
}

fn host_df() -> Option<u64> {
    crate::status::read_capacity(Path::new(crate::pressure::HOST))
        .ok()
        .map(|s| s.available_bytes)
}

fn run_root(options: &Options) -> io::Result<(Value, bool)> {
    let started = SystemTime::now();
    let state = job_receipt::state_dir(None)?;
    let mut precondition = Value::Null;
    let scheduled = scheduled_full(options);
    let before = scheduled.then(host_df).flatten();
    let mut result = if scheduled && !options.expired {
        pressure_tick(&state, options, &mut precondition)
    } else if options.clean
        && !options.expired
        && !options.outputs
        && !crate::pressure::sample()?["percent"]
            .as_f64()
            .is_some_and(|p| p >= 70.0)
    {
        Ok((json!({"status":"below_trigger","removed":0}), true))
    } else {
        sweep(&state, options, &mut precondition).map(|(body, done, _)| (body, done))
    };
    let mut failure = Value::Null;
    if scheduled {
        // Measure independently of pressure sampling, even on a busy lock or skipped pass.
        let body = match &mut result {
            Ok((report, _)) => report,
            Err(_) => &mut failure,
        };
        body["host_goal"] = goal_report(before, host_df());
    }
    let reason;
    let (postcondition, completion) = match &result {
        Ok((report, true)) => (report.clone(), job_receipt::Completion::Success),
        Ok((report, false)) => (
            report.clone(),
            job_receipt::Completion::Partial(report["status"].as_str().unwrap_or("partial")),
        ),
        Err(error) => {
            reason = error.to_string();
            (failure, job_receipt::Completion::Error(&reason))
        }
    };
    job_receipt::publish_terminal(
        &state,
        ["scratch_sweep", "tmp_sweep"][usize::from(options.system_tmp)],
        started,
        completion,
        precondition,
        postcondition,
        json!({"committed":false,"pushed":false,"status":"local_only"}),
    )?;
    result
}

// Scheduled pressure reuses hourly eligibility, including whole builds.
// The manual pressure preview remains local to its requested scope.
fn pressure_tick(
    state: &Path,
    options: &Options,
    precondition: &mut Value,
) -> io::Result<(Value, bool)> {
    let end = Instant::now() + options.deadline;
    let lock = crate::evidence_holds::UpdateLock::acquire_named_before(state, "pressure.lock", end);
    let lock = match lock {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            return Ok((json!({"status":"pressure_lock_timeout","removed":0}), false));
        }
        Err(error) => return Err(error),
    };
    let mut before = crate::pressure::sample()?;
    let host = std::process::Command::new("hostname").output()?;
    if !host.status.success() {
        return Err(io::Error::other("hostname unavailable"));
    }
    before["host"] = json!(String::from_utf8_lossy(&host.stdout).trim());
    let initial = host_available(&before, crate::pressure::HOST);
    let due = pressure_due(&before, initial);
    if due {
        before["unmanaged"] = crate::writers::sample(state, &before["constraints"], false)
            .unwrap_or_else(|_| json!({"incomplete":true,"writers":[],"reason":"probe_failed"}));
    }
    // Start the critical warning before a long recovery sweep. Only the
    // remeasurement after cleanup may nominate a managed writer for STOP.
    let warning = before["percent"].as_f64().filter(|p| *p >= 90.).map(|_| {
        let mut alert = before.clone();
        let dir = state.to_owned();
        std::thread::spawn(move || {
            crate::incident::routes(&mut alert);
            crate::incident::observe(&dir, &alert)
        })
    });
    let background = std::env::var_os("DISKM_BACKGROUND").is_some();
    let scan = due && (!background || emergency_scan(&before));
    let result = if scan {
        let _slot = if background {
            crate::evidence_holds::UpdateLock::try_named(state, "launchd-maintenance.lock")?
        } else {
            None
        };
        if background && _slot.is_none() {
            Ok((
                json!({"status":"maintenance_busy","removed":0}),
                false,
                Vec::new(),
            ))
        } else {
            let remaining = end.saturating_duration_since(Instant::now());
            sweep(
                state,
                &Options {
                    expired: true,
                    deadline: remaining,
                    ..options.clone()
                },
                precondition,
            )
        }
    } else {
        Ok((
            json!({"status":if due {"hourly_expiry"} else {"below_trigger"},"removed":0}),
            true,
            Vec::new(),
        ))
    };
    let mut sample = if due {
        crate::pressure::sample()?
    } else {
        before.clone()
    };
    sample["host"] = before["host"].clone();
    sample["unmanaged"] = before["unmanaged"].take();
    *precondition = json!({"capacity":before,"sweep":precondition.take()});
    let (mut report, mut done, inventory) = result.unwrap_or_else(|e| {
        (
            json!({"status":"sweep_failed","error":e.to_string()}),
            false,
            Vec::new(),
        )
    });
    if sample["incomplete"] == true {
        report["capacity_gap"] = sample.clone();
        done = false;
    }
    report["sweep_status"] = report["status"].clone();
    crate::intervention::measure(state, &mut sample, &inventory, done && (scan || !due))?;
    drop(lock);
    let warning = warning.map(|worker| {
        worker
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("critical alert worker failed")))
    });
    crate::incident::routes(&mut sample);
    let incident = crate::incident::observe(state, &sample)?;
    let collect = warning
        .as_ref()
        .is_some_and(|result| result.as_ref().is_ok_and(|v| v["collect"] == true));
    if let Some(result) = warning {
        report["critical_warning"] = result
            .map(|v| json!({"incident":v["incident"],"pending":v["pending"]}))
            .unwrap_or_else(|e| json!({"error":e.to_string()}));
    }
    if collect || incident["collect"] == true {
        if let Err(error) = crate::snapshot::incident(state) {
            report["snapshot_error"] = json!(error.to_string());
            done = false;
        }
    }
    if sample["percent"].as_f64().is_some_and(|p| p >= 90.0) {
        report["status"] = json!("pressure_unresolved");
        done = false;
    }
    report["incident"] = incident;
    report["capacity"] = sample;
    Ok((report, done))
}

fn sweep(
    state: &Path,
    options: &Options,
    precondition: &mut Value,
) -> io::Result<(Value, bool, Vec<Value>)> {
    let end = Instant::now() + options.deadline;
    let _exclusive = if options.clean && !options.system_tmp {
        let lock = if scheduled_full(options) {
            crate::evidence_holds::UpdateLock::acquire_named_before(
                state,
                "scratch-clean.lock",
                end,
            )
        } else {
            crate::evidence_holds::UpdateLock::try_named(state, "scratch-clean.lock")?
                .ok_or_else(|| io::ErrorKind::TimedOut.into())
        };
        match lock {
            Ok(lock) => Some(lock),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                return Ok((
                    json!({"status":if scheduled_full(options) {"scratch_cleanup_lock_timeout"}else{"scratch_cleanup_already_running"},"removed":0}),
                    false,
                    Vec::new(),
                ));
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let cache = match options.paths.as_slice() {
        [path] if options.expired && !options.system_tmp && options.verified_handoff.is_some() => {
            super::owner_handoff::cache_parent(path)
        }
        _ => None,
    };
    let (root, device) = if let Some(root) = cache {
        let meta = fs::symlink_metadata(&root)?;
        if root.canonicalize()? != root
            || !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.dev() != fs::metadata(root.parent().unwrap())?.dev()
        {
            return Err(io::Error::other("unsafe cache root"));
        }
        (root, meta.dev())
    } else if options.system_tmp {
        let root = options
            .tmp_root
            .clone()
            .map_or_else(scratch_lease::temp_path, Ok)?;
        (root.clone(), fs::symlink_metadata(&root)?.dev())
    } else {
        preview::registered_scratch().map_err(|e| {
            let kind = if options.expired {
                io::ErrorKind::InvalidInput
            } else {
                e.kind()
            };
            io::Error::new(kind, e)
        })?
    };
    if options.outputs && (options.system_tmp || options.expired) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "incompatible output mode",
        ));
    }
    let mut units = options.clone();
    units.deadline = directory_budget(options).min(end.saturating_duration_since(Instant::now()));
    let (mut report, complete, inventory) =
        crate::scratch_expired::run(state, &units, &root, device, precondition)?;
    if !output_followup(options) {
        return Ok((report, complete, inventory));
    }
    let files = Options {
        expired: false,
        outputs: true,
        deadline: end.saturating_duration_since(Instant::now()),
        ..options.clone()
    };
    let (outputs, done, _) =
        crate::scratch_expired::run(state, &files, &root, device, &mut Value::Null).unwrap_or_else(
            |error| {
                (
                    json!({"status":"error","error":error.to_string()}),
                    false,
                    Vec::new(),
                )
            },
        );
    report["outputs"] = outputs;
    if scheduled_full(options)
        && std::env::var("DISK_MAGICIAN_TRIGGER").as_deref() != Ok("scratch-pressure-timer")
    {
        match job_receipt::compress_history(state, end) {
            Ok(saved) => report["history_saved_bytes"] = json!(saved),
            Err(e) => report["history_error"] = json!(e.to_string()),
        }
    }

    if !done && complete {
        report["status"] = json!("partial");
    }
    Ok((report, complete && done, inventory))
}

#[cfg(test)]
#[path = "../tests/unit/host_goal.rs"]
mod host_goal;
