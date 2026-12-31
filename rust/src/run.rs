//! Standalone managed run: admission, output placement, supervision and handoff.
use crate::ledger::{self, Claim, Decision, RequestSpec};
use crate::util;
use crate::volume;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const USAGE: &str = "diskm run --repo REPO --purpose NAME --kind build|evidence|test|scan|maintenance [--intent heavy|test|scan|maintenance] [--workers N] [--memory-bytes N] [--budget-bytes N] [--receipt-fd FD] [--require-hard-boundary] [--publish-sanitized FILE | --archive-and-release-sanitized FILE ...] -- COMMAND [ARG...]";

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    SIGNAL.store(sig, Ordering::Relaxed);
}

fn install_signals() -> (libc::sighandler_t, libc::sighandler_t) {
    SIGNAL.store(0, Ordering::Relaxed);
    unsafe {
        (
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t),
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t),
        )
    }
}

fn restore_signals(previous: (libc::sighandler_t, libc::sighandler_t)) {
    unsafe {
        libc::signal(libc::SIGINT, previous.0);
        libc::signal(libc::SIGTERM, previous.1);
    }
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "run" {
        return None;
    }
    if args.len() == 2 && matches!(args[1].to_str(), Some("--help" | "-h")) {
        println!("{USAGE}");
        return Some(ExitCode::SUCCESS);
    }
    Some(match launch(&args[1..]) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("diskm run: {error}");
            // Deferred/refusal errors use exit 75 when tagged; other failures 74.
            ExitCode::from(if error.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                74
            })
        }
    })
}

fn channel(fd: i32) -> io::Result<File> {
    if fd < 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid receipt fd",
        ));
    }
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(copy) };
    if fd > 2 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

fn deferred(mut out: File, receipt: &Value) -> io::Result<u8> {
    writeln!(out, "{receipt}")?;
    Ok(75)
}

fn parse_positive(value: Option<&OsString>) -> Option<u64> {
    value
        .and_then(|v| v.to_str())
        .and_then(|s| s.parse::<u64>().ok())
}

fn launch(args: &[OsString]) -> io::Result<u8> {
    let invalid =
        |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("{msg}\n{USAGE}"));
    let split = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| invalid("missing -- COMMAND"))?;
    let argv = &args[split + 1..];
    if argv.is_empty() {
        return Err(invalid("missing command after --"));
    }
    let mut archive = Vec::new();
    let mut publish: Option<PathBuf> = None;
    let mut flags: std::collections::HashMap<String, OsString> = std::collections::HashMap::new();
    let mut i = 0;
    while i < split {
        let key = args[i]
            .to_str()
            .ok_or_else(|| invalid("non-UTF-8 option"))?;
        if key == "--require-hard-boundary" {
            if flags.insert(key.to_owned(), OsString::from("1")).is_some() {
                return Err(invalid("duplicate option"));
            }
            i += 1;
            continue;
        }
        let value = args
            .get(i + 1)
            .filter(|_| i + 1 < split)
            .ok_or_else(|| invalid("option requires a value"))?;
        match key {
            "--archive-and-release-sanitized" => archive.push(PathBuf::from(value)),
            "--publish-sanitized" => {
                if publish.is_some() {
                    return Err(invalid("duplicate --publish-sanitized"));
                }
                publish = Some(PathBuf::from(value));
            }
            "--repo" | "--purpose" | "--kind" | "--budget-bytes" | "--receipt-fd" | "--intent"
            | "--memory-bytes" | "--workers" => {
                if flags.insert(key.to_owned(), value.clone()).is_some() {
                    return Err(invalid("duplicate option"));
                }
            }
            _ => return Err(invalid("unexpected option")),
        }
        i += 2;
    }
    let receipt_fd: i32 = flags
        .get("--receipt-fd")
        .and_then(|v| v.to_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    let mut out = channel(receipt_fd)?;
    let value = |k: &str| flags.get(k).and_then(|v| v.to_str());
    let budget = match value("--budget-bytes").and_then(|s| s.parse::<u64>().ok()) {
        Some(b) if b > 0 => b,
        _ => {
            let receipt = json!({"schema_version":1,"event":"deferred","reason":"budget_required","message":"--budget-bytes must be a positive integer"});
            return deferred(out, &receipt);
        }
    };
    let kind = value("--kind").ok_or_else(|| invalid("missing --kind"))?;
    if !matches!(
        kind,
        "build" | "evidence" | "scratch" | "test" | "scan" | "maintenance"
    ) && value("--intent") != Some("maintenance")
    {
        return Err(invalid("unsupported --kind"));
    }
    if publish.is_some() && kind != "evidence" {
        return Err(invalid("--publish-sanitized requires --kind evidence"));
    }
    if publish.is_some() && !archive.is_empty() {
        return Err(invalid(
            "--publish-sanitized conflicts with archive handoff",
        ));
    }
    let intent = value("--intent").map(str::to_owned);
    if let Some(ref it) = intent {
        if !matches!(it.as_str(), "heavy" | "test" | "scan" | "maintenance") {
            return Err(invalid("unsupported --intent"));
        }
    }
    let purpose = value("--purpose").ok_or_else(|| invalid("missing --purpose"))?;
    if !util::safe_slug(purpose) {
        return Err(invalid("purpose must be a simple filesystem slug"));
    }
    let repo_raw = flags
        .get("--repo")
        .ok_or_else(|| invalid("missing --repo"))?;
    let repo = fs::canonicalize(repo_raw)?;
    let repo_name = repo
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| util::safe_slug(s))
        .ok_or_else(|| invalid("repository name must be a simple slug"))?;
    let requested_workers = match value("--workers") {
        Some(raw) => raw
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("--workers must be a positive integer"))?,
        None => 1,
    };
    let memory_bytes = match value("--memory-bytes") {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| invalid("--memory-bytes must be a positive integer"))?,
        None => 0,
    };
    // Nested managed run: share the parent's budget, never reserve again.
    if std::env::var_os("DISKM_MANAGED_RUN").is_some() {
        let parent_budget = match std::env::var("DISKM_BUDGET_BYTES")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
        {
            Some(b) if b > 0 => b,
            _ => {
                let receipt = json!({
                    "schema_version": 1, "event": "deferred",
                    "reason": "nested_parent_budget_unbound",
                    "message": "nested run lacks verified inherited budget"
                });
                return deferred(out, &receipt);
            }
        };
        let parent_output = match std::env::var_os("OUTPUT_ROOT").map(PathBuf::from) {
            Some(p) if p.is_absolute() => p,
            _ => {
                let receipt = json!({
                    "schema_version": 1, "event": "deferred",
                    "reason": "nested_parent_output_unbound",
                    "message": "nested run lacks absolute inherited OUTPUT_ROOT"
                });
                return deferred(out, &receipt);
            }
        };
        let parent_pid = std::env::var("DISKM_PARENT_PID")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_else(std::os::unix::process::parent_id);
        // Bind nested dispatch to an actual active parent claim matching live
        // process identity, output root and inherited budget. Refuse otherwise.
        let claims = ledger::active_claims().unwrap_or_default();
        let bound = claims.iter().find(|c| {
            c.process.pid == parent_pid
                && ledger::identity_alive(&c.process)
                && parent_output.starts_with(&c.root)
                && parent_budget <= c.budget_bytes
        });
        let Some(parent_claim) = bound else {
            let receipt = json!({
                "schema_version": 1, "event": "deferred",
                "reason": "nested_parent_not_active",
                "message": "nested run refused: no matching active parent reservation bound to process, output and inherited budget"
            });
            return deferred(out, &receipt);
        };
        // Never expand beyond the parent's actual remaining allowance.
        if budget > parent_claim.budget_bytes {
            let receipt = json!({
                "schema_version": 1, "event": "deferred",
                "reason": "nested_budget_exceeds_parent",
                "parent_budget_bytes": parent_claim.budget_bytes,
                "requested_budget_bytes": budget,
                "message": "nested request exceeds inherited parent budget"
            });
            return deferred(out, &receipt);
        }
        let receipt = json!({
            "schema_version":1,"event":"nested","reason":"nested_run_shared_budget",
            "parent_id": parent_claim.id, "parent_generation": parent_claim.generation,
            "parent_budget_bytes": parent_claim.budget_bytes, "requested_budget_bytes": budget,
            "effective_budget_bytes": budget.min(parent_claim.budget_bytes),
            "message":"nested run shares the active parent's reservation and concurrency allocation"
        });
        writeln!(out, "{receipt}")?;
        let parent_build = std::env::var_os("DISKM_BUILD_ROOT").map(PathBuf::from);
        let build = parent_build.unwrap_or_else(|| parent_output.clone());
        return execute_child(
            argv,
            &parent_output,
            &build,
            budget.min(parent_claim.budget_bytes),
            parent_budget,
            kind,
            purpose,
            &repo,
            repo_name,
            intent.as_deref(),
            true,
            None,
            publish.as_deref(),
            &archive,
            &mut out,
        );
    }
    let mount = match volume::path_scratch(None) {
        Ok(Some(m)) => Some(m),
        Ok(None) => None,
        Err(e) => {
            let receipt = json!({
                "schema_version":1,"event":"deferred","limiting_resource":"scratch",
                "reason":"measurement_failed","message":e.to_string()
            });
            return deferred(out, &receipt);
        }
    };
    let Some(mount) = mount else {
        let receipt = json!({
            "schema_version":1,"event":"deferred","limiting_resource":"scratch",
            "reason":"measurement_failed","message":"registered Scratch mount unavailable or unverified"
        });
        return deferred(out, &receipt);
    };
    let _ = repo_name;
    if flags.contains_key("--require-hard-boundary") {
        let cap = crate::capabilities::hard_quota(&mount);
        if !cap.available {
            let receipt = json!({
                "schema_version": 1,
                "event": "unsupported",
                "limiting_resource": "disk",
                "reason": "unsupported_hard_allocation_control",
                "message": cap.missing,
                "budget_bytes": budget,
            });
            writeln!(out, "{receipt}")?;
            return Ok(75);
        }
    }
    // Measure resources outside the lock.
    let sample = ledger::sample_resources(
        if intent.is_some() || matches!(kind, "test" | "scan" | "maintenance") {
            Some(Duration::from_millis(120))
        } else {
            None
        },
    )?;
    let spec = RequestSpec {
        budget_bytes: budget,
        kind: kind.to_owned(),
        intent: intent.clone(),
        purpose: purpose.to_owned(),
        repo: repo.clone(),
        memory_bytes,
    };
    let decision: Decision = match ledger::admit(&spec, &sample, |scratch, _pools| {
        create_reservation(
            scratch,
            &repo,
            repo_name,
            purpose,
            kind,
            budget,
            intent.as_deref(),
            memory_bytes,
            requested_workers,
        )
    }) {
        Ok(decision) => decision,
        Err(e) if e.to_string().contains("resource_measurement_stale") => {
            let receipt = json!({
                "schema_version": 1, "event": "deferred",
                "reason": "measurement_stale",
                "message": "resource sample became stale before commit; retry after remeasurement",
            });
            return deferred(out, &receipt);
        }
        Err(e) => return Err(e),
    };
    if !decision.admitted {
        let mut receipt = decision.receipt.clone();
        receipt["message"] = json!(format_deferral(&decision));
        return deferred(out, &receipt);
    }
    // Extract the published claim for this job.
    let claims = ledger::active_claims()?;
    let claim = claims
        .into_iter()
        .find(|c| c.id == format!("run-{}", std::process::id()))
        .ok_or_else(|| io::Error::other("admitted claim missing"))?;
    if flags.contains_key("--require-hard-boundary") {
        let cap = crate::capabilities::hard_quota(&mount);
        if !cap.available {
            let _ = ledger::finish_claim(&claim.id, &claim.generation, "refused_capability");
            let receipt = json!({
                "schema_version": 1, "event": "unsupported",
                "limiting_resource": "disk", "reason": "unsupported_hard_allocation_control",
                "message": cap.missing, "budget_bytes": budget,
            });
            writeln!(out, "{receipt}")?;
            return Ok(75);
        }
        let targets: Vec<PathBuf> = std::iter::once(claim.root.clone())
            .chain(claim.build_root.clone())
            .collect();
        for target in &targets {
            if let Err(message) = crate::capabilities::apply_quota(&cap, target, budget) {
                let _ = ledger::finish_claim(&claim.id, &claim.generation, "quota_failed");
                let receipt = json!({
                    "schema_version": 1, "event": "unsupported",
                    "limiting_resource": "disk",
                    "reason": "unsupported_hard_allocation_control",
                    "message": message, "budget_bytes": budget,
                });
                writeln!(out, "{receipt}")?;
                return Ok(75);
            }
        }
    }
    let output_root = claim.root.clone();
    let build_root = claim
        .build_root
        .clone()
        .unwrap_or_else(|| output_root.clone());
    let budget_out = output_root.clone();
    let record_file = output_root.with_file_name(format!(
        "{}.records.jsonl",
        output_root.file_name().unwrap().to_string_lossy()
    ));
    let profile = browser_profile(&output_root);
    let receipt = json!({
        "schema_version":1,"event":"admitted",
        "id": claim.id, "generation": claim.generation,
        "root": output_root, "build_root": build_root,
        "browser_profile": profile, "record_file": record_file,
        "budget_bytes": budget, "kind": kind, "purpose": purpose,
        "limiting_resource": decision.limiting_resource,
        "allowed_parallelism": decision.parallelism,
        "requested_workers": requested_workers,
        "measurements": decision.receipt["measurements"],
        "commitments": decision.receipt["commitments"],
    });
    writeln!(out, "{receipt}")?;
    let allowed_workers = requested_workers.min(decision.parallelism.max(1));
    let previous = install_signals();
    std::env::set_var("DISKM_ALLOWED_WORKERS", allowed_workers.to_string());
    let result = execute_child(
        argv,
        &output_root,
        &build_root,
        budget,
        budget,
        kind,
        purpose,
        &repo,
        &claim.id,
        intent.as_deref(),
        false,
        Some(&claim),
        publish.as_deref(),
        &archive,
        &mut out,
    );
    restore_signals(previous);
    ledger::finish_claim(
        &claim.id,
        &claim.generation,
        match &result {
            Ok(0) => "completed",
            Ok(_) => "abandoned",
            Err(_) => "supervision_failed",
        },
    )?;
    let _ = budget_out;
    result
}

fn format_deferral(decision: &Decision) -> String {
    let pool_text = decision
        .limiting_pool_text()
        .unwrap_or_else(|| "no pool".into());
    format!(
        "deferred: {:?} insufficient capacity; requested {} bytes, shortfall {} bytes, {}",
        decision.reason, decision.request_bytes, decision.shortfall_bytes, pool_text
    )
}

impl Decision {
    fn limiting_pool_text(&self) -> Option<String> {
        self.receipt["limiting_pool"].as_object().map(|p| {
            format!(
                "limits free={} reserve={} commitments={} remaining={}",
                p.get("free_bytes").and_then(Value::as_u64).unwrap_or(0),
                p.get("reserve_bytes").and_then(Value::as_u64).unwrap_or(0),
                p.get("commitments_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                p.get("remaining_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            )
        })
    }
}

fn browser_profile(root: &Path) -> PathBuf {
    let mut path = root.as_os_str().to_owned();
    path.push(".browser-profile");
    PathBuf::from(path)
}

#[allow(clippy::too_many_arguments)]
fn create_reservation(
    scratch: &Path,
    repo: &Path,
    repo_name: &str,
    purpose: &str,
    kind: &str,
    budget: u64,
    intent: Option<&str>,
    memory_bytes: u64,
    requested_workers: u32,
) -> io::Result<Claim> {
    let pid = std::process::id();
    let id = format!("run-{pid}");
    let nonce = util::now_ns()?;
    let generation = format!("{pid}-{nonce}");
    let date = util::timestamp(util::now_secs())[..10].replace('-', "");
    // Output placement: build/test/scan/maintenance -> build kind root;
    // evidence -> evidence root and separate intermediates build root.
    let evidence = kind == "evidence";
    let (primary_kind, build_kind) = if evidence {
        ("evidence", Some("build"))
    } else if kind == "scratch" {
        ("scratch", None)
    } else {
        ("build", None)
    };
    let allocate = |leaf_kind: &str, label: &str| -> io::Result<PathBuf> {
        let dir = scratch
            .join("runs")
            .join(&date)
            .join(repo_name)
            .join(format!("{purpose}-{pid}-{nonce}-{label}"));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.dev() != fs::metadata(scratch)?.dev() {
            return Err(io::Error::other("new run root is not on Scratch"));
        }
        let _ = leaf_kind;
        Ok(dir)
    };
    let root = allocate(primary_kind, "run")?;
    let build_root = match build_kind {
        Some(kind_name) => Some(allocate(kind_name, "build")?),
        None => None,
    };
    let root_meta = fs::symlink_metadata(&root)?;
    let build_meta = build_root.as_ref().map(fs::symlink_metadata).transpose()?;
    let process = ledger::current_identity(pid)?;
    let heavy = crate::resources::heavy_kind(kind, intent.unwrap_or(""), &[]);
    let test_suite = crate::resources::test_suite(kind, intent.unwrap_or(""));
    Ok(Claim {
        id,
        generation,
        process,
        scratch_root: scratch.to_path_buf(),
        root: root.clone(),
        build_root,
        root_dev: root_meta.dev(),
        root_ino: root_meta.ino(),
        build_dev: build_meta.as_ref().map(MetadataExt::dev),
        build_ino: build_meta.as_ref().map(MetadataExt::ino),
        budget_bytes: budget,
        consumed_bytes: 0,
        child_pgid: None,
        child_start: None,
        kind: kind.to_owned(),
        purpose: purpose.to_owned(),
        repo: repo.to_path_buf(),
        heavy,
        test_suite,
        memory_bytes,
        maintenance: kind == "maintenance" || intent == Some("maintenance"),
        parallelism: requested_workers.max(1),
        started_epoch: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        status: "active".into(),
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_child(
    argv: &[OsString],
    output_root: &Path,
    build_root: &Path,
    budget: u64,
    shared_parent_budget: u64,
    kind: &str,
    purpose: &str,
    repo: &Path,
    id: &str,
    _intent: Option<&str>,
    nested: bool,
    claim: Option<&Claim>,
    publish: Option<&Path>,
    archive: &[PathBuf],
    out: &mut File,
) -> io::Result<u8> {
    let record_file = output_root.with_file_name(format!(
        "{}.records.jsonl",
        output_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "run".into())
    ));
    let profile = browser_profile(output_root);
    let mut cmd = Command::new(&argv[0]);
    let browser = Path::new(&argv[0])
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| {
            matches!(
                n.to_ascii_lowercase().as_str(),
                "chrome" | "chromium" | "chromium-browser" | "google-chrome" | "google chrome"
            )
        });
    let headless = argv
        .iter()
        .any(|a| a == "--headless" || a.to_string_lossy().starts_with("--headless="));
    let explicit_profile = argv
        .iter()
        .any(|a| a == "--user-data-dir" || a.to_string_lossy().starts_with("--user-data-dir="));
    if browser && headless && !explicit_profile {
        let mut opt = OsString::from("--user-data-dir=");
        opt.push(&profile);
        cmd.arg(opt);
    }
    cmd.args(&argv[1..]);
    cmd.env("OUTPUT_ROOT", output_root)
        .env("DISKM_RECORD_FILE", &record_file)
        .env("DISKM_BROWSER_PROFILE_DIR", &profile)
        .env("DISKM_JOB_ID", id)
        .env("DISKM_MANAGED_RUN", "1")
        .env("DISKM_PARENT_PID", std::process::id().to_string())
        .env("DISKM_BUDGET_BYTES", shared_parent_budget.to_string())
        .env("DISKM_BUILD_ROOT", build_root)
        .env("CARGO_TARGET_DIR", build_root.join("target"))
        .env(
            "DISKM_WORKERS",
            std::env::var("DISKM_ALLOWED_WORKERS").unwrap_or_else(|_| "1".into()),
        )
        .env(
            "CARGO_BUILD_JOBS",
            std::env::var("DISKM_ALLOWED_WORKERS").unwrap_or_else(|_| "1".into()),
        )
        .env("DISKM_KIND", kind)
        .env("DISKM_PURPOSE", purpose)
        .env("DISKM_REPO", repo)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if !nested {
        cmd.process_group(0);
        if let Some(c) = claim {
            // Record the child's own process group in a sidecar from pre_exec
            // before exec so a supervisor crash cannot leave an unrecorded writer.
            let path = ledger::group_sidecar_path(&c.id, &c.generation)?;
            let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                .map_err(|_| io::Error::other("sidecar path"))?;
            unsafe {
                cmd.pre_exec(move || {
                    let pid = libc::getpid() as u32;
                    let mut buf = [0u8; 24];
                    let mut n = 0usize;
                    let mut v = pid;
                    let mut digits = [0u8; 10];
                    let mut dlen = 0usize;
                    if v == 0 {
                        digits[dlen] = b'0';
                        dlen += 1;
                    }
                    while v > 0 {
                        digits[dlen] = b'0' + (v % 10) as u8;
                        dlen += 1;
                        v /= 10;
                    }
                    while dlen > 0 {
                        dlen -= 1;
                        buf[n] = digits[dlen];
                        n += 1;
                    }
                    buf[n] = b'\n';
                    n += 1;
                    let fd = libc::open(
                        cpath.as_ptr(),
                        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
                        0o600,
                    );
                    if fd < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let written = libc::write(fd, buf.as_ptr() as *const libc::c_void, n);
                    let _ = libc::fsync(fd);
                    let _ = libc::close(fd);
                    if written != n as isize {
                        return Err(io::Error::other("sidecar write failed"));
                    }
                    Ok(())
                });
            }
        }
    }
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some(c) = claim {
                let _ = ledger::publish_receipt(
                    c,
                    "spawn_failed",
                    Some(json!({"error": error.to_string(), "output_root": output_root})),
                );
            }
            return Err(error);
        }
    };
    let pgid = child.id();
    if !nested {
        if let Some(c) = claim {
            let start = ledger::process_start(pgid).ok();
            let _ = ledger::record_child(&c.id, &c.generation, pgid, start);
        }
    }
    let mut peak = 0u64;
    let mut last_scan = Instant::now() - Duration::from_secs(10);
    let mut last_record = Instant::now() - Duration::from_secs(10);
    let mut reason: Option<&'static str> = None;
    let status: u8;
    loop {
        // Interruption of the supervisor stops only its owned process group.
        let sig = SIGNAL.load(Ordering::Relaxed);
        if sig != 0 && !nested {
            stop_owned_group(pgid);
            let _ = child.wait();
            reason = Some("interrupted");
            status = 128u8.saturating_add(sig as u8);
            break;
        }
        let now = Instant::now();
        if now.duration_since(last_scan) >= scan_interval(peak, budget, started.elapsed()) {
            last_scan = now;
            if let Some(c) = claim {
                match measure_outputs(output_root, c) {
                    Ok(used) => {
                        peak = peak.max(used);
                        if now.duration_since(last_record) >= Duration::from_secs(2) {
                            last_record = now;
                            let _ = ledger::update_consumed(&c.id, &c.generation, used);
                        }
                        if used > budget {
                            stop_owned_group(pgid);
                            let _ = child.wait();
                            reason = Some("output_budget_exceeded");
                            status = 74;
                            break;
                        }
                    }
                    Err(error) => {
                        // Failed usage probe: stop only the owned group, retain
                        // the full unverified commitment, never report success.
                        stop_owned_group(pgid);
                        let _ = child.wait();
                        let _ = ledger::update_consumed(&c.id, &c.generation, 0);
                        reason = Some("measurement_failed");
                        let _ = error;
                        status = 74;
                        break;
                    }
                }
            }
        }
        match child.try_wait()? {
            Some(exit) => {
                if !nested {
                    // Stop helpers left in this invocation's process group.
                    let _ = unsafe { libc::kill(-(pgid as libc::pid_t), libc::SIGTERM) };
                }
                let final_measure = match claim {
                    Some(c) => measure_outputs(output_root, c),
                    None => Ok(peak),
                };
                match final_measure {
                    Err(error) => {
                        reason = Some("measurement_failed");
                        let _ = error;
                        // Retain full unverified commitment and fail visibly.
                        if let Some(c) = claim {
                            let _ = ledger::publish_receipt(
                                c,
                                "measurement_failed_at_exit",
                                Some(json!({"output_root": output_root})),
                            );
                        }
                        status = 74;
                    }
                    Ok(final_used) => {
                        peak = peak.max(final_used);
                        if let Some(c) = claim {
                            let _ = ledger::update_consumed(&c.id, &c.generation, final_used);
                        }
                        if final_used > budget {
                            reason = Some("output_budget_exceeded");
                            status = 74;
                        } else {
                            status = exit.code().map_or(128, |c| c.clamp(0, 255) as u8);
                        }
                    }
                }
                break;
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    let result = if status == 0 {
        "completed"
    } else {
        "abandoned"
    };
    if let Some(c) = claim {
        let mut detail = json!({
            "peak_bytes": peak, "child_status": status, "reason": reason,
            "output_root": output_root, "build_root": build_root,
        });
        if kind == "evidence" && status == 0 {
            if let Some(file) = publish {
                match handoff::publish(output_root, repo, id, file) {
                    Ok(receipt) => {
                        writeln!(out, "{receipt}")?;
                    }
                    Err(e) => {
                        eprintln!("diskm run: {e}");
                        detail["handoff_error"] = json!(e.to_string());
                        let _ = ledger::publish_receipt(c, "held", Some(detail.clone()));
                        writeln!(
                            out,
                            "{}",
                            json!({"event":"held","reason":"handoff_failed","id":id,"root":output_root,"message":e.to_string()})
                        )?;
                        return Ok(74);
                    }
                }
            } else if !archive.is_empty() {
                match handoff::archive_reviewed(output_root, archive) {
                    Ok(receipt) => {
                        writeln!(out, "{receipt}")?;
                    }
                    Err(e) => {
                        detail["archive_error"] = json!(e.to_string());
                        let _ = ledger::publish_receipt(c, "held", Some(detail.clone()));
                        writeln!(
                            out,
                            "{}",
                            json!({"event":"held","reason":"archive_pending","id":id,"root":output_root,"message":e.to_string()})
                        )?;
                        return Ok(74);
                    }
                }
            } else if peak >= 10_000_000 {
                let _ = ledger::publish_receipt(c, "held", Some(detail.clone()));
                writeln!(
                    out,
                    "{}",
                    json!({"event":"held","reason":"handoff_required","id":id,"root":output_root,"peak_bytes":peak})
                )?;
                return Ok(74);
            }
        }
        writeln!(
            out,
            "{}",
            json!({
                "event":"finished","id":id,"root":output_root,"build_root":build_root,
                "result":result,"peak_bytes":peak,"child_status":status,
                "reason":reason,"budget_bytes":budget
            })
        )?;
    }
    Ok(status)
}

fn scan_interval(peak: u64, budget: u64, elapsed: Duration) -> Duration {
    if peak >= budget.saturating_sub(budget / 10) {
        Duration::from_millis(200)
    } else if elapsed < Duration::from_secs(5) {
        Duration::from_millis(250)
    } else {
        Duration::from_secs(1)
    }
}

fn measure_outputs(root: &Path, claim: &Claim) -> io::Result<u64> {
    let mut seen = HashSet::new();
    let mut total = 0u64;
    let mut pending: Vec<PathBuf> = vec![root.to_path_buf()];
    if let Some(build) = &claim.build_root {
        pending.push(build.clone());
    }
    let record = root.with_file_name(format!(
        "{}.records.jsonl",
        root.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let profile = browser_profile(root);
    pending.push(profile);
    if record.exists() {
        pending.push(record);
    }
    while let Some(path) = pending.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if meta.is_file() && seen.insert((meta.dev(), meta.ino())) {
            total = total.saturating_add(meta.blocks().saturating_mul(512));
        }
    }
    Ok(total)
}

fn stop_owned_group(pgid: u32) {
    unsafe {
        let _ = libc::kill(-(pgid as libc::pid_t), libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe {
        let _ = libc::kill(-(pgid as libc::pid_t), libc::SIGKILL);
    }
}

pub mod handoff {
    use crate::util;
    use serde_json::{json, Value};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub const EVIDENCE_THRESHOLD: u64 = 10_000_000;
    pub const PREFIX: &str = "agent-evidence-7d";

    fn private_bucket() -> io::Result<String> {
        let bucket = std::env::var("DISKM_PRIVATE_RECOVERY_BUCKET")
            .ok()
            .filter(|b| !b.is_empty())
            .ok_or_else(|| {
                io::Error::other(
                    "private recovery bucket not configured; public evidence bucket is never used for recovery",
                )
            })?;
        if !util::safe_slug(&bucket) || bucket == "wa-test-evidence" {
            return Err(io::Error::other(
                "private recovery bucket must be a configured non-public bucket",
            ));
        }
        Ok(bucket)
    }

    fn gcs_uri(scope: &Path, id: &str, relative: &Path) -> io::Result<String> {
        let bucket = private_bucket()?;
        let scope_name = scope
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| util::safe_slug(s))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid repository or archive scope name",
                )
            })?;
        let run = format!("{}-{}", id, util::now_ns()?);
        Ok(format!(
            "gs://{bucket}/{PREFIX}/{scope_name}/{run}/{}",
            relative.to_string_lossy()
        ))
    }

    fn validate_relative(root: &Path, relative: &Path) -> io::Result<PathBuf> {
        if relative.is_absolute()
            || relative.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::RootDir
                )
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "handoff path must be relative to OUTPUT_ROOT",
            ));
        }
        let full = root.join(relative);
        let canonical_root = fs::canonicalize(root)?;
        let canonical = fs::canonicalize(&full)?;
        if !canonical.starts_with(&canonical_root) || canonical == canonical_root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "handoff path escapes OUTPUT_ROOT",
            ));
        }
        let meta = fs::symlink_metadata(&canonical)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "handoff source must be a regular file",
            ));
        }
        Ok(canonical)
    }

    fn upload_private(source: &Path, uri: &str) -> io::Result<Value> {
        let out = Command::new("gcloud")
            .args(["storage", "cp"])
            .arg(source)
            .arg(uri)
            .args(["--if-generation-match=0", "--format=json"])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "private evidence upload failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        let value: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| io::Error::other(e.to_string()))?;
        let generation = value
            .get("generation")
            .and_then(|g| g.as_u64())
            .map(|g| g.to_string())
            .filter(|g| !g.is_empty())
            .ok_or_else(|| io::Error::other("upload returned no generation"))?;
        // Require remote generation-pinned readback matching local bytes.
        // Use a unique private temp path so concurrent handoffs cannot collide.
        let tmp_dir = util::state_dir(None)?.join("handoff-readback");
        util::create_private_dir(&tmp_dir)?;
        let temp = tmp_dir.join(format!(
            "{}.{}.{}.tmp",
            std::process::id(),
            util::now_ns()?,
            util::sha256_bytes(uri.as_bytes())
        ));
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp);
        let pinned = format!("{uri}#{generation}");
        let dl = Command::new("gcloud")
            .args(["storage", "cp", &pinned])
            .arg(&temp)
            .output()?;
        if !dl.status.success() {
            let _ = fs::remove_file(&temp);
            return Err(io::Error::other("remote readback failed"));
        }
        let (local_digest, local_size) = util::sha256_file(source)?;
        let (remote_digest, remote_size) = util::sha256_file(&temp)?;
        let _ = fs::remove_file(&temp);
        if local_digest != remote_digest || local_size != remote_size {
            return Err(io::Error::other("remote readback content mismatch"));
        }
        // Verify seven-day retention rule on the bucket.
        let lifecycle = Command::new("gcloud")
            .args([
                "storage",
                "buckets",
                "describe",
                format!("gs://{}", private_bucket().unwrap_or_default()),
                "--format=json(lifecycle_config)",
            ])
            .output()?;
        if !lifecycle.status.success() {
            return Err(io::Error::other("retention policy probe failed"));
        }
        let lifecycle_doc: Value = serde_json::from_slice(&lifecycle.stdout)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let seven_day = lifecycle_doc["lifecycle_config"]["rule"]
            .as_array()
            .is_some_and(|rules| {
                rules.iter().any(|rule| {
                    rule["action"]["type"] == "Delete"
                        && rule["condition"]["age"] == 7
                        && rule["condition"]["age_is_exact"] != true
                })
            });
        if !seven_day {
            return Err(io::Error::other(
                "seven-day retention Delete rule not confirmed by structured lifecycle check",
            ));
        }
        Ok(
            json!({"uri": uri, "generation": generation, "sha256": local_digest, "bytes": local_size}),
        )
    }

    pub fn publish(root: &Path, repo: &Path, id: &str, file: &Path) -> io::Result<Value> {
        let source = validate_relative(root, file)?;
        let uri = gcs_uri(repo, id, file)?;
        let uploaded = upload_private(&source, &uri)?;
        Ok(json!({
            "schema_version":1,"event":"published","uri":uri,
            "generation": uploaded["generation"], "sha256": uploaded["sha256"],
            "bytes": uploaded["bytes"], "file": file,
        }))
    }

    pub fn archive_reviewed(root: &Path, files: &[PathBuf]) -> io::Result<Value> {
        if files.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive requires at least one reviewed file",
            ));
        }
        let mut listed = std::collections::BTreeSet::new();
        for file in files {
            validate_relative(root, file)?;
            listed.insert(file.clone());
        }
        // Every regular file in the run must be listed. Links and extras retain the run.
        let mut actual = std::collections::BTreeSet::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                let meta = fs::symlink_metadata(&path)?;
                if meta.file_type().is_symlink() {
                    return Err(io::Error::other(format!(
                        "run retains unlisted link {}",
                        path.display()
                    )));
                }
                if meta.is_dir() {
                    pending.push(path);
                } else if meta.is_file() {
                    let rel = path
                        .strip_prefix(root)
                        .map_err(|_| io::Error::other("escape"))?
                        .to_path_buf();
                    if !listed.contains(&rel) {
                        return Err(io::Error::other(format!(
                            "run retains unlisted file {}",
                            rel.display()
                        )));
                    }
                    actual.insert(rel);
                }
            }
        }
        if actual.len() != listed.len() {
            return Err(io::Error::other("some listed handoff files are missing"));
        }
        let state = util::state_dir(None)?;
        let dir = state.join("owner-clearances");
        util::create_private_dir(&dir)?;
        let manifest = dir.join(format!(
            "{}.json",
            util::sha256_bytes(root.as_os_str().as_encoded_bytes())
        ));
        let bytes = serde_json::to_vec_pretty(&json!({
            "schema_version":1,"run":root,"files":listed.iter().collect::<Vec<_>>()
        }))
        .map_err(io::Error::other)?;
        // Upload each reviewed file privately and verify before publishing
        // any clearance manifest.
        let scope = root
            .file_name()
            .map(PathBuf::from)
            .filter(|name| name.to_str().is_some_and(util::safe_slug))
            .unwrap_or_else(|| PathBuf::from("archive-run"));
        let object_root = util::state_dir(None)?
            .join("owner-clearances")
            .join(format!(
                "{}.objects",
                util::sha256_bytes(root.as_os_str().as_encoded_bytes())
            ));
        let _ = object_root;
        let mut uploaded = Vec::new();
        let archive_id = util::sha256_bytes(root.as_os_str().as_encoded_bytes());
        for rel in &listed {
            let full = validate_relative(root, rel)?;
            let uri = gcs_uri(&scope, &archive_id[..16], rel)?;
            let receipt = upload_private(&full, &uri)?;
            uploaded.push(receipt);
        }
        // Clearance manifest written only after every upload and readback succeeded.
        util::write_atomic(&manifest, &bytes)?;
        Ok(json!({
            "schema_version":1,"event":"archived","manifest":manifest,
            "files": uploaded, "retention_days": 7
        }))
    }
}
