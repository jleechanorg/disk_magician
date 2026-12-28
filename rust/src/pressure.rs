//! Cheap capacity samples used by admission and the managed writer supervisor.
//!
//! Authority: the approved Disk Magician redesign spec R1 requires measuring
//! occupied capacity on relevant physical and constrained volumes.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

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
    let mut by_device = BTreeMap::new();
    for path in paths {
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        let stat = match capacity(&path) {
            Ok(s) => s,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        by_device.entry(meta.dev()).or_insert_with(|| {
            json!({
                "path": path,
                "capacity_bytes": stat.0,
                "free_bytes": stat.1,
                "used_bytes": stat.2,
                "percent": stat.3,
            })
        });
    }
    let constraints: Vec<Value> = by_device.into_values().collect();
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

fn capacity(path: &Path) -> io::Result<(u64, u64, u64, f64)> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut raw = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), raw.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let raw = unsafe { raw.assume_init() };
    let block = raw.f_frsize as u128;
    let total = (raw.f_blocks as u128)
        .checked_mul(block)
        .ok_or_else(|| io::Error::other("capacity overflow"))?;
    let free = (raw.f_bavail as u128)
        .checked_mul(block)
        .ok_or_else(|| io::Error::other("capacity overflow"))?;
    let used = total.saturating_sub(free);
    let percent = if total == 0 {
        0.0
    } else {
        used as f64 * 100.0 / total as f64
    };
    Ok((
        u64::try_from(total).map_err(|_| io::Error::other("capacity overflow"))?,
        u64::try_from(free).map_err(|_| io::Error::other("capacity overflow"))?,
        u64::try_from(used).map_err(|_| io::Error::other("capacity overflow"))?,
        percent,
    ))
}
