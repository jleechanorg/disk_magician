mod engine;
mod inventory;
use std::process::ExitCode;
fn main() -> anyhow::Result<ExitCode> {
    Ok(ExitCode::from(engine::dispatch()?))
}
