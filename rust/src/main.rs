//! Disk Magician: standalone admission, supervision and authorized storage operations.
#![allow(dead_code)]

mod capabilities;
mod cleanup;
mod inventory;
mod ledger;
mod maintenance;
mod resources;
mod run;
mod scan;
mod scratch;
mod transaction;
mod util;
mod volume;
mod worktree;

use std::env;
use std::ffi::OsString;
use std::process::ExitCode;

const USAGE: &str = "diskm — Disk Magician automatic storage management

  diskm run --repo REPO --purpose NAME --kind build|evidence|test|scan|maintenance [--budget-bytes N] -- COMMAND [ARG...]
  diskm inventory [--files] ROOT ...   measure filesystem facts as JSON Lines
  diskm review                         print the cleanup instructions for your agent
  diskm volume path scratch            print registered Scratch mount
  diskm volume verify-mount PATH       verify a registered Scratch mount
  diskm scratch-dir [SUBPATH]          resolve a Scratch path
  diskm scratch-new REPO PURPOSE [--kind scratch|build|evidence]
  diskm scratch-temp-file REPO PURPOSE
  diskm scratch-lease PATH             inspect a run lease and owner
  diskm scratch-finish PATH [completed|abandoned]
  diskm worktree-new REPO BRANCH [--base REF] [--name NAME]
  diskm time-windows                   print scheduler window settings
  diskm snapshot [--path PATH] [--output FILE] [--state-dir DIR]
  diskm writers                        report live writers and capacity
  diskm capabilities                   report platform hard-limit and commit capability
  diskm scratch-sweep ...              preview or reclaim exact units
  diskm session-prune ...              perform session-store retention
  diskm rotate-logs --dir DIR ...      rotate and prune logs
  diskm evidence-holds refresh         refresh evidence holds
  diskm state-commit / state-publish   maintain state repository
  diskm git-temp-packs --repo PATH
";

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let command = args.first().and_then(|a| a.to_str());
    match command {
        None => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("help" | "-h" | "--help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("review") if args.len() == 1 => {
            print!("{}", include_str!("../../.agents/skills/diskm/SKILL.md"));
            ExitCode::SUCCESS
        }
        Some("capabilities") => {
            println!(
                "{}",
                serde_json::to_string_pretty(&capabilities::report()).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Some("inventory") => match inventory::run(args[1..].to_vec()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("diskm: {error}");
                ExitCode::FAILURE
            }
        },
        Some("run") => run::dispatch(&args).unwrap_or_else(|| unknown(args.first())),
        Some("worktree-new" | "worktree-slim" | "worktree-archive") => {
            worktree::dispatch(&args).unwrap_or_else(|| unknown(args.first()))
        }
        Some("scratch-new" | "scratch-temp-file" | "scratch-lease" | "scratch-finish") => {
            scratch::dispatch(&args).unwrap_or_else(|| unknown(args.first()))
        }
        Some("maintenance") => {
            maintenance::dispatch(&args).unwrap_or_else(|| unknown(args.first()))
        }
        Some(
            "scratch-sweep" | "session-prune" | "rotate-logs" | "snapshot" | "writers"
            | "git-temp-packs" | "evidence-holds" | "state-commit" | "state-publish",
        ) => cleanup::dispatch(&args).unwrap_or_else(|| unknown(args.first())),
        Some("volume") => match volume_command(&args[1..]) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("diskm: {error}");
                ExitCode::from(if error.kind() == std::io::ErrorKind::InvalidInput {
                    2
                } else {
                    75
                })
            }
        },
        Some("scratch-dir" | "scratch_dir") => {
            let sub = args.get(1).and_then(|a| a.to_str());
            match volume::scratch_dir(sub) {
                Ok(path) => {
                    println!("{}", path.display());
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("scratch-dir: {error}");
                    ExitCode::from(if error.kind() == std::io::ErrorKind::InvalidInput {
                        2
                    } else {
                        75
                    })
                }
            }
        }
        Some(cmd) if cmd == "time-windows" => {
            println!(
                "{}",
                serde_json::json!({
                    "CONTENT_FLOOR_HOURS": 4,
                    "AUTOMATIC_CLEANUP_MIN_HOURS": 4,
                    "COMPLETED_BUILD_HOURS": 4,
                    "EVIDENCE_BACKUP_HOURS": 48,
                    "SCAN_DEADLINE_SECONDS": 1800,
                    "EXPIRED_SWEEP_DEADLINE_SECONDS": 3600,
                    "EXPIRED_SWEEP_INTERVAL_SECONDS": 3600,
                    "SCRATCH_PRESSURE_INTERVAL_SECONDS": 1200,
                    "TEMP_SWEEP_INTERVAL_SECONDS": 3600,
                    "STATE_COMMIT_INTERVAL_SECONDS": 1800,
                    "EVIDENCE_HOLDS_INTERVAL_SECONDS": 3600,
                    "SESSION_PRUNE_INTERVAL_SECONDS": 3600,
                    "MAC_MAINTENANCE_INTERVAL_SECONDS": 14400,
                    "MAC_SNAPSHOT_INTERVAL_SECONDS": 28800,
                    "SNAPSHOT_INTERVAL_SECONDS": 14400,
                    "RUN_CHILD_POLL_SECONDS": 0.2,
                })
            );
            ExitCode::SUCCESS
        }
        _ => unknown(args.first()),
    }
}

fn unknown(arg: Option<&OsString>) -> ExitCode {
    let text = arg
        .map(|a| a.to_string_lossy().into_owned())
        .unwrap_or_default();
    eprintln!("diskm: unknown command {text:?}\n{USAGE}");
    ExitCode::from(2)
}

fn volume_command(args: &[OsString]) -> std::io::Result<u8> {
    let text: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    match text.as_slice() {
        ["path", "scratch"] => match volume::path_scratch(None)? {
            Some(path) => {
                println!("{}", path.display());
                Ok(0)
            }
            None => Ok(3),
        },
        ["verify-mount", path] if !path.is_empty() => {
            volume::verify_mount(std::path::Path::new(path))?;
            Ok(0)
        }
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "volume supports: path scratch | verify-mount PATH",
        )),
    }
}
