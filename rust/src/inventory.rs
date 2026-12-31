//! Read-only filesystem facts for model-assisted disk review.
use crate::scan;
use serde_json::json;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;

fn emit(value: serde_json::Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    out.write_all(b"\n")
}

pub fn run(args: Vec<OsString>) -> Result<(), String> {
    let mut all_files = false;
    let mut paths: Vec<PathBuf> = Vec::new();
    for arg in args {
        if arg == "--files" {
            all_files = true;
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    if paths.is_empty() {
        return Err("inventory requires at least one root".into());
    }
    let mut incomplete = false;
    for path in paths {
        match std::fs::symlink_metadata(&path) {
            Err(error) => {
                emit(json!({
                    "schema_version": 1, "kind": "error", "path": path.to_string_lossy(),
                    "incomplete": true, "error": error.to_string()
                }))
                .map_err(|e| e.to_string())?;
                incomplete = true;
                continue;
            }
            Ok(_) => {}
        }
        match scan::measure_coalesced(&path, all_files) {
            Ok((snapshot, cached, walks)) => {
                incomplete |= !snapshot.complete;
                for item in &snapshot.items {
                    let mut row = json!({
                        "schema_version": 1, "kind": item.kind, "path": item.path.to_string_lossy(),
                        "device": item.dev, "inode": item.ino, "hard_links": item.nlink,
                        "apparent_bytes": item.apparent, "allocated_bytes": item.allocated,
                        "mtime_unix_seconds": item.mtime,
                        "newest_data_mtime_unix_seconds": item.newest_data,
                        "newest_git_admin_mtime_unix_seconds": item.newest_git,
                        "newest_directory_mtime_unix_seconds": item.newest_dir,
                        "git_marker": item.git_marker, "incomplete": item.incomplete,
                        "error": item.error,
                        "snapshot": {
                            "host": snapshot.host, "root": snapshot.root.to_string_lossy(),
                            "device": snapshot.device, "mount_id": snapshot.mount_id,
                            "mount_generation": snapshot.mount_generation,
                            "options": snapshot.options, "coverage": snapshot.coverage,
                            "complete": snapshot.complete, "cached": cached,
                            "walks": walks,
                        }
                    });
                    if item.kind == "error" {
                        row["incomplete"] = json!(true);
                    }
                    emit(row).map_err(|e| e.to_string())?;
                }
            }
            Err(error) => {
                emit(json!({
                    "schema_version": 1, "kind": "error", "path": path.to_string_lossy(),
                    "incomplete": true, "error": error.to_string()
                }))
                .map_err(|e| e.to_string())?;
                incomplete = true;
            }
        }
    }
    if incomplete {
        Err("inventory incomplete; see error and mount_boundary rows".into())
    } else {
        Ok(())
    }
}
