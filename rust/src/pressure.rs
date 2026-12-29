//! Cheap capacity samples used by admission and the managed writer supervisor.
//!
//! Authority: the approved Disk Magician redesign spec R1 requires measuring
//! occupied capacity on relevant physical and constrained volumes.

use serde_json::{json, Value};
use std::io;
use std::os::unix::fs::MetadataExt;

#[cfg(target_os = "macos")]
pub(crate) struct ApfsPools {
    pub id: String,
    pub mount: std::path::PathBuf,
    pub container: (u64, u64),
    pub quota: (u64, u64),
}

/// Return measured capacity for the host data filesystem and registered Scratch.
/// `percent` is the maximum unrounded occupied percentage among those constraints.
pub fn sample() -> io::Result<Value> {
    #[cfg(target_os = "macos")]
    let mut paths = vec![std::path::PathBuf::from("/System/Volumes/Data")];
    #[cfg(not(target_os = "macos"))]
    let mut paths = vec![std::path::PathBuf::from("/")];
    let mut incomplete = false;
    #[cfg(target_os = "linux")]
    let verified = crate::volume_linux::pressure_paths();
    #[cfg(target_os = "macos")]
    let native = crate::volume_macos::pressure_mount();
    #[cfg(target_os = "macos")]
    let verified = native.as_ref().map(|p| {
        p.as_ref()
            .map(|p| (p.mount.clone(), None::<std::path::PathBuf>))
    });
    let scratch_error = verified.as_ref().err().map(ToString::to_string);
    let mut scratch_path = None;
    let mut image = None;
    if let Ok(Some((mount, backing))) = verified {
        scratch_path = Some(mount.clone());
        paths.push(mount);
        if let Some(path) = backing {
            match std::fs::metadata(&path) {
                Ok(meta) => {
                    if meta.dev() != std::fs::metadata(&paths[0])?.dev() {
                        paths.push(path);
                    }
                    image = Some(meta);
                }
                Err(_) => incomplete = true,
            }
        }
    } else {
        incomplete = true;
    }
    let mut constraints = Vec::new();
    for path in paths {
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
        let scratch = scratch_path.as_deref() == Some(path.as_path());
        let used = stat.used_bytes;
        let capacity = used.saturating_add(stat.available_bytes);
        #[cfg(target_os = "linux")]
        let (scope, container) = ("filesystem", None::<&str>);
        // Data df excludes sibling volumes, while Scratch df can be constrained
        // by the shared free pool. Get both counters from one verified listing.
        #[cfg(target_os = "macos")]
        let (used, capacity, scope, container) = match &native {
            Ok(Some(pools)) => {
                let (bytes, limit) = if scratch {
                    pools.quota
                } else {
                    pools.container
                };
                (
                    bytes,
                    limit,
                    if scratch {
                        "apfs_quota"
                    } else {
                        "apfs_container"
                    },
                    Some(pools.id.as_str()),
                )
            }
            _ => (used, capacity, "filesystem", None),
        };
        if capacity == 0 {
            incomplete = true;
            continue;
        }
        let backing = image.as_ref().filter(|file| file.dev() == meta.dev());
        constraints.push(json!({
            "image_inode":backing.map(|file|file.ino()),
            "image_bytes":backing.map(|file|file.blocks().saturating_mul(512)),
            "scratch":scratch,"scope":scope,"container":container,
            "df_used_bytes":stat.used_bytes,"df_available_bytes":stat.available_bytes,
            "path": path, "device":meta.dev(),
            "capacity_bytes": capacity,
            "free_bytes": capacity-used,
            "used_bytes": used,
            "percent": used as f64 * 100.0 / capacity as f64,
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
        json!({ "percent": percent, "free_bytes": free_bytes, "incomplete": incomplete, "scratch_error":scratch_error, "constraints": constraints }),
    )
}
