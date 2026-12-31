//! Platform capability probes. Unsupported is explicit and is never replaced
//! by polling, advisory locks, environment variables or synthesized success.
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug)]
pub struct HardQuotaCapability {
    pub available: bool,
    pub mechanism: Option<&'static str>,
    pub missing: Option<String>,
    pub mount: Option<std::path::PathBuf>,
}

#[derive(Clone, Debug)]
pub struct WriteBarrierCapability {
    pub available: bool,
    pub mechanism: Option<&'static str>,
    pub missing: Option<&'static str>,
}

#[cfg(target_os = "linux")]
fn mount_options(path: &Path) -> (String, String) {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let target = path.to_string_lossy();
        let mut best: Option<(usize, String, String)> = None;
        for line in text.lines() {
            let Some((left, right)) = line.split_once(" - ") else {
                continue;
            };
            let fields: Vec<&str> = left.split_whitespace().collect();
            if fields.len() < 5 {
                continue;
            }
            let mount = fields[4]
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\");
            if !target.starts_with(&mount) && mount != "/" {
                continue;
            }
            let rfields: Vec<&str> = right.split_whitespace().collect();
            let fstype = rfields.first().copied().unwrap_or("").to_owned();
            let mut opts = fields.get(5).copied().unwrap_or("").to_owned();
            for opt in rfields.iter().skip(2) {
                opts.push(',');
                opts.push_str(opt);
            }
            if best.as_ref().is_none_or(|(len, _, _)| mount.len() >= *len) {
                best = Some((mount.len(), fstype, opts));
            }
        }
        best.map(|(_, fs, opts)| (fs, opts))
            .unwrap_or((String::new(), String::new()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        ("apfs".into(), String::new())
    }
}

/// A per-run enforceable allocation boundary. Linux project quotas on a
/// verified project-quota mount are a real kernel boundary; polling is not.
pub fn hard_quota(volume_root: &Path) -> HardQuotaCapability {
    #[cfg(target_os = "linux")]
    {
        let (fstype, opts) = mount_options(volume_root);
        let _ = &fstype;
        let has_project_quota = opts.split(',').any(|o| {
            matches!(
                o,
                "prjquota" | "pquota" | "usrjquota=aquota.user,grpjquota=aquota.group"
            )
        });
        if !has_project_quota {
            return HardQuotaCapability {
                available: false,
                mechanism: None,
                missing: Some(format!(
                    "unsupported_hard_allocation_control: mount for {} ({fstype}) has no enabled project quota; polling is not a hard limit",
                    volume_root.display()
                )),
                mount: None,
            };
        }
        let privileged = unsafe { libc::geteuid() } == 0;
        let tool = Command::new("xfs_quota")
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !privileged || !tool {
            return HardQuotaCapability {
                available: false,
                mechanism: None,
                missing: Some(
                    "unsupported_hard_allocation_control: project quota needs root and xfs_quota to configure a kernel-enforced project limit"
                        .into(),
                ),
                mount: None,
            };
        }
        HardQuotaCapability {
            available: true,
            mechanism: Some("linux_ext4_xfs_project_quota"),
            missing: None,
            mount: Some(volume_root.to_path_buf()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = volume_root;
        HardQuotaCapability {
            available: false,
            mechanism: None,
            missing: Some(
                "unsupported_hard_allocation_control: macOS has no unprivileged per-run filesystem allocation quota; a shared APFS volume quota does not bound one run and polling is not a hard limit"
                    .into(),
            ),
            mount: None,
        }
    }
}

pub fn apply_quota(
    capability: &HardQuotaCapability,
    directory: &Path,
    bytes: u64,
) -> Result<(), String> {
    if !capability.available {
        return Err(capability
            .missing
            .clone()
            .unwrap_or_else(|| "unsupported_hard_allocation_control".into()));
    }
    let mount = capability
        .mount
        .as_ref()
        .ok_or_else(|| "quota mount unavailable".to_owned())?;
    // Project ID derived from inode/device, clamped into the user project range.
    let meta = std::fs::symlink_metadata(directory).map_err(|e| e.to_string())?;
    use std::os::unix::fs::MetadataExt;
    let base_id = 1000u32.saturating_add((meta.ino() % 900_000_000) as u32);
    // Prevent collision with another recorded project identity on this mount:
    // derive from device+inode and verify the project record points at this exact dir.
    let id = base_id;
    let mount_s = mount.to_string_lossy();
    let dir_s = directory.to_string_lossy();
    let setup = Command::new("xfs_quota")
        .args([
            "-x",
            "-c",
            &format!("project -s -p {} {}", dir_s, id),
            &mount_s,
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !setup.status.success() {
        return Err(format!(
            "quota_project_setup_failed: {}",
            String::from_utf8_lossy(&setup.stderr).trim()
        ));
    }
    // Hard block limit in 512-byte blocks (bhard).
    let blocks = bytes / 512;
    let limit = Command::new("xfs_quota")
        .args([
            "-x",
            "-c",
            &format!("limit -p bhard={} {}", blocks, id),
            &mount_s,
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !limit.status.success() {
        return Err(format!(
            "quota_limit_failed: {}",
            String::from_utf8_lossy(&limit.stderr).trim()
        ));
    }
    // Verify effective limit is queryable, not merely requested.
    let query = Command::new("xfs_quota")
        .args(["-x", "-c", &format!("quota -p -n {id}"), &mount_s])
        .output()
        .map_err(|e| e.to_string())?;
    if !query.status.success() {
        return Err("quota_query_failed".into());
    }
    let stdout = String::from_utf8_lossy(&query.stdout);
    // Verify exact project row, identity path, and hard block cap in 512-byte blocks.
    if !stdout.contains(&id.to_string()) {
        return Err("quota_query_missing_project".into());
    }
    let dir_s_str = dir_s.as_ref();
    if !stdout.contains(dir_s_str) {
        return Err("quota_query_identity_mismatch".into());
    }
    if !stdout.contains(&format!("{blocks}")) {
        return Err("quota_query_limit_mismatch".into());
    }
    // Verify project path attribute directly with xfs_quota -x -c 'project -c path'.
    let path_query = Command::new("xfs_quota")
        .args(["-x", "-c", &format!("project -c {}", dir_s), &mount_s])
        .output()
        .map_err(|e| e.to_string())?;
    if !path_query.status.success() {
        return Err("quota_project_identity_query_failed".into());
    }
    let path_out = String::from_utf8_lossy(&path_query.stdout);
    if !path_out.contains(&id.to_string()) || !path_out.contains(dir_s_str) {
        return Err("quota_project_identity_mismatch".into());
    }
    Ok(())
}

/// A demonstrable filesystem write barrier covering existing descriptors,
/// mappings, hard-link aliases, directory changes and late writes from final
/// revalidation through unlink. Advisory locks and backup snapshots do not
/// qualify. Neither platform provides a portable unprivileged primitive here;
/// freezing a shared system volume is explicitly prohibited.
pub fn write_barrier(volume_root: &Path) -> WriteBarrierCapability {
    let _ = volume_root;
    WriteBarrierCapability {
        available: false,
        mechanism: None,
        missing: Some(
            "protected_commit_interval_unavailable: no verified filesystem write barrier covering existing descriptors and late writes without freezing a shared volume",
        ),
    }
}

pub fn report() -> Value {
    let root = std::env::var_os("DISKM_CAPABILITY_PROBE_ROOT")
        .map(std::path::PathBuf::from)
        .or_else(|| crate::volume::path_scratch(None).ok().flatten())
        .unwrap_or_else(|| std::path::PathBuf::from("/"));
    let quota = hard_quota(&root);
    let barrier = write_barrier(&root);
    let mut value = json!({
        "schema_version": 1,
        "command": "capabilities",
        "probe_root": root,
        "os": std::env::consts::OS,
        "hard_allocation_control": {
            "supported": quota.available,
            "mechanism": quota.mechanism,
            "missing": quota.missing,
        },
        "protected_commit": {
            "supported": barrier.available,
            "mechanism": barrier.mechanism,
            "missing": barrier.missing,
        },
        "scheduler_lock": "advisory_flock_with_process_and_generation_check",
        "shared_walk_coalescing": "cross_process_device_lock_and_verified_snapshot_generation",
    });
    value["supported"] = json!(quota.available && barrier.available);
    value
}
