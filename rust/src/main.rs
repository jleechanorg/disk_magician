mod inventory;
mod asset_cache;

use std::env;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

const USAGE: &str = "diskm inventory [--files] ROOT ...   measure filesystem facts as JSON Lines
diskm asset-cache-report CACHE GAME EVIDENCE HOLDS SCAN_ROOT ...   inspect protected Battler versions
diskm asset-cache-restore-check CACHE PIN PRIVATE_GIT_DIR EMPTY_DEST [PRIVATE_LFS_OBJECT_ROOT]   verify isolated reconstruction
diskm asset-cache-recheck CACHE GAME EVIDENCE HOLDS PRIOR_REPORT PIN PRIVATE_GIT_DIR EMPTY_DEST SCAN_ROOT ...   fixture decision only
diskm review                        print the cleanup instructions for your agent
diskm operations-help               show installed host commands, including --outputs";

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.first().and_then(|s| s.to_str()) {
        None if args.is_empty() => println!("{USAGE}"),
        Some("help" | "-h" | "--help") => println!("{USAGE}"),
        Some("inventory") => {
            if let Err(error) = inventory::run(args[1..].to_vec()) {
                eprintln!("diskm: {error}");
                return ExitCode::FAILURE;
            }
        }
        Some("asset-cache-report" | "asset-cache-restore-check" | "asset-cache-recheck") => {
            let result = if args[0] == "asset-cache-report" {
                asset_cache::report(args[1..].to_vec())
            } else if args[0] == "asset-cache-restore-check" {
                asset_cache::restore_check(args[1..].to_vec())
            } else { asset_cache::recheck(args[1..].to_vec()) };
            if let Err(error) = result {
                eprintln!("diskm: {error}");
                return ExitCode::FAILURE;
            }
        }
        Some("review") if args.len() == 1 => {
            print!("{}", include_str!("../../.agents/skills/diskm/SKILL.md"));
        }
        _ => {
            // Keep the installed host operations working during migration. Never
            // take the executable from the model, the caller's PATH or a manifest.
            let Some(path) = option_env!("DISKM_HOST_OPERATIONS") else {
                eprintln!(
                    "diskm: no host operations configured for this standalone build\n{USAGE}"
                );
                return ExitCode::from(2);
            };
            let mut cmd = Command::new(path);
            if args[0] == "operations-help" {
                cmd.arg("--help");
            } else {
                cmd.args(args);
            }
            eprintln!("diskm: host operations: {}", cmd.exec());
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
