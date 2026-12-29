//! One native Scratch pressure pass. All mutation uses the exact actuator.

use crate::scan::{self, ScanGap as Gap};
use crate::{job_receipt, preview, scratch_lease, scratch_manifest, scratch_target, volume_config};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Deserialize, Serialize)]
struct Discovery(
    (u64, u64),
    Vec<scan::ScanGap>,
    #[serde(default)] Vec<PathBuf>,
    #[serde(default)] Vec<(PathBuf, u64)>,
);

pub type Holds = BTreeMap<&'static str, usize>;

/// Minimum allocated size for a stale, individually recognizable generated output.
pub const LARGE_OUTPUT_MIN_BYTES: u64 = 10 * 1024 * 1024;

/// Operator policy: prioritize known disposable outputs inside eligible builds.
pub fn large_output(path: &Path, allocated_bytes: u64) -> bool {
    allocated_bytes >= LARGE_OUTPUT_MIN_BYTES && disposable_output(path)
}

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
        "o", "a", "dylib", "so", "class", "pyc", "log", "cache",
    ];
    OUTPUTS
        .iter()
        .any(|suffix| extension.eq_ignore_ascii_case(suffix))
}

/// Moves qualifying regular, singly-linked generated files ahead of other paths.
pub fn prioritize_outputs(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|p| std::cmp::Reverse(output_size(p)));
}

fn output_size(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file() && m.nlink() == 1)
        .map(|m| m.blocks().saturating_mul(512))
        .filter(|size| large_output(path, *size))
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct Options {
    pub clean: bool,
    pub system_tmp: bool,
    pub tmp_root: Option<PathBuf>,
    pub min_hours: u32,
    pub build_hours: u32,
    pub limit: usize,
    pub deadline: Duration,
    pub paths: Vec<PathBuf>,
    /// Hourly mode: remove every expired folder of the registered Scratch
    /// root, whatever the capacity.
    pub expired: bool,
    pub large_files: bool,
    pub outputs: bool,
    pub home_godot_cache: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            clean: false,
            system_tmp: false,
            tmp_root: None,
            min_hours: crate::time_windows::CONTENT_FLOOR_HOURS,
            build_hours: crate::time_windows::COMPLETED_BUILD_HOURS,
            limit: 1000,
            deadline: crate::time_windows::SCAN_DEADLINE,
            paths: Vec::new(),
            expired: false,
            large_files: false,
            outputs: false,
            home_godot_cache: false,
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
    options.expired && !options.system_tmp && !options.home_godot_cache && options.paths.is_empty()
}

impl Options {
    fn file_mode(&self) -> bool {
        self.outputs || self.large_files
    }

    fn select_files(&self, paths: &mut Vec<PathBuf>) {
        if self.file_mode() {
            paths.retain(|p| {
                if self.outputs {
                    disposable_output(p)
                } else {
                    output_size(p) != 0
                }
            });
        }
    }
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

fn run_root(options: &Options) -> io::Result<(Value, bool)> {
    let started = SystemTime::now();
    let state = job_receipt::state_dir(None)?;
    let mut precondition = Value::Null;
    let scheduled = options.clean
        && !options.expired
        && !options.system_tmp
        && !options.home_godot_cache
        && !options.file_mode()
        && options.paths.is_empty()
        && matches!(
            std::env::var("DISK_MAGICIAN_TRIGGER").as_deref(),
            Ok("timer" | "scratch-pressure-timer")
        );
    let result = if scheduled {
        pressure_tick(&state, options, started, &mut precondition)
    } else {
        sweep(&state, options, started, &mut precondition)
    };
    let reason;
    let (postcondition, completion) = match &result {
        Ok((report, true)) => (report.clone(), job_receipt::Completion::Success),
        Ok((report, false)) => (
            report.clone(),
            job_receipt::Completion::Partial(report["status"].as_str().unwrap_or("partial")),
        ),
        Err(error) => {
            reason = error.to_string();
            (Value::Null, job_receipt::Completion::Error(&reason))
        }
    };
    job_receipt::publish_terminal(
        &state,
        if options.home_godot_cache {
            "home_godot_cache"
        } else {
            ["scratch_sweep", "tmp_sweep"][usize::from(options.system_tmp)]
        },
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
    started: SystemTime,
    precondition: &mut Value,
) -> io::Result<(Value, bool)> {
    // Only one scheduled pass may qualify and publish a decision for this host.
    use std::os::fd::AsRawFd;
    fs::create_dir_all(state)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state.join("pressure.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let before = crate::pressure::sample()?;
    let due = before["percent"].as_f64().is_some_and(|p| p >= 70.0);
    let result = if due {
        sweep(
            state,
            &Options {
                expired: true,
                ..options.clone()
            },
            started,
            precondition,
        )
    } else {
        Ok((json!({"status":"below_trigger","removed":0}), true))
    };
    let mut sample = if due {
        crate::pressure::sample()?
    } else {
        before.clone()
    };
    let host = std::process::Command::new("hostname").output()?;
    if !host.status.success() {
        return Err(io::Error::other("hostname unavailable"));
    }
    sample["host"] = json!(String::from_utf8_lossy(&host.stdout).trim());
    *precondition = json!({"capacity":before,"sweep":precondition.take()});
    let (mut report, mut done) = result.unwrap_or_else(|e| {
        (
            json!({"status":"sweep_failed","error":e.to_string()}),
            false,
        )
    });
    if sample["incomplete"] == true {
        report["capacity_gap"] = sample.clone();
        done = false;
    }
    crate::intervention::measure(state, &mut sample, &report, done)?;
    crate::incident::routes(&mut sample);
    let incident = crate::incident::observe(state, &sample)?;
    if incident["collect"] == true {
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
    started: SystemTime,
    precondition: &mut Value,
) -> io::Result<(Value, bool)> {
    let (root, device) = if options.home_godot_cache {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("HOME is unset"))?;
        crate::home_godot_cache::root(&home)?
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
    if options.file_mode()
        && (options.system_tmp
            || options.expired
            || options.home_godot_cache
            || (options.large_files && options.outputs))
    {
        return Err(io::Error::other(
            "large files require the Scratch file sweep",
        ));
    }
    if options.expired {
        let end = Instant::now() + options.deadline;
        let mut units = options.clone();
        units.deadline = directory_budget(options);
        let (mut report, complete) =
            crate::scratch_expired::run(state, &units, &root, device, precondition)?;
        if !output_followup(options) {
            return Ok((report, complete));
        }
        let mut private_ok = true;
        if options.clean {
            match private_pass(state, &root, options.min_hours, end) {
                Ok(rows) if !rows.is_empty() => {
                    private_ok = !rows.iter().any(|r| r.get("error").is_some());
                    report["private_media"] = json!(rows);
                }
                Err(e) => {
                    private_ok = false;
                    report["private_media"] = json!({"error":e.to_string()});
                }
                _ => {}
            }
        }
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            report["outputs"] = json!({"status":"deadline"});
            return Ok((report, false));
        }
        let pass = Options {
            expired: false,
            outputs: true,
            deadline: remaining.min(crate::time_windows::SCAN_DEADLINE),
            ..options.clone()
        };
        let (files, done) = match sweep(state, &pass, started, &mut Value::Null) {
            Ok(result) => result,
            Err(error) => (json!({"status":"error","error":error.to_string()}), false),
        };
        report["outputs"] = files;
        if (!done || !private_ok) && complete {
            report["status"] = json!("partial");
        }
        return Ok((report, complete && done && private_ok));
    }
    let operation_deadline = Instant::now() + options.deadline;
    // Keep one third of the job window for staging/removal/finalization. A
    // pressure queue that is large or expensive to inspect must not consume
    // the entire run before the actuator gets a chance to reclaim anything.
    let qualification_deadline = if options.clean {
        operation_deadline
            .checked_sub(options.deadline / 3)
            .unwrap_or(operation_deadline)
    } else {
        operation_deadline
    };
    let recovery = recover_before_sweep(state, &root, options)?;
    let recovered = recovery.iter().all(|entry| entry.get("error").is_none());
    *precondition = json!({"root":root,"min_hours":options.min_hours});
    let file_pass = options.system_tmp || options.file_mode();
    let target_used = if file_pass {
        Some(1)
    } else {
        capacity_target(&root, device, precondition)?
    };
    let Some(target_used) = target_used else {
        return Ok((
            json!({"status":"below_trigger","removed":0,"freed_bytes":null,"recovery":recovery}),
            recovered,
        ));
    };

    let requested = preview::current_cutoff(options.min_hours)?;
    let cutoff = if options.system_tmp || options.home_godot_cache {
        requested
    } else {
        scratch_target::ordinary_cutoff(requested)?
    };
    let scan_options = scan::ScanOptions {
        deadline: options.deadline,
        max_entries: usize::MAX,
    };
    let mut holds = BTreeMap::new();
    let checkpoint =
        (options.clean && !options.system_tmp && options.paths.is_empty()).then(|| {
            state.join(if options.outputs {
                "scratch-outputs-discovery.json"
            } else if options.large_files {
                "scratch-large-discovery.json"
            } else {
                "scratch-discovery.json"
            })
        });
    let discovery_options = scan::ScanOptions {
        deadline: scan_options
            .deadline
            .min(qualification_deadline.saturating_duration_since(Instant::now())),
        ..scan_options
    };
    let (mut paths, scan_complete, gaps) = if !options.paths.is_empty() {
        (options.paths.clone(), true, Vec::new())
    } else if options.system_tmp {
        let (paths, complete) =
            discover_temp(&root, device, cutoff, qualification_deadline, &mut holds)?;
        let gaps = if complete {
            Vec::new()
        } else {
            vec![scan::ScanGap {
                path: root.display().to_string(),
                path_bytes_hex: None,
                kind: scan::ScanGapKind::Deadline,
                message: "temporary root discovery reached the operation deadline".into(),
            }]
        };
        (paths, complete, gaps)
    } else {
        discover(
            &root,
            device,
            cutoff,
            discovery_options,
            &mut holds,
            checkpoint.as_deref(),
            options,
        )?
    };
    let input_count = paths.len();
    if options.file_mode() && !options.paths.is_empty() {
        options.select_files(&mut paths);
        order_queue(&mut paths, options);
    }
    let tag = if root != scratch_lease::temp_path()? {
        "-user"
    } else {
        ""
    };
    let cursor = (options.clean && options.system_tmp && options.paths.is_empty())
        .then(|| state.join(format!("tmp-cursor{tag}.json")));
    if let Some(path) = &cursor {
        if let Some(Some((hours, next))) = preview::load_checkpoint::<Option<(u32, PathBuf)>>(path)?
        {
            if let Some(index) = paths
                .iter()
                .position(|path| *path == next && hours == options.min_hours)
            {
                paths.rotate_left(index);
            }
        }
    }
    let one = !options.paths.is_empty();
    let qualification_options = scan::ScanOptions {
        deadline: scan_options
            .deadline
            .min(qualification_deadline.saturating_duration_since(Instant::now())),
        ..scan_options
    };
    let qualification = qualify_queue(
        &paths,
        &root,
        cutoff,
        qualification_options,
        options.limit,
        one,
    )?;
    let checked = qualification.as_ref().map_or(0, |r| r.entries.len());
    let unchecked = paths.len() - checked;
    if let Some(path) = cursor.filter(|_| checked > 0) {
        preview::write_checkpoint(
            &path,
            &paths.get(checked).map(|next| (options.min_hours, next)),
        )?;
    }
    let mut eligible: Vec<_> = qualification
        .iter()
        .flat_map(|report| &report.entries)
        .filter(|row| row.verdict == "remove")
        .collect();
    if options.large_files {
        eligible.retain(|row| large_output(&row.path, row.allocated_bytes.unwrap_or(0)));
    }
    eligible.sort_unstable_by(|a, b| {
        a.modified_epoch_nanos
            .cmp(&b.modified_epoch_nanos)
            .then_with(|| a.path.cmp(&b.path))
    });
    if !options.system_tmp {
        eligible.sort_by_cached_key(|row| {
            let bytes = row.allocated_bytes.unwrap_or(0);
            std::cmp::Reverse(if options.outputs || large_output(&row.path, bytes) {
                bytes
            } else {
                0
            })
        });
    }
    let plan_complete = scan_complete
        && unchecked == 0
        && !holds.keys().any(|reason| reason.starts_with("deferred:"))
        && qualification.as_ref().is_none_or(|report| report.complete);
    let mut result = json!({"status":"dry_run","outputs":options.outputs,"large_files":options.large_files,"filtered":input_count - paths.len(),"before_epoch_seconds":cutoff,"scan_complete":scan_complete,"gaps":gaps,"unchecked":unchecked,"discovery_holds":holds,
        "qualification":qualification,"eligible":eligible.len(),"removed":0,"freed_bytes":null,"recovery":recovery});
    if !options.clean {
        return Ok((result, plan_complete));
    }
    let manifest = if eligible.is_empty() {
        None
    } else {
        let nominated: Vec<_> = eligible.iter().map(|row| row.path.clone()).collect();
        scratch_manifest::create_sweep_manifest(
            &nominated,
            cutoff,
            options.system_tmp,
            options.large_files,
        )?
    };
    let Some(manifest) = manifest else {
        advance_queue(checkpoint.as_deref(), &paths, checked, std::iter::empty())?;
        result["status"] = json!(if file_pass {
            "age_pass"
        } else {
            "pressure_unresolved"
        });
        return Ok((result, file_pass && plan_complete && recovered));
    };
    let (applied, attempt) = apply_manifest(
        state,
        &root,
        &manifest,
        target_used,
        started,
        operation_deadline,
        None,
    )?;
    let retry = applied.pending_paths.iter().map(|path| root.join(path));
    advance_queue(checkpoint.as_deref(), &paths, checked, retry)?;
    result["status"] = json!(&applied.status);
    result["attempt"] = json!(attempt);
    let removed = applied.receipts.iter().filter(|r| r.result == "removed");
    result["removed"] = json!(removed.count());
    result["apply"] = serde_json::to_value(&applied)?;
    result["volume_used_delta_bytes"] = json!(applied
        .used_before_bytes
        .zip(applied.used_after_bytes)
        .map(|(before, after)| i128::from(after) - i128::from(before)));
    let complete = if file_pass {
        applied.complete && plan_complete
    } else {
        applied.target_reached
    };
    Ok((result, complete && recovered))
}

fn apply_manifest(
    state: &Path,
    root: &Path,
    manifest: &scratch_manifest::Manifest,
    target_used: u64,
    started: SystemTime,
    operation_deadline: Instant,
    receipt: Option<&Value>,
) -> io::Result<(scratch_target::Report, PathBuf)> {
    let state = state.canonicalize()?;
    if state.starts_with(root) {
        return Err(io::Error::other("sweep state must be outside Scratch"));
    }
    let work = state.join("sweeps");
    fs::create_dir_all(&work)?;
    let nonce = started
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let attempt = work.join(format!("{}-{nonce}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&attempt)?;
    let manifest_path = attempt.join("manifest.json");
    let resume = attempt.join("resume.json");
    let proof = receipt.and_then(|r| r["sha256"].as_str());
    let bytes = if let Some(sha) = proof {
        let mut v = serde_json::to_value(manifest)?;
        v["private_sha256"] = json!(sha);
        serde_json::to_vec(&v)?
    } else {
        serde_json::to_vec(manifest)?
    };
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if let Some(record) = receipt {
        write_durable(
            &attempt.join("private-upload.json"),
            &serde_json::to_vec(record)?,
        )?;
    }
    write_durable(&manifest_path, &bytes)?;
    write_durable(
        &attempt.join("request.json"),
        &serde_json::to_vec(&json!({"manifest_sha256":digest,"target_used_bytes":target_used}))?,
    )?;
    File::open(&attempt)?.sync_all()?;
    File::open(&work)?.sync_all()?;
    File::open(&state)?.sync_all()?;
    let applied = scratch_target::apply_with_deadline(
        &manifest_path,
        &digest,
        &resume,
        target_used,
        scratch_target::Selection {
            paths: &[],
            all_entries: true,
            reviewed_sha256: proof,
        },
        None,
        Some(operation_deadline),
    )?;
    Ok((applied, attempt))
}

// AGENTS.md: young loose evidence requires a verified private copy before removal.
fn private_pass(state: &Path, root: &Path, min_hours: u32, end: Instant) -> io::Result<Vec<Value>> {
    let home = PathBuf::from(
        std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME unavailable"))?,
    );
    let config = volume_config::configuration(&home)?;
    let Some(raw) = config.get("scratch_private_media_offload") else {
        return Ok(vec![]);
    };
    let policy: crate::run_handoff::PrivateMedia = serde_json::from_value(raw.clone())?;
    let roots = crate::scratch_expired::independent_media_roots(&home, root)?;
    let mut rows = vec![];
    let observed = SystemTime::now();
    for (rel, digest) in &policy.reviewed {
        if Instant::now() >= end {
            rows.push(json!({"error":"deadline"}));
            break;
        }
        let path = root.join(rel);
        if !path.exists() {
            continue;
        }
        if !roots.iter().any(|r| path.starts_with(r))
            || rel.is_absolute()
            || !disposable_output(rel)
        {
            rows.push(json!({"path":rel,"error":"not independent media"}));
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                rows.push(json!({"path":rel,"error":error.to_string()}));
                continue;
            }
        };
        if !independent_evidence_backup_window(&meta, observed) {
            continue;
        }
        let one = || -> io::Result<Value> {
            scratch_target::check_build_lease_with_media_roots(root, rel, &roots)
                .map_err(io::Error::other)?;
            let now = preview::current_cutoff(min_hours)?;
            let paths = std::slice::from_ref(&path);
            let check = qualify_queue_with_backup_candidate(
                paths,
                root,
                now,
                scan::ScanOptions {
                    deadline: end.saturating_duration_since(Instant::now()),
                    max_entries: usize::MAX,
                },
                1,
                true,
                true,
            )?;
            let q = check
                .filter(|q| q.complete && q.entries.len() == 1)
                .ok_or_else(|| io::Error::other("incomplete private media qualification"))?;
            if q.entries[0].verdict != "private-backup-required" {
                return Ok(json!({"path":rel,"status":"kept"}));
            }
            let manifest = scratch_manifest::create_sweep_manifest(paths, now, false, false)?
                .ok_or_else(|| io::Error::other("unqualified media"))?;
            let identity = manifest.single_file_identity(rel)?;
            let pinned = policy.upload(root, rel, Path::new("gcloud"), end, identity)?;
            let mut record = json!({"path":rel,"sha256":digest,"object":pinned});
            let (result, attempt) = apply_manifest(
                state,
                root,
                &manifest,
                1,
                SystemTime::now(),
                end,
                Some(&record),
            )?;
            record["attempt"] = json!(attempt);
            if !result.complete || !result.pending_paths.is_empty() || result.recovery.is_some() {
                record["error"] = json!("incomplete private media application");
            }
            record["apply"] = serde_json::to_value(&result)?;
            Ok(record)
        };
        rows.push(one().unwrap_or_else(|e| json!({"path":rel,"error":e.to_string()})));
    }
    Ok(rows)
}

/// R4: independent loose evidence from four through 48 hours requires a
/// verified private seven-day copy before the existing staged removal path.
pub fn independent_evidence_backup_window(meta: &fs::Metadata, observed: SystemTime) -> bool {
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(age) = observed.duration_since(modified) else {
        return false;
    };
    age >= Duration::from_secs(
        u64::from(crate::time_windows::AUTOMATIC_CLEANUP_MIN_HOURS) * 60 * 60,
    ) && age <= Duration::from_secs(48 * 60 * 60)
}

/// Qualifies the queue batch by batch until it is exhausted or the deadline passes.
pub fn qualify_queue(
    paths: &[PathBuf],
    root: &Path,
    cutoff: i64,
    scan_options: scan::ScanOptions,
    limit: usize,
    single_batch: bool,
) -> io::Result<Option<scratch_manifest::QualificationReport>> {
    qualify_queue_with_backup_candidate(
        paths,
        root,
        cutoff,
        scan_options,
        limit,
        single_batch,
        false,
    )
}

pub fn qualify_queue_with_backup_candidate(
    paths: &[PathBuf],
    root: &Path,
    cutoff: i64,
    scan_options: scan::ScanOptions,
    limit: usize,
    single_batch: bool,
    backup_candidate: bool,
) -> io::Result<Option<scratch_manifest::QualificationReport>> {
    let start = Instant::now();
    let deadline = start + scan_options.deadline;
    let mut qualification: Option<scratch_manifest::QualificationReport> = None;
    for batch in paths.chunks(limit) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (all, one) = (vec![root.to_path_buf()], Some(root.to_path_buf()));
        let r = scratch_manifest::qualify_under_roots_with_backup_candidate(
            batch,
            cutoff,
            scan::ScanOptions {
                deadline: remaining,
                ..scan_options
            },
            1,
            all,
            one,
            backup_candidate,
        )?;
        if let Some(total) = &mut qualification {
            total.complete &= r.complete;
            total.entries.extend(r.entries);
        } else {
            qualification = Some(r);
        }
        if single_batch || start.elapsed() >= scan_options.deadline {
            break;
        }
    }
    Ok(qualification)
}

/// Keeps the paths that fit `budget` bytes, resuming where the last truncation stopped (so a
/// held prefix cannot starve the rest), and records the first dropped path as an entry-limit gap.
pub fn bound_queue(
    paths: &mut Vec<PathBuf>,
    old: &[Gap],
    gaps: &mut Vec<Gap>,
    mut budget: u64,
) -> bool {
    let resume = (old.iter()).rfind(|gap| gap.kind == scan::ScanGapKind::EntryLimit);
    let at = resume.and_then(|gap| paths.iter().position(|path| *path == Path::new(&gap.path)));
    paths.rotate_left(at.unwrap_or(0));
    let keep = (paths.iter())
        .take_while(|path| {
            let size = serde_json::to_string(path).map_or(u64::MAX, |text| text.len() as u64 + 1);
            budget.checked_sub(size).map(|left| budget = left).is_some()
        })
        .count();
    let gap = paths.get(keep).map(|next| Gap {
        path: next.display().to_string(),
        path_bytes_hex: None,
        kind: scan::ScanGapKind::EntryLimit,
        message: "discovery queue truncated to fit the resume checkpoint".into(),
    });
    paths.truncate(keep);
    gaps.extend(gap.clone());
    gap.is_some()
}

fn capacity_target(root: &Path, device: u64, precondition: &mut Value) -> io::Result<Option<u64>> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unavailable"))?;
    let config = volume_config::configuration(Path::new(&home))?;
    let scratch = &config["volumes"]["classes"]["scratch"];
    let quota = scratch["quota_gb"]
        .as_u64()
        .and_then(|amount| amount.checked_mul(1 << 30))
        .ok_or_else(|| io::Error::other("invalid Scratch quota"))?;
    let trigger = scratch["trigger_pct"].as_u64().unwrap_or(70);
    let target_pct = scratch["target_pct"].as_u64().unwrap_or(50);
    if target_pct == 0 || target_pct > trigger || trigger > 100 || quota == 0 {
        return Err(io::Error::other("invalid Scratch trigger or target"));
    }
    #[cfg(target_os = "macos")]
    let (used, effective_capacity) = {
        let metadata = fs::symlink_metadata(root)?;
        let (_, used, available) =
            crate::volume_macos::mounted_capacity(root, device, metadata.ino(), None)?;
        let available = available
            .ok_or_else(|| io::Error::other("APFS container free-space measurement unavailable"))?;
        precondition["container_available_bytes"] = json!(available);
        (used, effective_capacity(quota, used, available))
    };
    #[cfg(not(target_os = "macos"))]
    let (used, effective_capacity) = (scratch_target::measure_usage(root, device)?, quota);
    let target = pressure_target(effective_capacity, used, trigger, target_pct);
    precondition["used_bytes"] = json!(used);
    precondition["quota_bytes"] = json!(quota);
    precondition["effective_capacity_bytes"] = json!(effective_capacity);
    precondition["trigger_pct"] = json!(trigger);
    precondition["target_pct"] = json!(target_pct);
    Ok(target)
}

pub fn pressure_target(capacity: u64, used: u64, trigger_pct: u64, target_pct: u64) -> Option<u64> {
    let percent = |pct: u64| (u128::from(capacity) * u128::from(pct) / 100) as u64;
    (used > percent(trigger_pct)).then(|| percent(target_pct))
}

pub fn effective_capacity(quota: u64, used: u64, available: u64) -> u64 {
    quota.min(used.saturating_add(available))
}

fn discover_temp(
    root: &Path,
    device: u64,
    cutoff: i64,
    deadline: Instant,
    holds: &mut Holds,
) -> io::Result<(Vec<PathBuf>, bool)> {
    let mut old = Vec::new();
    let mut complete = true;
    for entry in fs::read_dir(root)? {
        if Instant::now() >= deadline {
            complete = false;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry.file_name();
        if !name.as_encoded_bytes().starts_with(b"diskm-temp-") {
            continue;
        }
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_file() && metadata.dev() == device && metadata.mtime() < cutoff {
            let path = entry.path();
            match scratch_target::check_completed_build(root, &path) {
                Ok(()) => old.push((metadata.mtime(), metadata.mtime_nsec(), path)),
                Err(reason) => *holds.entry(reason).or_default() += 1,
            }
            if Instant::now() >= deadline {
                complete = false;
                break;
            }
        }
    }
    old.sort_unstable();
    Ok((old.into_iter().map(|(_, _, path)| path).collect(), complete))
}

fn order_queue(paths: &mut [PathBuf], mode: &Options) {
    if mode.outputs {
        paths.sort_by_cached_key(|p| {
            std::cmp::Reverse(fs::symlink_metadata(p).map_or(0, |m| m.blocks()))
        });
    } else {
        prioritize_outputs(paths);
    }
}

pub fn discover(
    root: &Path,
    device: u64,
    cutoff: i64,
    options: scan::ScanOptions,
    holds: &mut Holds,
    checkpoint: Option<&Path>,
    mode: &Options,
) -> io::Result<(Vec<PathBuf>, bool, Vec<scan::ScanGap>)> {
    let scan_started = Instant::now();
    let runs = root.join("runs");
    let runs_metadata = match fs::symlink_metadata(&runs) {
        Ok(metadata) if metadata.is_dir() && metadata.dev() == device => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        _ => return Err(io::Error::other("invalid native runs directory")),
    };
    let identity = (
        device,
        runs_metadata.as_ref().map_or_else(
            || fs::symlink_metadata(root).map(|metadata| metadata.ino()),
            |metadata| Ok(metadata.ino()),
        )?,
    );
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("HOME unavailable for independent-media roots"))?;
    let independent_roots = crate::scratch_expired::independent_media_roots(&home, root)?;
    let mut report = empty_runs_report(&runs);
    let mut roots = Vec::new();
    if runs_metadata.is_some() {
        roots.push(runs.clone());
    }
    for declared in &independent_roots {
        match crate::scratch_expired::scan_media_root(root, declared, device) {
            Ok(path) => {
                if !roots.iter().any(|p| path.starts_with(p)) {
                    roots.push(path);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                report.complete = false;
                report.gaps.push(scan::ScanGap {
                    path: declared.display().to_string(),
                    path_bytes_hex: None,
                    kind: scan::ScanGapKind::NotScanned,
                    message: e.to_string(),
                });
            }
        }
    }
    // A new enrollment or replacement directory invalidates both queued
    // paths and frontiers, including those from older checkpoint formats.
    let media_ids = roots
        .iter()
        .filter(|p| **p != runs)
        .map(|p| Ok((p.clone(), fs::symlink_metadata(p)?.ino())))
        .collect::<io::Result<Vec<_>>>()?;
    let mut previous = Vec::new();
    if let Some(path) = checkpoint {
        let mut saved = preview::load_checkpoint::<Discovery>(path)?
            .filter(|saved| saved.0 == identity && saved.3 == media_ids);
        if let Some(saved) = saved.as_mut().filter(|saved| !saved.2.is_empty()) {
            prune_queue(root, device, &mut saved.2, holds);
            mode.select_files(&mut saved.2);
            preview::write_checkpoint(path, &*saved)?;
            if !saved.2.is_empty() {
                return Ok((saved.2.clone(), saved.1.is_empty(), saved.1.clone()));
            }
        }
        previous = saved.map(|saved| saved.1).unwrap_or_default();
    }
    // Resume deadline frontiers first and carry other gaps forward, so one
    // lasting error cannot restart every pass from the first root. Once no
    // frontier remains, the next pass rediscovers everything.
    let frontier = |g: &scan::ScanGap| {
        g.kind == scan::ScanGapKind::Deadline
            && g.path_bytes_hex.is_none()
            && roots.iter().any(|r| Path::new(&g.path).starts_with(r))
    };
    let retry = previous.iter().any(frontier);
    for boundary in &roots {
        let mut targets: Vec<_> = previous
            .iter()
            .filter(|g| frontier(g))
            .map(|g| PathBuf::from(&g.path))
            .filter(|p| p.starts_with(boundary))
            .collect();
        if retry && targets.is_empty() {
            continue;
        }
        targets.sort();
        targets.dedup();
        targets.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        let deadline = options.deadline.saturating_sub(scan_started.elapsed());
        let found = if !retry || targets.contains(boundary) {
            scan::scan(
                boundary,
                scan::ScanOptions {
                    deadline,
                    ..options
                },
            )?
        } else {
            preview::scan_frontiers(boundary, device, &targets, deadline)?.0
        };
        report.complete &= found.complete;
        report.gaps.extend(found.gaps);
        report.files.extend(found.files.into_iter().filter(|file| {
            *boundary == runs
                || (file.kind == scan::FileKind::File
                    && disposable_output(Path::new(&file.path))
                    && Path::new(&file.path).starts_with(boundary))
        }));
    }
    if retry {
        for gap in previous.iter().filter(|g| !frontier(g)) {
            if !(report.gaps.iter()).any(|g| g.path == gap.path && g.kind == gap.kind) {
                report.gaps.push(gap.clone());
            }
        }
        report.complete &= report.gaps.is_empty();
    }
    let mut old: Vec<_> = report
        .files
        .into_iter()
        .filter(|row| {
            row.kind == scan::FileKind::File
                && row
                    .modified_epoch_seconds
                    .is_some_and(|stamp| stamp < cutoff)
        })
        .collect();
    old.sort_unstable_by(|a, b| {
        a.modified_epoch_seconds
            .cmp(&b.modified_epoch_seconds)
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut paths = Vec::new();
    for row in old {
        if row.path_bytes_hex.is_some() {
            *holds.entry("kept:non-utf8").or_default() += 1;
            continue;
        }
        let path = PathBuf::from(row.path);
        if !independent_roots
            .iter()
            .any(|independent_root| path.starts_with(independent_root))
        {
            *holds.entry("kept:atomic-build").or_default() += 1;
            continue;
        }
        if !path.starts_with(root) {
            *holds.entry("kept:outside-scratch").or_default() += 1;
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| io::Error::other("independent media path escaped Scratch"))?;
        match scratch_target::check_build_lease_with_media_roots(root, relative, &independent_roots)
        {
            Ok(()) => paths.push(path),
            Err(reason) => *holds.entry(reason).or_default() += 1,
        }
    }
    paths.dedup();
    prune_queue(root, device, &mut paths, holds);
    // Persist the actual processing order. Resuming must never promote retries
    // ahead of unchecked paths or fail advance_queue's identity check.
    mode.select_files(&mut paths);
    order_queue(&mut paths, mode);
    let budget = preview::CHECKPOINT_MAX_BYTES / 2;
    let truncated = bound_queue(&mut paths, &previous, &mut report.gaps, budget);
    if let Some(path) = checkpoint {
        preview::write_checkpoint(path, &(identity, &report.gaps, &paths, media_ids))?;
    }
    Ok((paths, report.complete && !truncated, report.gaps))
}

fn empty_runs_report(root: &Path) -> scan::ScanReport {
    scan::ScanReport {
        root: root.display().to_string(),
        root_bytes_hex: None,
        threshold_bytes: 0,
        complete: true,
        apparent_bytes: 0,
        allocated_bytes: 0,
        files: Vec::new(),
        directories: Vec::new(),
        gaps: Vec::new(),
    }
}

/// Drops queued files whose directory is gone, a repository or otherwise kept.
pub fn prune_queue(root: &Path, device: u64, paths: &mut Vec<PathBuf>, holds: &mut Holds) {
    let mut verdicts = HashMap::new();
    paths.retain(|path| {
        let dir = path.parent().unwrap_or(root);
        let verdict = *verdicts.entry(dir.to_path_buf()).or_insert_with(|| {
            preview::check_verdict_path(root, dir, device).or_else(|| {
                fs::symlink_metadata(dir)
                    .is_ok_and(|meta| meta.permissions().readonly())
                    .then_some("kept:read-only-parent")
            })
        });
        let held = verdict.filter(|reason| !reason.starts_with("deferred:"));
        held.map(|r| *holds.entry(r).or_default() += 1).is_none()
    });
}

pub fn advance_queue(
    checkpoint: Option<&Path>,
    observed: &[PathBuf],
    checked: usize,
    retry: impl Iterator<Item = PathBuf>,
) -> io::Result<()> {
    if let Some(path) = checkpoint {
        if let Some(mut saved) =
            preview::load_checkpoint::<Discovery>(path)?.filter(|saved| saved.2 == observed)
        {
            saved.2 = observed[checked..].iter().cloned().chain(retry).collect();
            preview::write_checkpoint(path, &saved)?;
        }
    }
    Ok(())
}

fn write_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn recover_before_sweep(state: &Path, root: &Path, options: &Options) -> io::Result<Vec<Value>> {
    if options.clean && (options.file_mode() || options.paths.is_empty()) {
        return scratch_target::recover_sweeps(state, root);
    }
    Ok(Vec::new())
}

#[cfg(test)]
#[path = "../tests/unit/large_file_recovery.rs"]
mod large_file_recovery;
