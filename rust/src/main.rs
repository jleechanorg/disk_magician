mod engine;
mod inventory;
use std::env;
use std::process::ExitCode;
const USAGE: &str = "diskm inventory [--files] ROOT ...   measure filesystem facts as JSON Lines\ndiskm review                        print the cleanup instructions for your agent\ndiskm cleanup --root PATH          bounded resumable retirement\ndiskm run ...                       admitted managed launch\ndiskm help                          show this help";
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => println!("{USAGE}"),
        Some("inventory") => {
            let rest = args[1..].iter().cloned().map(Into::into).collect();
            if let Err(e) = inventory::run(rest) {
                eprintln!("diskm: {e}");
                return ExitCode::FAILURE;
            }
        }
        Some("review") if args.len() == 1 => {
            print!("{}", include_str!("../../.agents/skills/diskm/SKILL.md"))
        }
        Some("run" | "cleanup") => {
            return match engine::dispatch() {
                Ok(code) => ExitCode::from(code),
                Err(e) => {
                    eprintln!("diskm: {e:#}");
                    ExitCode::FAILURE
                }
            };
        }
        Some(cmd) => {
            eprintln!("diskm: unknown command {cmd:?}\n{USAGE}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
