mod inventory;
use std::env;
use std::process::ExitCode;

const USAGE: &str = "diskm inventory [--files] ROOT ...   measure filesystem facts as JSON Lines
diskm review                        print the cleanup instructions for your agent
diskm help                          show this help";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => println!("{USAGE}"),
        Some("inventory") => {
            let rest = args[1..].iter().cloned().map(Into::into).collect();
            if let Err(error) = inventory::run(rest) {
                eprintln!("diskm: {error}");
                return ExitCode::FAILURE;
            }
        }
        Some("review") if args.len() == 1 => {
            print!("{}", include_str!("../../.agents/skills/diskm/SKILL.md"));
        }
        Some(command) => {
            eprintln!("diskm: unknown command {command:?}\n{USAGE}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
