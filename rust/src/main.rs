use diskm_shadow::{
    evidence_holds, reclaim_report, scratch_dir, scratch_sweep, snapshot, state_commit,
    state_publish, time_windows,
};
use serde::Serialize;
use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = include_str!("../usage.txt");

const TEMPORARY_FAILURE: u8 = 75;
const USAGE_ERROR: u8 = 2;

enum Operation {
    Help,
    TimeWindows,
    Writers,
    AlertDrill,
    Snapshot {
        root: PathBuf,
        output: Option<PathBuf>,
        state_dir: Option<PathBuf>,
    },
    ScratchSweep(scratch_sweep::Options),
    StatePublish(state_publish::Options),
    StateCommit(state_commit::Options),
    EvidenceHoldsRefresh {
        state_dir: Option<PathBuf>,
        query: String,
    },
}

fn required_value(
    args: &mut impl Iterator<Item = OsString>,
    option: &str,
) -> Result<OsString, String> {
    args.next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{option} requires a value"))
}

fn positive<T: std::str::FromStr + Default + PartialOrd>(
    args: &mut impl Iterator<Item = OsString>,
    option: &str,
) -> Result<T, String> {
    required_value(args, option)?
        .to_str()
        .and_then(|value| value.parse::<T>().ok())
        .filter(|value| *value > T::default())
        .ok_or_else(|| format!("{option} requires a positive integer"))
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Operation, String> {
    let Some(command) = args.next() else {
        return Ok(Operation::Help);
    };
    let command = command
        .to_str()
        .ok_or_else(|| "invalid command".to_owned())?;
    match command {
        "-h" | "--help" | "help" => Ok(Operation::Help),
        "snapshot" => parse_snapshot(args),
        "writers" if args.next().is_none() => Ok(Operation::Writers),
        "alert-drill" if args.next().is_none() => Ok(Operation::AlertDrill),
        "time-windows" => Ok(Operation::TimeWindows),
        "state-publish" | "state-commit" => parse_state(command, args),
        "evidence-holds" => parse_evidence_holds(args),
        "scratch-sweep" => parse_scratch_sweep(args),
        _ => Err(format!("unknown command {command:?}")),
    }
}

fn parse_scratch_sweep(mut args: impl Iterator<Item = OsString>) -> Result<Operation, String> {
    let mut options = scratch_sweep::Options::default();
    let mut deadline_set = false;
    let mut release_build = false;
    let mut verified_backup = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Operation::Help),
            Some("--clean") => options.clean = true,
            Some("--release-build") => {
                if required_value(&mut args, "--release-build")? != "DELETION APPROVED" {
                    return Err("--release-build requires DELETION APPROVED".into());
                }
                release_build = true;
            }
            Some("--verified-handoff") => {
                if options
                    .verified_handoff
                    .replace(required_value(&mut args, "--verified-handoff")?.into())
                    .is_some()
                {
                    return Err("--verified-handoff requires one manifest".into());
                }
            }
            Some("--verified-backup") => {
                if verified_backup
                    .replace(PathBuf::from(required_value(
                        &mut args,
                        "--verified-backup",
                    )?))
                    .is_some()
                {
                    return Err("--verified-backup may be specified once".into());
                }
            }
            Some("--outputs") => options.outputs = true,
            Some("--expired") => options.expired = true,
            Some("--root") => options.system_tmp = parse_temp_root(&mut args)?,
            Some("--min-hours") => {
                options.min_hours = time_windows::validate_automatic_min_hours(positive(
                    &mut args,
                    "--min-hours",
                )?)?;
                options.build_hours = options.min_hours.max(time_windows::COMPLETED_BUILD_HOURS);
            }
            Some("--deadline-ms") => {
                deadline_set = true;
                options.deadline = Duration::from_millis(positive(&mut args, "--deadline-ms")?)
            }
            Some("--path") => options
                .paths
                .push(required_value(&mut args, "--path")?.into()),
            _ => return Err(format!("unexpected scratch-sweep argument {arg:?}")),
        }
    }
    if options.verified_handoff.is_some()
        && (!options.expired
            || options.system_tmp
            || options.outputs
            || release_build
            || verified_backup.is_some()
            || options.paths.len() != 1)
    {
        return Err("--verified-handoff requires --expired and one exact Scratch path".into());
    }
    if release_build {
        if !options.expired || options.system_tmp || options.paths.is_empty() {
            return Err(
                "--release-build requires --expired and exact Scratch --path targets".into(),
            );
        }
        if verified_backup.is_some() && options.paths.len() != 1 {
            return Err("--verified-backup requires exactly one --path".into());
        }
        options.verified_backup = verified_backup;
        options.build_hours = 0;
    } else if verified_backup.is_some() {
        return Err("--verified-backup requires --release-build".into());
    }
    if options.outputs && (options.expired || options.system_tmp) {
        return Err("--outputs requires registered Scratch without --expired".into());
    }
    if options.expired && !deadline_set {
        options.deadline = time_windows::EXPIRED_SWEEP_DEADLINE;
    }
    Ok(Operation::ScratchSweep(options))
}

fn parse_state(
    command: &str,
    mut args: impl Iterator<Item = OsString>,
) -> Result<Operation, String> {
    let commit = command == "state-commit";
    let mut publish = !commit;
    let mut repo: Option<PathBuf> = None;
    let mut remote = None;
    let mut branch = None;
    let mut max_commits = None;
    let mut state_dir: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Operation::Help),
            Some("--repo") if repo.is_none() => {
                repo = Some(required_value(&mut args, "--repo")?.into())
            }
            Some("--publish") if !publish => publish = true,
            Some("--remote") if !commit && remote.is_none() => {
                remote = Some(utf8(required_value(&mut args, "--remote")?)?)
            }
            Some("--branch") if !commit && branch.is_none() => {
                branch = Some(utf8(required_value(&mut args, "--branch")?)?)
            }
            Some("--max-commits") if max_commits.is_none() => {
                max_commits = Some(positive(&mut args, "--max-commits")?)
            }
            Some("--state-dir") if state_dir.is_none() => {
                state_dir = Some(required_value(&mut args, "--state-dir")?.into())
            }
            _ if commit => return Err("state-commit accepts --repo DIR, --state-dir DIR, --publish and --max-commits N".into()),
            _ => return Err("state-publish accepts --repo DIR, --remote NAME, --branch NAME, --max-commits N and --state-dir DIR".into()),
        }
    }
    if max_commits.is_some() && !publish {
        return Err("--max-commits requires --publish".into());
    }
    let repo = repo.ok_or_else(|| format!("{command} requires --repo DIR"))?;
    let settings = state_publish::Options {
        repo: repo.clone(),
        remote: remote.unwrap_or_else(|| "origin".into()),
        branch: branch.unwrap_or_else(|| "main".into()),
        max_commits: max_commits.unwrap_or(20),
        state_dir: state_dir.clone(),
    };
    if commit {
        Ok(Operation::StateCommit(state_commit::Options {
            repo,
            state_dir,
            publish: publish.then_some(settings),
        }))
    } else {
        Ok(Operation::StatePublish(settings))
    }
}

fn parse_evidence_holds(mut args: impl Iterator<Item = OsString>) -> Result<Operation, String> {
    if args.next().as_deref().and_then(|value| value.to_str()) != Some("refresh") {
        return Err("evidence-holds supports only: refresh".into());
    }
    let mut state_dir: Option<PathBuf> = None;
    let mut query = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Operation::Help),
            Some("--state-dir") if state_dir.is_none() => {
                state_dir = Some(required_value(&mut args, "--state-dir")?.into())
            }
            Some("--query") if query.is_none() => {
                query = Some(
                    required_value(&mut args, "--query")?
                        .into_string()
                        .map_err(|_| "--query must be UTF-8".to_owned())?,
                )
            }
            _ => return Err("evidence-holds refresh accepts --state-dir DIR and --query Q".into()),
        }
    }
    Ok(Operation::EvidenceHoldsRefresh {
        state_dir,
        query: query.unwrap_or_else(|| evidence_holds::DEFAULT_QUERY.into()),
    })
}

fn utf8(value: OsString) -> Result<String, String> {
    value
        .into_string()
        .ok()
        .filter(|name| {
            !name.starts_with('-') && !name.contains(':') && !name.chars().any(char::is_whitespace)
        })
        .ok_or_else(|| "Git remote and branch names must be plain UTF-8 names".to_owned())
}

fn parse_snapshot(mut args: impl Iterator<Item = OsString>) -> Result<Operation, String> {
    let mut root = None;
    let mut output = None;
    let mut state_dir = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Operation::Help),
            Some("--path") if root.is_none() => {
                root = Some(required_value(&mut args, "--path")?.into())
            }
            Some("--output") if output.is_none() => {
                output = Some(required_value(&mut args, "--output")?.into())
            }
            Some("--state-dir") if state_dir.is_none() => {
                state_dir = Some(required_value(&mut args, "--state-dir")?.into())
            }
            _ => {
                return Err(
                    "snapshot accepts --path PATH, --output FILE and --state-dir DIR".into(),
                );
            }
        }
    }
    Ok(Operation::Snapshot {
        root: root.unwrap_or_else(|| "/".into()),
        output,
        state_dir,
    })
}

fn parse_temp_root(args: &mut impl Iterator<Item = OsString>) -> Result<bool, String> {
    match required_value(args, "--root")?.to_str() {
        Some("scratch") => Ok(false),
        Some("system-tmp") => Ok(true),
        _ => Err("--root must be scratch or system-tmp".into()),
    }
}

fn print_json(report: &impl Serialize) -> io::Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, report).map_err(io::Error::other)?;
    output.write_all(b"\n")
}

fn print_json_status(report: &impl Serialize, code: u8) -> io::Result<u8> {
    print_json(report)?;
    Ok(code)
}

fn run(operation: Operation) -> io::Result<u8> {
    match operation {
        Operation::Snapshot {
            root,
            output,
            state_dir,
        } => {
            if let Some(state_dir) = state_dir.as_deref() {
                print_json(&snapshot::run(&root, Some(state_dir), output.as_deref())?)?;
            } else {
                let value = snapshot::collect(&root)?;
                if let Some(destination) = output {
                    snapshot::publish(&destination, &value)?;
                } else {
                    print_json(&value)?;
                }
            }
        }
        Operation::Writers => {
            let state = diskm_shadow::job_receipt::state_dir(None)?;
            let capacity = diskm_shadow::pressure::sample()?;
            let result = diskm_shadow::writers::sample(&state, &capacity["constraints"], true)?;
            return print_json_status(
                &result,
                if result["incomplete"] == true {
                    TEMPORARY_FAILURE
                } else {
                    0
                },
            );
        }
        Operation::AlertDrill => {
            let result = diskm_shadow::incident::drill()?;
            return print_json_status(
                &result,
                if result["state"] == "delivered" {
                    0
                } else {
                    TEMPORARY_FAILURE
                },
            );
        }
        Operation::TimeWindows => {
            let windows: serde_json::Map<String, serde_json::Value> =
                time_windows::listing_with_hours(time_windows::cleanup_hours()?)
                    .into_iter()
                    .map(|(name, window)| {
                        let seconds = if window.subsec_nanos() == 0 {
                            window.as_secs().into()
                        } else {
                            window.as_secs_f64().into()
                        };
                        (format!("{name}_SECONDS"), seconds)
                    })
                    .collect();
            print_json(&windows)?;
        }
        Operation::Help => {
            write!(io::stdout().lock(), "{USAGE}")?;
        }
        Operation::StateCommit(options) => {
            let (report, code) = state_commit::run(&options)?;
            return print_json_status(&report, code);
        }
        Operation::EvidenceHoldsRefresh { state_dir, query } => {
            let roots = evidence_holds::default_roots();
            let (report, code) = evidence_holds::refresh(
                state_dir.as_deref(),
                &query,
                &roots,
                evidence_holds::fetch_github,
            )?;
            return print_json_status(&report, code);
        }
        Operation::StatePublish(options) => {
            let (report, code) = state_publish::run(&options)?;
            return print_json_status(&report, code);
        }
        Operation::ScratchSweep(options) => {
            let (report, complete) = match scratch_sweep::run(&options) {
                Err(error) if options.expired && error.kind() == io::ErrorKind::InvalidInput => {
                    eprintln!("diskm: {error}");
                    return Ok(USAGE_ERROR);
                }
                result => result?,
            };
            return print_json_status(&report, if complete { 0 } else { TEMPORARY_FAILURE });
        }
    }
    Ok(0)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_volume(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.as_os_str() != "volume" {
        return None;
    }
    let parameters = &args[1..];
    let (expected, for_reclaim) = match parameters {
        [verb, class] if verb == "path" && class == "scratch" => (None, false),
        [verb, class, mode] if verb == "path" && class == "scratch" && mode == "--for-reclaim" => {
            (None, true)
        }
        [verb, path] if verb == "verify-mount" => (Some(std::path::Path::new(path)), false),
        _ => return None,
    };
    Some(
        match diskm_shadow::verified_scratch_volume(expected, for_reclaim) {
            Ok(Some(root)) => {
                if expected.is_none() {
                    println!("{}", root.display());
                }
                ExitCode::SUCCESS
            }
            Ok(None) if expected.is_none() => ExitCode::from(3),
            Ok(None) => ExitCode::from(TEMPORARY_FAILURE),
            Err(error) => {
                eprintln!("diskm: {error}");
                ExitCode::from(TEMPORARY_FAILURE)
            }
        },
    )
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let command = args.first().and_then(|arg| arg.to_str());
    let _slot = if env::var_os("DISKM_BACKGROUND").is_some()
        && env::var_os("DISK_MAGICIAN_TRIGGER").as_deref()
            != Some(std::ffi::OsStr::new("scratch-pressure-timer"))
    {
        match evidence_holds::maintenance_slot() {
            Ok(lock) => Some(lock),
            Err(e) => {
                eprintln!("diskm: maintenance lock: {e}");
                return ExitCode::from(TEMPORARY_FAILURE);
            }
        }
    } else {
        None
    };
    if let Some(status) = diskm_shadow::managed_run::dispatch(&args)
        .or_else(|| diskm_shadow::scratch_lease::dispatch(&args))
        .or_else(|| diskm_shadow::worktree_hygiene::dispatch(&args))
        .or_else(|| diskm_shadow::session_prune::dispatch(&args))
        .or_else(|| diskm_shadow::git_temp_packs::dispatch(&args))
    {
        return status;
    }
    if command == Some("rotate-logs") {
        if let Some(status) = diskm_shadow::cleanup_health::dispatch(&args) {
            return status;
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(status) = native_volume(&args) {
        return status;
    }

    if matches!(command, Some("scratch-dir" | "scratch_dir")) {
        return match scratch_dir::resolve(args.get(1).map(OsString::as_os_str), io::stdout().lock())
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("scratch-dir: {error}");
                if error.kind() == io::ErrorKind::InvalidInput {
                    ExitCode::from(USAGE_ERROR)
                } else {
                    ExitCode::from(TEMPORARY_FAILURE)
                }
            }
        };
    }
    if let Some(request) = reclaim_report::read_request(&args) {
        return match reclaim_report::print_existing(request, io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("diskm: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let operation = match parse(args.into_iter()) {
        Ok(operation) => operation,
        Err(message) => {
            eprint!("diskm: {message}\n{USAGE}");
            return ExitCode::from(USAGE_ERROR);
        }
    };
    match run(operation) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("diskm: {error}");
            ExitCode::FAILURE
        }
    }
}
