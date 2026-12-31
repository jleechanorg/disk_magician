//! Scratch mount resolution, verification and capacity measurement.
use crate::util;
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    pub name: String,
    pub free_bytes: u64,
    pub path: PathBuf,
}

pub fn configuration() -> io::Result<Value> {
    let home = util::home()?;
    if let Some(path) = std::env::var_os("DISK_MAGICIAN_CONFIG").filter(|p| !p.is_empty()) {
        let bytes = util::read_bounded(Path::new(&path), 4 << 20)?;
        return serde_json::from_slice(&bytes).map_err(io::Error::other);
    }
    let candidates = [
        std::env::var_os("XDG_CONFIG_HOME")
            .map_or_else(|| home.join(".config"), PathBuf::from)
            .join("disk-magician/config.json"),
        home.join(".config/disk-magician/config.json"),
        home.join("Scratch/.disk-magician-config.json"),
    ];
    for path in &candidates {
        match util::read_bounded(path, 4 << 20) {
            Ok(bytes) if !bytes.is_empty() => {
                return serde_json::from_slice(&bytes).map_err(io::Error::other)
            }
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(json!({}))
}

fn configured_mount(config: &Value) -> io::Result<Option<PathBuf>> {
    if !config.is_object() {
        return Err(io::Error::other("configuration must be an object"));
    }
    let Some(volumes) = config.get("volumes") else {
        return Ok(None);
    };
    let scratch = volumes
        .get("classes")
        .and_then(|c| c.get("scratch"))
        .ok_or_else(|| io::Error::other("Scratch configuration unavailable"))?;
    let mount = scratch
        .get("mountpoint")
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|p| p.is_absolute() && *p != Path::new("/"))
        .ok_or_else(|| io::Error::other("invalid Scratch mountpoint"))?;
    Ok(Some(mount.to_path_buf()))
}

fn registry_entry() -> io::Result<Option<Value>> {
    let state = util::state_dir(None)?;
    let path = state.join("volumes/registry.json");
    let value: Option<Value> = util::read_json_if_exists(&path, 4 << 20)?;
    let Some(registry) = value else {
        return Ok(None);
    };
    if registry["schema_version"].as_u64() != Some(1) || !registry["volumes"].is_object() {
        return Err(io::Error::other("invalid Scratch registry"));
    }
    Ok(registry["volumes"].get("scratch").cloned())
}

pub fn scratch_registered() -> io::Result<Option<PathBuf>> {
    let config = configuration()?;
    scratch_registered_with(&config)
}

fn scratch_registered_with(config: &Value) -> io::Result<Option<PathBuf>> {
    let Some(mount) = configured_mount(config)? else {
        return Ok(None);
    };
    let Some(entry) = registry_entry()? else {
        return Ok(None);
    };
    if entry.get("state").and_then(Value::as_str) != Some("active") {
        return Ok(None);
    }
    if entry
        .get("mountpoint")
        .and_then(Value::as_str)
        .map(Path::new)
        != Some(mount.as_path())
    {
        return Err(io::Error::other("Scratch registry mountpoint mismatch"));
    }
    let meta = match fs::symlink_metadata(&mount) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::other("registered Scratch mount is not present"))
        }
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return Err(io::Error::other("Scratch mount is not a directory"));
    }
    let canonical = fs::canonicalize(&mount)?;
    if canonical != mount {
        return Err(io::Error::other("Scratch mountpoint is not canonical"));
    }
    if entry.get("quota_bytes").and_then(Value::as_u64).is_none() {
        return Err(io::Error::other("Scratch registry quota missing"));
    }
    Ok(Some(canonical))
}

/// Resolve the registered Scratch mount, or None when unconfigured.
pub fn path_scratch(verify: Option<&Path>) -> io::Result<Option<PathBuf>> {
    let config = configuration()?;
    let Some(_mount) = configured_mount(&config)? else {
        if let Some(expected) = verify {
            if expected == Path::new("/") {
                return Err(io::Error::other("invalid expected Scratch mount"));
            }
            // No configured Scratch; explicit expected path is unavailable.
            return Err(io::Error::other("Scratch mount is not registered"));
        }
        return Ok(None);
    };
    let Some(root) = scratch_registered_with(&config)? else {
        return Ok(None);
    };
    if let Some(expected) = verify {
        let expected = fs::canonicalize(expected)
            .map_err(|e| io::Error::other(format!("expected mount unavailable: {e}")))?;
        if expected != root {
            return Err(io::Error::other(
                "Scratch mountpoint differs from configuration",
            ));
        }
    }
    Ok(Some(root))
}

pub fn verify_mount(expected: &Path) -> io::Result<()> {
    path_scratch(Some(expected)).map(|_| ())
}

pub fn backing_pools(scratch: &Path) -> io::Result<Vec<Pool>> {
    let mut pools = Vec::new();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        // Root backing filesystem.
        if let Ok(free) = util::free_bytes(Path::new("/")) {
            pools.push(Pool {
                name: "root".into(),
                free_bytes: free,
                path: PathBuf::from("/"),
            });
        }
        // Scratch filesystem separately. Never add the two views.
        let scratch_dev = fs::metadata(scratch)?.dev();
        let root_dev = fs::metadata("/")?.dev();
        if scratch_dev != root_dev {
            if let Ok(free) = util::free_bytes(scratch) {
                pools.push(Pool {
                    name: "scratch".into(),
                    free_bytes: free,
                    path: scratch.to_path_buf(),
                });
            }
        }
        // Backing image may live on root; already accounted by root free bytes.
    }
    #[cfg(target_os = "macos")]
    {
        // Mac Data and Scratch share the APFS container. Account once.
        let free = util::free_bytes(Path::new("/System/Volumes/Data"))
            .or_else(|_| util::free_bytes(scratch))?;
        pools.push(Pool {
            name: "apfs_container".into(),
            free_bytes: free,
            path: PathBuf::from("/System/Volumes/Data"),
        });
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let free = util::free_bytes(scratch)?;
        pools.push(Pool {
            name: "scratch".into(),
            free_bytes: free,
            path: scratch.to_path_buf(),
        });
    }
    if pools.is_empty() {
        return Err(io::Error::other("no measurable storage pool"));
    }
    Ok(pools)
}

/// Resolve a contained scratch subpath, creating directories anchored under root.
pub fn create_contained(root: &Path, target: &Path) -> io::Result<PathBuf> {
    let root = fs::canonicalize(root)?;
    let relative = target
        .strip_prefix(&root)
        .map_err(|_| io::Error::other("subpath escapes Scratch root"))?;
    let mut cur = root.clone();
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(io::Error::other("subpath escapes Scratch root"));
        };
        cur.push(name);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(io::Error::other(
                        "Scratch subpath contains a symlink or non-directory",
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
            }
            Err(e) => return Err(e),
        }
    }
    if !fs::canonicalize(&cur)?.starts_with(&root) {
        return Err(io::Error::other("subpath escapes Scratch root"));
    }
    Ok(cur)
}

pub fn scratch_dir(subpath: Option<&str>) -> io::Result<PathBuf> {
    let registered = path_scratch(None)?;
    let is_registered = registered.is_some();
    let root = match registered {
        Some(r) => r,
        None => {
            // Fallback to temp only for ad-hoc calls; admission requires registration.
            std::env::temp_dir()
        }
    };
    let Some(sub) = subpath else {
        return Ok(root);
    };
    let bytes = sub.as_bytes();
    let stripped = bytes.strip_prefix(b"/").unwrap_or(bytes);
    if stripped.is_empty() || sub.contains("..") || sub.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid subpath: {sub}"),
        ));
    }
    let target = root.join(
        std::str::from_utf8(stripped)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid subpath"))?,
    );
    if is_registered {
        create_contained(&root, &target)
    } else {
        fs::create_dir_all(&target)?;
        Ok(target)
    }
}
