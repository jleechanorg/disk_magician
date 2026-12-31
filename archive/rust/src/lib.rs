//! Disk Magician.

use std::{io, path::PathBuf};

/// Verify the local Scratch registry against the mounted filesystem.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn verified_scratch_volume(
    expected: Option<&std::path::Path>,
    for_reclaim: bool,
) -> io::Result<Option<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        let _ = for_reclaim;
        volume_linux::verified_root(expected)
    }
    #[cfg(target_os = "macos")]
    volume_macos::verified_root(expected, for_reclaim)
}

mod auto_recovery;
pub mod build_backup;
pub mod cleanup_health;
pub mod evidence_holds;
pub mod expired_report;
pub mod git_temp_packs;
mod history;
pub mod incident;
mod intervention;
pub mod job_receipt;
pub mod managed_run;
mod owner_handoff;
pub mod pressure;
mod preview;
pub mod preview_scopes;
pub mod reclaim_report;
mod run_admission;
pub mod run_handoff;
mod run_hold;
mod run_supervisor;
mod scan;
pub mod scratch_dir;
pub mod scratch_expired;
mod scratch_file_transaction;
pub mod scratch_lease;
pub mod scratch_sweep;
mod scratch_target;
pub mod session_prune;
pub mod snapshot;
pub mod state_commit;
pub mod state_publish;
pub mod status;
pub mod time_windows;
mod volume_config;
pub mod worktree_hygiene;
pub mod writers;

#[cfg(target_os = "linux")]
pub mod volume_linux;

#[cfg(any(target_os = "macos", test))]
mod volume_macos;
