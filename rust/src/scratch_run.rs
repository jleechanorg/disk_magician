//! Run one producer command in its own leased Scratch directory.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

use crate::scratch_lease;

fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: diskm scratch-run <repo> <purpose> --kind build|render -- <command> [args...]; render uses a build lease",
    )
}

/// Run a producer with a fresh per-invocation directory in `DISKM_OUTPUT_DIR`.
/// The process inherits the caller's terminal and environment, with its cwd set
/// to the allocated output directory. The bundle is finished on every normal
/// command exit, including a failing command.
pub fn run(args: Vec<OsString>) -> io::Result<u8> {
    if args.len() < 6 {
        return Err(usage());
    }
    let repo = PathBuf::from(&args[0]);
    let purpose = args[1].to_str().ok_or_else(usage)?;
    if args[2] != "--kind"
        || !matches!(args[3].to_str(), Some("build" | "render"))
        || args[4] != "--"
    {
        return Err(usage());
    }
    let command = &args[5];
    if command.is_empty() {
        return Err(usage());
    }

    let output = scratch_lease::create_producer_bundle(&repo, purpose)?;
    let status = Command::new(command)
        .args(&args[6..])
        .current_dir(&output)
        .env("DISKM_OUTPUT_DIR", &output)
        .status();
    let outcome = match &status {
        Ok(status) if status.success() => "completed",
        _ => "abandoned",
    };
    let finish = scratch_lease::finish_producer_bundle(&output, outcome);
    match (status, finish) {
        (Ok(status), Ok(())) => Ok(exit_code(status)),
        (Ok(status), Err(error)) => {
            eprintln!(
                "diskm scratch-run: could not finish {}: {error}",
                output.display()
            );
            if status.success() {
                Err(error)
            } else {
                Ok(exit_code(status))
            }
        }
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(finish_error)) => Err(io::Error::other(format!(
            "could not run producer ({error}) or finish {} ({finish_error})",
            output.display()
        ))),
    }
}

fn exit_code(status: ExitStatus) -> u8 {
    status.code().unwrap_or(128).clamp(0, 255) as u8
}
