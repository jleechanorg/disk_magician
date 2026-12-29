//! Cheap capacity samples used by admission and the managed writer supervisor.
//!
//! Authority: the approved Disk Magician redesign spec R1 requires measuring
//! occupied capacity on relevant physical and constrained volumes.

use serde_json::{json, Value};
use std::io;
use std::os::unix::fs::MetadataExt;

/// Return measured capacity for the host data filesystem and registered Scratch.
/// `percent` is the maximum unrounded occupied percentage among those constraints.
pub fn sample() -> io::Result<Value> {
    #[cfg(target_os = "macos")]
    let mut paths = vec![std::path::PathBuf::from("/System/Volumes/Data")];
    #[cfg(not(target_os = "macos"))]
    let mut paths = vec![std::path::PathBuf::from("/")];
    let mut incomplete = false;
    let scratch = crate::verified_scratch_volume(None, false)?;
    if let Some(path) = scratch {
        paths.push(path);
    } else {
        incomplete = true;
    }
    let mut constraints = Vec::new();
    for (index, path) in paths.into_iter().enumerate() {
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        let stat = match crate::status::read_capacity(&path) {
            Ok(s) => s,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        // df available excludes blocks reserved to other users. Each quota
        // and backing filesystem is a separate constraint, never sum them.
        let capacity = stat.used_bytes.saturating_add(stat.available_bytes);
        if capacity == 0 {
            incomplete = true;
            continue;
        }
        constraints.push(json!({
            "scratch":index>0,
            "path": path, "device":meta.dev(),
            "capacity_bytes": capacity,
            "free_bytes": stat.available_bytes,
            "used_bytes": stat.used_bytes,
            "percent": stat.used_bytes as f64 * 100.0 / capacity as f64,
        }));
    }
    if constraints.is_empty() {
        return Err(io::Error::other("no measurable storage constraint"));
    }
    let percent = constraints
        .iter()
        .filter_map(|v| v["percent"].as_f64())
        .fold(0.0_f64, f64::max);
    let free_bytes = constraints
        .iter()
        .filter_map(|v| v["free_bytes"].as_u64())
        .min()
        .unwrap_or(0);
    Ok(
        json!({ "percent": percent, "free_bytes": free_bytes, "incomplete": incomplete, "constraints": constraints }),
    )
}
