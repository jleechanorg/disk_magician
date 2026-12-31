//! Admission and lease lifecycle for a single managed producer group.
use crate::{run_admission, run_handoff, run_hold, run_supervisor, scratch_lease};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

const USAGE: &str = "diskm run --repo REPO --purpose NAME --kind build|evidence --budget-bytes N [--receipt-fd FD] [--publish-sanitized FILE | --archive-and-release-sanitized FILE ...] -- COMMAND [ARG...]";

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "run" {
        return None;
    }
    if args.len() == 2 && matches!(args[1].to_str(), Some("--help" | "-h")) {
        println!("{USAGE}");
        return Some(ExitCode::SUCCESS);
    }
    Some(match launch(&args[1..]) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("diskm run: {e}");
            ExitCode::from(74)
        }
    })
}

fn channel(fd: i32) -> io::Result<File> {
    if fd < 1 {
        return Err(io::Error::other("invalid receipt fd"));
    }
    // Validate before opening the journal so an invalid descriptor cannot alias it.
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

fn launch(args: &[OsString]) -> io::Result<u8> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
    let split = args.iter().position(|a| a == "--").ok_or_else(invalid)?;
    let argv = &args[split + 1..];
    if argv.is_empty() || split % 2 != 0 {
        return Err(invalid());
    }
    let mut archive = Vec::new();
    let mut flags = std::collections::HashMap::new();
    for pair in args[..split].chunks_exact(2) {
        let key = pair[0].to_str().ok_or_else(invalid)?;
        if key == "--archive-and-release-sanitized" {
            archive.push(PathBuf::from(&pair[1]));
            continue;
        }
        if !matches!(
            key,
            "--repo"
                | "--purpose"
                | "--kind"
                | "--budget-bytes"
                | "--receipt-fd"
                | "--publish-sanitized"
        ) || flags.insert(key, &pair[1]).is_some()
        {
            return Err(invalid());
        }
    }
    let value = |k: &str| flags.get(k).and_then(|v| v.to_str());
    let mut out = channel(
        value("--receipt-fd")
            .unwrap_or("2")
            .parse()
            .map_err(|_| invalid())?,
    )?;
    let mut defer = |reason: &str| -> io::Result<u8> {
        writeln!(out, "{}", json!({"event":"deferred","reason":reason}))?;
        Ok(75)
    };
    let Some(budget) = value("--budget-bytes")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
    else {
        return defer("budget_required");
    };
    let kind = value("--kind").ok_or_else(invalid)?;
    let publish = flags.get("--publish-sanitized").map(Path::new);
    if (!archive.is_empty() && publish.is_some())
        || !matches!(kind, "build" | "evidence")
        || (publish.is_some() && kind != "evidence")
    {
        return Err(invalid());
    }
    let repo = Path::new(flags.get("--repo").ok_or_else(invalid)?).canonicalize()?;
    let name = repo
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(invalid)?;
    let purpose = value("--purpose").ok_or_else(invalid)?;
    if std::env::var_os("DISKM_MANAGED_RUN").is_some() {
        return defer("nested_run");
    }
    let Some(mount) =
        crate::verified_scratch_volume(None, false)?.filter(|p| !scratch_lease::is_temp_root(p))
    else {
        return defer("scratch_unavailable");
    };
    let pid = std::process::id();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let id = std::env::var("DISKM_JOB_ID").unwrap_or_else(|_| format!("run-{pid}-{nonce}"));
    let run_key = format!("run-{pid}-{nonce}");
    let mut reservation = match run_admission::reserve(&mount, &run_key, budget) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("diskm run: {e}");
            return defer("capacity");
        }
    };
    let dir = crate::job_receipt::state_dir(None)?.join("managed-runs");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let mut log = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(format!("{pid}-{nonce}.jsonl")))?;
    let mut emit = |row: Value| -> io::Result<()> {
        writeln!(log, "{row}")?;
        log.sync_data()?;
        writeln!(out, "{row}")
    };
    let allocate = |purpose: &str, kind: &str| -> io::Result<_> {
        let root = PathBuf::from(scratch_lease::allocate(
            &[
                repo.clone().into_os_string(),
                purpose.into(),
                "--kind".into(),
                kind.into(),
                "--owner-pid".into(),
                pid.to_string().into(),
            ],
            false,
            Some(&mount),
        )?);
        let bundle = scratch_lease::lookup_bundle(&root)?;
        if bundle.owner_process_state != scratch_lease::OwnerProcessState::Live
            || bundle.lease.owner.pid != pid
            || bundle.finish.is_some()
            || root.canonicalize()? != root
            || !root.starts_with(mount.join("runs"))
        {
            return Err(io::Error::other("invalid producer lease"));
        }
        Ok(bundle.lease)
    };
    // An explicitly archived build needs the same durable recovery hold as
    // evidence, but its build output must still go into the primary root.
    let split = kind == "evidence";
    let kind = if archive.is_empty() { kind } else { "evidence" };
    let lease = allocate(purpose, kind)?;
    let root = lease.filepath.clone();
    let record_file = root.with_file_name(format!("{}.records.jsonl", lease.bundle_id));
    let profile = run_supervisor::browser_profile(&root);
    let evidence = kind == "evidence";
    if evidence {
        run_hold::hold(&root, &run_key)?;
    }
    let build = if split {
        Some(allocate("intermediates", "build")?)
    } else {
        None
    };
    let build_root = build.as_ref().map_or(&root, |b| &b.filepath);
    emit(
        json!({"event":"admitted","build_root":build_root,"root":root,"browser_profile":profile,"record_file":record_file,"id":id,"run_key":run_key,"budget":budget,"kind":kind,"purpose":purpose}),
    )?;
    let mut cmd = Command::new(&argv[0]);
    let browser = Path::new(&argv[0])
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "chrome"
                    | "chromium"
                    | "chromium-browser"
                    | "google-chrome"
                    | "google chrome for testing"
                    | "google chrome"
                    | "google-chrome-stable"
            )
        });
    let headless = argv
        .iter()
        .any(|arg| arg == "--headless" || arg.to_string_lossy().starts_with("--headless="));
    let explicit_profile = argv.iter().any(|arg| {
        arg == "--user-data-dir" || arg.to_string_lossy().starts_with("--user-data-dir=")
    });
    if browser && headless && !explicit_profile {
        let mut option = OsString::from("--user-data-dir=");
        option.push(&profile);
        cmd.arg(option);
    }
    cmd.args(&argv[1..]);
    cmd.env("OUTPUT_ROOT", &root)
        .env("DISKM_RECORD_FILE", &record_file)
        .env("DISKM_BROWSER_PROFILE_DIR", &profile)
        .env("DISKM_JOB_ID", &id)
        .env("DISKM_MANAGED_RUN", "1")
        .env("DISKM_BUDGET_BYTES", budget.to_string())
        .env("DISKM_BUILD_ROOT", build_root)
        .env("CARGO_TARGET_DIR", build_root.join("target"));
    let outcome = match run_supervisor::supervise(
        &mut cmd,
        &root,
        Some(&record_file),
        budget,
        &run_key,
        &mut reservation,
        build.as_ref(),
    ) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("diskm run: {e}");
            run_supervisor::Outcome {
                status: 74,
                peak: 0,
                evidence_peak: 0,
                reason: Some("supervision_failed"),
                channels: serde_json::Value::Null,
            }
        }
    };
    let peak = outcome.peak;
    let status = outcome.status;
    let result = if status == 0 {
        "completed"
    } else {
        "abandoned"
    };
    let verify = |expected: &scratch_lease::BundleLease| -> io::Result<()> {
        let verified = scratch_lease::lookup_bundle(&expected.filepath)?;
        if &verified.lease != expected || verified.finish.is_some() {
            return Err(io::Error::other("lease changed during run"));
        }
        Ok(())
    };
    let build_finish = build
        .map(|b| {
            verify(&b)?;
            scratch_lease::finish_bundle(&[b.filepath.into_os_string(), result.into()])
        })
        .transpose();
    verify(&lease)?;
    if evidence {
        let held = |reason: &str| json!({"event":"held","id":id,"run_key":run_key,"root":root,"record_file":record_file,"reason":reason,"peak":peak,"child_status":status});
        if let Err(error) = build_finish {
            emit(held(if status == 0 {
                "build_finish_failed"
            } else {
                "producer_failed"
            }))?;
            return Err(error);
        }
        if status != 0 {
            emit(held("producer_failed"))?;
            return Ok(status);
        }
        if let Some(file) = publish {
            match run_handoff::publish(&root, name, &id, file) {
                Ok(receipt) => emit(receipt)?,
                Err(e) => {
                    eprintln!("diskm run: {e}");
                    emit(held("handoff_failed"))?;
                    return Ok(74);
                }
            }
        } else if !archive.is_empty() {
            let state = crate::job_receipt::state_dir(None)?;
            let key = &lease.bundle_id;
            let mut inventory_ready = false;
            let mut publish = || -> io::Result<PathBuf> {
                let dir = state.join("owner-clearances");
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dir)?;
                if dir.canonicalize()? != dir {
                    return Err(invalid());
                }
                let manifest = dir.join(format!("{key}.json"));
                crate::owner_handoff::create_sanitized_inventory(
                    &root, &mount, key, &archive, &manifest, &state,
                )?;
                let h = crate::owner_handoff::Handoff::load(&manifest, &root, &mount)?;
                inventory_ready = true;
                crate::owner_handoff::archive_private(
                    &h,
                    &state,
                    std::time::Instant::now() + crate::time_windows::EXPIRED_SWEEP_DEADLINE,
                )
            };
            match publish() {
                Ok(path) => emit(json!({"event":"archived","id":id,"receipt":path}))?,
                Err(e) => {
                    eprintln!("diskm run: {e}");
                    emit(held(if inventory_ready {
                        "archive_pending"
                    } else {
                        "handoff_failed"
                    }))?;
                    return Ok(74);
                }
            }
        } else if outcome.evidence_peak >= 10_000_000 {
            emit(held("handoff_required"))?;
            return Ok(74);
        }
    }
    scratch_lease::finish_bundle(&[root.clone().into_os_string(), result.into()])?;
    if evidence {
        run_hold::release(&root, &run_key)?;
    }
    emit(
        json!({"event":"finished","id":id,"root":root,"result":result,"peak":peak,"child_status":status,"reason":outcome.reason,"channels":outcome.channels}),
    )?;
    Ok(status)
}
