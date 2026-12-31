mod inventory;

use std::env;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

const USAGE: &str = "diskm inventory [--files] ROOT ...   measure filesystem facts as JSON Lines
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
