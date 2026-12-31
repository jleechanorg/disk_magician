//! Shared measured inventory with subtree snapshots and traversal coalescing.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct WalkItem {
    pub path: PathBuf,
    pub kind: String,
    pub apparent: u64,
    pub allocated: u64,
    pub mtime: i64,
    pub mtime_nanos: i128,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub newest_data: Option<i64>,
    pub newest_git: Option<i64>,
    pub newest_dir: Option<i64>,
    pub incomplete: bool,
    pub error: Option<String>,
    pub git_marker: String,
    pub depth: usize,
}

impl WalkItem {
    fn to_value(&self) -> Value {
        json!({
            "schema_version": 1,
            "kind": self.kind,
            "path": self.path.to_string_lossy(),
            "device": self.dev,
            "inode": self.ino,
            "hard_links": self.nlink,
            "apparent_bytes": self.apparent,
            "allocated_bytes": self.allocated,
            "mtime_unix_seconds": self.mtime,
            "mtime_unix_nanos": self.mtime_nanos.to_string(),
            "newest_data_mtime_unix_seconds": self.newest_data,
            "newest_git_admin_mtime_unix_seconds": self.newest_git,
            "newest_directory_mtime_unix_seconds": self.newest_dir,
            "git_marker": self.git_marker,
            "incomplete": self.incomplete,
            "error": self.error,
            "depth": self.depth,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub host: String,
    pub root: PathBuf,
    pub device: u64,
    pub mount_id: u64,
    pub mount_generation: String,
    pub options: String,
    pub coverage: String,
    pub complete: bool,
    pub observed_at: f64,
    pub invalidated: bool,
    pub root_mtime_nanos: i128,
    pub items: Vec<WalkItem>,
}

impl Snapshot {
    pub fn subtree_complete(&self, root: &Path) -> bool {
        self.complete
            && self.root == root
            && !self.invalidated
            && self.items.iter().all(|i| !i.incomplete)
    }
    fn to_bytes(&self) -> Vec<u8> {
        let mut map = serde_json::Map::new();
        map.insert("host".into(), json!(self.host));
        map.insert("root".into(), json!(self.root));
        map.insert("device".into(), json!(self.device));
        map.insert("mount_id".into(), json!(self.mount_id));
        map.insert("mount_generation".into(), json!(self.mount_generation));
        map.insert("options".into(), json!(self.options));
        map.insert("coverage".into(), json!(self.coverage));
        map.insert("complete".into(), json!(self.complete));
        map.insert("observed_at".into(), json!(self.observed_at));
        map.insert(
            "root_mtime_nanos".into(),
            json!(self.root_mtime_nanos.to_string()),
        );
        map.insert(
            "items".into(),
            json!(self
                .items
                .iter()
                .map(WalkItem::to_value)
                .collect::<Vec<_>>()),
        );
        serde_json::to_vec(&Value::Object(map)).unwrap_or_default()
    }
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let v: Value = serde_json::from_slice(bytes).ok()?;
        let items = v["items"]
            .as_array()?
            .iter()
            .map(|row| -> Option<WalkItem> {
                Some(WalkItem {
                    path: PathBuf::from(row["path"].as_str()?),
                    kind: row["kind"].as_str()?.to_owned(),
                    apparent: row["apparent_bytes"].as_u64()?,
                    allocated: row["allocated_bytes"].as_u64()?,
                    mtime: row["mtime_unix_seconds"].as_i64()?,
                    mtime_nanos: row["mtime_unix_nanos"]
                        .as_str()
                        .and_then(|v| v.parse::<i128>().ok())
                        .or_else(|| row["mtime_unix_nanos"].as_i64().map(i128::from))
                        .unwrap_or(0),
                    dev: row["device"].as_u64()?,
                    ino: row["inode"].as_u64()?,
                    nlink: row["hard_links"].as_u64()?,
                    newest_data: row["newest_data_mtime_unix_seconds"].as_i64(),
                    newest_git: row["newest_git_admin_mtime_unix_seconds"].as_i64(),
                    newest_dir: row["newest_directory_mtime_unix_seconds"].as_i64(),
                    incomplete: row["incomplete"].as_bool()?,
                    error: row["error"].as_str().map(str::to_owned),
                    git_marker: row["git_marker"].as_str()?.to_owned(),
                    depth: row["depth"].as_u64()? as usize,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            host: v["host"].as_str()?.to_owned(),
            root: PathBuf::from(v["root"].as_str()?),
            device: v["device"].as_u64()?,
            mount_id: v["mount_id"].as_u64()?,
            mount_generation: v["mount_generation"].as_str()?.to_owned(),
            options: v["options"].as_str()?.to_owned(),
            coverage: v["coverage"].as_str()?.to_owned(),
            complete: v["complete"].as_bool()?,
            observed_at: v["observed_at"].as_f64()?,
            invalidated: false,
            root_mtime_nanos: v["root_mtime_nanos"]
                .as_str()
                .and_then(|s| s.parse::<i128>().ok())
                .or_else(|| v["root_mtime_nanos"].as_i64().map(i128::from))
                .unwrap_or(0),
            items,
        })
    }
}

fn hostname() -> String {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/bin/hostname")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    }
}

#[cfg(target_os = "linux")]
fn mount_facts(path: &Path) -> (u64, String, String) {
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let target = path.to_string_lossy();
    let mut best: Option<(usize, u64, String, String)> = None;
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut fields = left.split_whitespace();
        let Some(mount_id) = fields.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        let _parent = fields.next();
        let _major = fields.next();
        let _minor = fields.next();
        let _root = fields.next();
        let Some(mount_point) = fields.next() else {
            continue;
        };
        let mount_point = mount_point
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        if !target.starts_with(&mount_point) && !(mount_point == "/") {
            continue;
        }
        let mut opts = fields.skip(2).collect::<Vec<_>>();
        let mut rfields = right.split_whitespace();
        let _fstype = rfields.next();
        let _source = rfields.next();
        for o in rfields {
            opts.push(o);
        }
        let generation = format!("{mount_id}:{}", opts.join(","));
        if best.as_ref().is_none_or(|b| mount_point.len() >= b.0) {
            best = Some((mount_point.len(), mount_id, generation, opts.join(",")));
        }
    }
    best.map(|(_, id, gen, opts)| (id, gen, opts))
        .unwrap_or((0, "0:".into(), String::new()))
}

#[cfg(not(target_os = "linux"))]
fn mount_facts(path: &Path) -> (u64, String, String) {
    let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).unwrap_or_default();
    let mut st = unsafe { std::mem::zeroed::<libc::statfs>() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return (0, "0:".into(), String::new());
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&st.f_fsid as *const libc::fsid_t) as *const u8,
            std::mem::size_of::<libc::fsid_t>(),
        )
    };
    let mount_id = bytes
        .iter()
        .fold(0u64, |acc, b| acc.wrapping_mul(131).wrapping_add(*b as u64));
    let gen = format!("{mount_id:x}");
    (mount_id, gen, String::new())
}

pub fn snapshot_dir() -> io::Result<PathBuf> {
    let dir = crate::util::state_dir(None)?.join("inventory-snapshots");
    crate::util::create_private_dir(&dir)?;
    Ok(dir)
}

fn snapshot_key(
    root: &Path,
    device: u64,
    mount_id: u64,
    generation: &str,
    options: &str,
    coverage: &str,
) -> String {
    let mut h = Sha256::new();
    for part in [
        hostname().as_bytes(),
        root.to_string_lossy().as_bytes(),
        &device.to_le_bytes(),
        &mount_id.to_le_bytes(),
        generation.as_bytes(),
        options.as_bytes(),
        coverage.as_bytes(),
    ] {
        h.update(part);
        h.update([0u8]);
    }
    format!("{:x}", h.finalize())
}

fn invalidate_matching_locked(item_path: &Path, fingerprint: Option<&str>) -> bool {
    let dir = match snapshot_dir() {
        Ok(d) => d,
        Err(_) => return false,
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    let mut invalidated = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".snapshot.json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        let Some(mut snap) = Snapshot::from_bytes(&bytes) else {
            continue;
        };
        let path_matches = item_path.starts_with(&snap.root) || snap.root.starts_with(item_path);
        let fp_matches = fingerprint.is_none();
        if path_matches || fp_matches {
            // Invalidate entries whose affected subtree covers the write or whose
            // scope fingerprint matches. Rewrite as invalidated.
            if path_matches || fp_matches {
                snap.invalidated = true;
                snap.complete = false;
                if let Ok(data) = serde_json::to_vec(&json!({
                    "host": snap.host, "root": snap.root, "device": snap.device,
                    "mount_id": snap.mount_id, "mount_generation": snap.mount_generation,
                    "options": snap.options, "coverage": snap.coverage,
                    "complete": false, "observed_at": snap.observed_at, "invalidated": true,
                    "items": []
                })) {
                    let _ = crate::util::write_atomic(&path, &data);
                }
                invalidated = true;
            }
        }
    }
    invalidated
}

/// Invalidate snapshots affected by a write to `path`. `scope` optionally names
/// the scan scope fingerprint when a mount/traversal event invalidates all.
pub fn invalidate_after_write(path: &Path, scope_fingerprint: Option<&str>) -> bool {
    let mut changed = false;
    {
        let mut reg = shared_registry().lock().unwrap();
        for (_, entry) in reg.iter_mut() {
            if same_scope(&entry.scope_root, path) || scope_fingerprint.is_some() {
                changed = true;
                let mut invalid = Snapshot {
                    root: entry.scope_root.clone(),
                    device: entry.device,
                    invalidated: true,
                    ..Default::default()
                };
                invalid.complete = false;
                *entry.state.lock().unwrap() = Arc::new(SharedState::Done(invalid));
            }
        }
    }
    if invalidate_matching_locked(path, scope_fingerprint) {
        changed = true;
    }
    changed
}

/// In-process registry entries marked invalid by writes or mount/event gaps.
pub fn invalidate_registry_all() {
    let mut reg = shared_registry().lock().unwrap();
    for (_, entry) in reg.iter_mut() {
        let mut invalid = Snapshot {
            root: entry.scope_root.clone(),
            device: entry.device,
            invalidated: true,
            ..Default::default()
        };
        invalid.complete = false;
        *entry.state.lock().unwrap() = Arc::new(SharedState::Done(invalid));
    }
}

#[cfg(test)]
pub fn registry_roots() -> Vec<PathBuf> {
    shared_registry()
        .lock()
        .unwrap()
        .values()
        .map(|e| e.scope_root.clone())
        .collect()
}

enum SharedState {
    Running(Arc<Mutex<Option<Snapshot>>>),
    Done(Snapshot),
}

struct SharedEntry {
    scope_root: PathBuf,
    device: u64,
    state: Arc<Mutex<Arc<SharedState>>>,
}

impl SharedEntry {
    fn state(&self) -> Arc<SharedState> {
        self.state.lock().unwrap().clone()
    }
}

static SHARED: OnceLock<Mutex<HashMap<String, Arc<SharedEntry>>>> = OnceLock::new();
fn shared_registry() -> &'static Mutex<HashMap<String, Arc<SharedEntry>>> {
    SHARED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn same_scope(existing: &Path, requested: &Path) -> bool {
    existing == requested || requested.starts_with(existing) || existing.starts_with(requested)
}

fn scope_prefix(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

#[cfg(test)]
fn snapshot_locks() -> &'static Mutex<Option<HashMap<String, Snapshot>>> {
    static LOCKS: OnceLock<Mutex<Option<HashMap<String, Snapshot>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(Some(HashMap::new())))
}

#[derive(Default, Clone)]
struct Totals {
    apparent: u64,
    allocated: u64,
    newest_data: Option<i64>,
    newest_git: Option<i64>,
    newest_dir: Option<i64>,
    incomplete: bool,
}

fn mtime_nanos(meta: &fs::Metadata) -> i128 {
    meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128
}

fn max_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    }
}

fn walk_path(
    path: &Path,
    device: u64,
    root: &Path,
    all_files: bool,
    explicit_file: bool,
    links: &mut std::collections::HashSet<(u64, u64)>,
    items: &mut Vec<WalkItem>,
    depth: usize,
) -> Totals {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(error) => {
            items.push(WalkItem {
                path: path.to_path_buf(),
                kind: "error".into(),
                apparent: 0,
                allocated: 0,
                mtime: 0,
                mtime_nanos: 0,
                dev: 0,
                ino: 0,
                nlink: 0,
                newest_data: None,
                newest_git: None,
                newest_dir: None,
                incomplete: true,
                error: Some(error.to_string()),
                git_marker: "none".into(),
                depth,
            });
            return Totals {
                incomplete: true,
                ..Totals::default()
            };
        }
    };
    if path.to_str().is_none() {
        items.push(WalkItem {
            path: path.to_path_buf(),
            kind: "error".into(),
            apparent: 0,
            allocated: 0,
            mtime: 0,
            mtime_nanos: 0,
            dev: 0,
            ino: 0,
            nlink: 0,
            newest_data: None,
            newest_git: None,
            newest_dir: None,
            incomplete: true,
            error: Some("non-UTF-8 path".into()),
            git_marker: "none".into(),
            depth,
        });
        return Totals {
            incomplete: true,
            ..Totals::default()
        };
    }
    if meta.dev() != device {
        items.push(WalkItem {
            path: path.to_path_buf(),
            kind: "mount_boundary".into(),
            apparent: 0,
            allocated: 0,
            mtime: meta.mtime(),
            mtime_nanos: mtime_nanos(&meta),
            dev: meta.dev(),
            ino: meta.ino(),
            nlink: meta.nlink(),
            newest_data: None,
            newest_git: None,
            newest_dir: None,
            incomplete: true,
            error: None,
            git_marker: "none".into(),
            depth,
        });
        return Totals {
            incomplete: true,
            ..Totals::default()
        };
    }
    let is_link = meta.file_type().is_symlink();
    let admin = path.components().any(|p| p.as_os_str() == ".git");
    if meta.is_file() || is_link {
        let mut facts = Totals {
            apparent: meta.len(),
            ..Totals::default()
        };
        if meta.nlink() <= 1 || links.insert((meta.dev(), meta.ino())) {
            facts.allocated = meta.blocks().saturating_mul(512);
        }
        if admin {
            facts.newest_git = Some(meta.mtime());
        } else {
            facts.newest_data = Some(meta.mtime());
        }
        if is_link {
            items.push(WalkItem {
                path: path.to_path_buf(),
                kind: "symlink".into(),
                apparent: facts.apparent,
                allocated: facts.allocated,
                mtime: meta.mtime(),
                mtime_nanos: mtime_nanos(&meta),
                dev: meta.dev(),
                ino: meta.ino(),
                nlink: meta.nlink(),
                newest_data: facts.newest_data,
                newest_git: facts.newest_git,
                newest_dir: None,
                incomplete: false,
                error: None,
                git_marker: "none".into(),
                depth,
            });
        } else if explicit_file || all_files || meta.len() >= 100 * 1024 * 1024 || path != root {
            // Emit every explicit non-root file of interest; inside trees emit
            // files only when requested or large for the streaming inventory.
            if explicit_file || all_files || meta.len() >= 100 * 1024 * 1024 {
                items.push(WalkItem {
                    path: path.to_path_buf(),
                    kind: "file".into(),
                    apparent: facts.apparent,
                    allocated: facts.allocated,
                    mtime: meta.mtime(),
                    mtime_nanos: mtime_nanos(&meta),
                    dev: meta.dev(),
                    ino: meta.ino(),
                    nlink: meta.nlink(),
                    newest_data: facts.newest_data,
                    newest_git: facts.newest_git,
                    newest_dir: None,
                    incomplete: false,
                    error: None,
                    git_marker: "none".into(),
                    depth,
                });
            }
        }
        return facts;
    }
    if !meta.is_dir() {
        items.push(WalkItem {
            path: path.to_path_buf(),
            kind: "other".into(),
            apparent: meta.len(),
            allocated: meta.blocks().saturating_mul(512),
            mtime: meta.mtime(),
            mtime_nanos: mtime_nanos(&meta),
            dev: meta.dev(),
            ino: meta.ino(),
            nlink: meta.nlink(),
            newest_data: None,
            newest_git: None,
            newest_dir: None,
            incomplete: false,
            error: None,
            git_marker: "none".into(),
            depth,
        });
        return Totals::default();
    }
    let mut facts = Totals {
        apparent: meta.len(),
        allocated: meta.blocks().saturating_mul(512),
        ..Totals::default()
    };
    if admin {
        facts.newest_git = Some(meta.mtime());
    } else {
        facts.newest_dir = Some(meta.mtime());
    }
    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(error) => {
            facts.incomplete = true;
            items.push(WalkItem {
                path: path.to_path_buf(),
                kind: "directory".into(),
                apparent: facts.apparent,
                allocated: facts.allocated,
                mtime: meta.mtime(),
                mtime_nanos: mtime_nanos(&meta),
                dev: meta.dev(),
                ino: meta.ino(),
                nlink: meta.nlink(),
                newest_data: None,
                newest_git: facts.newest_git,
                newest_dir: facts.newest_dir,
                incomplete: true,
                error: Some(error.to_string()),
                git_marker: "none".into(),
                depth,
            });
            return facts;
        }
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => children.push(entry.path()),
            Err(error) => {
                facts.incomplete = true;
                items.push(WalkItem {
                    path: path.to_path_buf(),
                    kind: "error".into(),
                    apparent: 0,
                    allocated: 0,
                    mtime: 0,
                    mtime_nanos: 0,
                    dev: 0,
                    ino: 0,
                    nlink: 0,
                    newest_data: None,
                    newest_git: None,
                    newest_dir: None,
                    incomplete: true,
                    error: Some(error.to_string()),
                    git_marker: "none".into(),
                    depth,
                });
            }
        }
    }
    children.sort();
    for child in children {
        let child_facts = walk_path(
            &child,
            device,
            root,
            all_files,
            false,
            links,
            items,
            depth + 1,
        );
        facts.apparent = facts.apparent.saturating_add(child_facts.apparent);
        facts.allocated = facts.allocated.saturating_add(child_facts.allocated);
        facts.incomplete |= child_facts.incomplete;
        facts.newest_dir = max_opt(facts.newest_dir, child_facts.newest_dir);
        facts.newest_data = max_opt(facts.newest_data, child_facts.newest_data);
        facts.newest_git = max_opt(facts.newest_git, child_facts.newest_git);
    }
    let marker = match fs::symlink_metadata(path.join(".git")) {
        Ok(g) if g.is_file() => "worktree_file",
        Ok(g) if g.is_dir() => "repository_directory",
        _ => "none",
    };
    items.push(WalkItem {
        path: path.to_path_buf(),
        kind: "directory".into(),
        apparent: facts.apparent,
        allocated: facts.allocated,
        mtime: meta.mtime(),
        mtime_nanos: mtime_nanos(&meta),
        dev: meta.dev(),
        ino: meta.ino(),
        nlink: meta.nlink(),
        newest_data: facts.newest_data,
        newest_git: facts.newest_git,
        newest_dir: facts.newest_dir,
        incomplete: facts.incomplete,
        error: None,
        git_marker: marker.into(),
        depth,
    });
    facts
}

fn walk_snapshot(root: &Path, all_files: bool) -> io::Result<Snapshot> {
    let root = fs::canonicalize(root)?;
    let meta = fs::symlink_metadata(&root)?;
    let (mount_id, generation, options) = mount_facts(&root);
    let host = hostname();
    let key = snapshot_key(
        &root,
        meta.dev(),
        mount_id,
        &generation,
        &options,
        if all_files { "files" } else { "dirs" },
    );

    let mut items = Vec::new();
    let mut links = std::collections::HashSet::new();
    let explicit_file = meta.is_file();
    let totals = walk_path(
        &root,
        meta.dev(),
        &root,
        all_files,
        explicit_file,
        &mut links,
        &mut items,
        0,
    );
    let snap = Snapshot {
        host,
        root,
        device: meta.dev(),
        mount_id,
        mount_generation: generation,
        options,
        coverage: if all_files {
            "files".into()
        } else {
            "dirs".into()
        },
        complete: !totals.incomplete,
        observed_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        invalidated: false,
        root_mtime_nanos: mtime_nanos(&meta),
        items,
    };
    if let Ok(dir) = snapshot_dir() {
        let path = dir.join(format!("{key}.snapshot.json"));
        let _ = crate::util::write_atomic(&path, &snap.to_bytes());
    }
    Ok(snap)
}

fn dir_entry_signature(
    path: &Path,
) -> Option<std::collections::BTreeMap<String, (u64, u64, i64, i128)>> {
    let entries = fs::read_dir(path).ok()?;
    let mut map = std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(entry.path()).ok()?;
        map.insert(
            name,
            (meta.dev(), meta.ino(), meta.mtime(), mtime_nanos(&meta)),
        );
    }
    Some(map)
}

fn snapshot_fresh(root: &Path, snap: &Snapshot) -> bool {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return false;
    };
    if meta.dev() != snap.device {
        return false;
    }
    if mtime_nanos(&meta) != snap.root_mtime_nanos {
        return false;
    }
    // Directory mtimes on some filesystems have coarse resolution; verify the
    // direct children identity as well so same-tick replaces/renames invalidate.
    let Some(current) = dir_entry_signature(root) else {
        return false;
    };
    let mut recorded = std::collections::BTreeMap::new();
    for item in &snap.items {
        if item.depth != 1 {
            continue;
        }
        if let Some(name) = item.path.file_name().and_then(|n| n.to_str()) {
            recorded.insert(
                name.to_owned(),
                (item.dev, item.ino, item.mtime, item.mtime_nanos),
            );
        }
    }
    current == recorded
}

fn read_disk_snapshot(key: &str, root: &Path) -> Option<Snapshot> {
    let dir = snapshot_dir().ok()?;
    let path = dir.join(format!("{key}.snapshot.json"));
    let bytes = fs::read(path).ok()?;
    let snap = Snapshot::from_bytes(&bytes)?;
    if snap.subtree_complete(root) && !snap.invalidated && snapshot_fresh(root, &snap) {
        return Some(snap);
    }
    None
}

fn find_compatible_snapshot(device: u64, requested: &Path, all_files: bool) -> Option<Snapshot> {
    let dir = snapshot_dir().ok()?;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        let Some(snap) = Snapshot::from_bytes(&bytes) else {
            continue;
        };
        if snap.device != device
            || snap.invalidated
            || !snap.subtree_complete(&snap.root)
            || !(requested.starts_with(&snap.root) || snap.root.starts_with(requested))
        {
            continue;
        }
        if all_files && snap.coverage != "files" {
            continue;
        }
        if snapshot_fresh(&snap.root, &snap) {
            return Some(snap);
        }
    }
    None
}

fn traversal_lock(device: u64) -> io::Result<crate::util::Guard> {
    let dir = crate::util::state_dir(None)?.join("inventory-locks");
    crate::util::create_private_dir(&dir)?;
    let path = dir.join(format!("{device}.traverse.lock"));
    let file = crate::util::open_private(&path, true, true)?;
    crate::util::lock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX)?;
    Ok(crate::util::Guard { file })
}

/// Measure a root, joining an in-progress compatible traversal rather than
/// starting another full walk. Conflicting scopes on the same backing device
/// are serialized through a pool lock.
pub fn measure_coalesced(root: &Path, all_files: bool) -> io::Result<(Snapshot, bool, usize)> {
    let root_c = fs::canonicalize(root)?;
    let meta = fs::symlink_metadata(&root_c)?;
    let (mount_id, generation, options) = mount_facts(&root_c);
    let coverage = if all_files { "files" } else { "dirs" };
    let key = snapshot_key(
        &root_c,
        meta.dev(),
        mount_id,
        &generation,
        &options,
        coverage,
    );
    let registry = shared_registry();
    // In-process join for compatible in-progress traversal.
    {
        let mut guard = registry.lock().unwrap();
        let join_key = guard
            .iter()
            .find(|(_, e)| {
                e.device == meta.dev()
                    && same_scope(&e.scope_root, &root_c)
                    && match e.state().as_ref() {
                        SharedState::Running(_) => true,
                        SharedState::Done(s) => !s.invalidated && s.subtree_complete(&e.scope_root),
                    }
            })
            .map(|(k, _)| k.clone());
        if let Some(join_key) = join_key {
            let state = guard.get(&join_key).unwrap().state();
            drop(guard);
            match state.as_ref() {
                SharedState::Running(slot) => loop {
                    if let Ok(lock) = slot.lock() {
                        if let Some(snap) = lock.as_ref() {
                            return Ok((snap.clone(), true, 0));
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                },
                SharedState::Done(snap) => return Ok((snap.clone(), true, 0)),
            }
        }
    }
    if let Some(snap) = read_disk_snapshot(&key, &root_c) {
        return Ok((snap, true, 0));
    }
    // Cross-process traversal lock on the backing device. A waiting client
    // checks for a compatible completed snapshot after the active walk ends.
    let _traverse = traversal_lock(meta.dev())?;
    if let Some(snap) = read_disk_snapshot(&key, &root_c)
        .or_else(|| find_compatible_snapshot(meta.dev(), &root_c, all_files))
    {
        return Ok((snap, true, 0));
    }
    let entry = Arc::new(SharedEntry {
        scope_root: root_c.clone(),
        device: meta.dev(),
        state: Arc::new(Mutex::new(Arc::new(SharedState::Running(Arc::new(
            Mutex::new(None),
        ))))),
    });
    registry.lock().unwrap().insert(key.clone(), entry.clone());
    let result = walk_snapshot(&root_c, all_files);
    let mut reg = registry.lock().unwrap();
    match result {
        Ok(snap) => {
            if let SharedState::Running(slot) = entry.state().as_ref() {
                if let Ok(mut lock) = slot.lock() {
                    *lock = Some(snap.clone());
                }
            }
            let done = Arc::new(SharedEntry {
                scope_root: entry.scope_root.clone(),
                device: entry.device,
                state: Arc::new(Mutex::new(Arc::new(SharedState::Done(snap.clone())))),
            });
            reg.insert(key, done);
            Ok((snap, false, 1))
        }
        Err(e) => {
            reg.remove(&key);
            Err(e)
        }
    }
}

pub fn cleanup_floor_hours() -> io::Result<u32> {
    const AUTOMATIC_CLEANUP_MIN_HOURS: u32 = 4;
    let home = match crate::util::home() {
        Ok(h) => h,
        Err(e) => return Err(e),
    };
    let config = crate::volume::configuration().unwrap_or_else(|_| serde_json::json!({}));
    let read = |key: &str, default: u32| -> io::Result<u32> {
        let var = format!("DISK_MAGICIAN_{}", key.to_ascii_uppercase());
        let hours = match std::env::var(&var) {
            Ok(raw) => raw.trim().parse::<u32>().ok(),
            Err(std::env::VarError::NotPresent) => match config.get(key) {
                None => Some(default),
                Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()),
            },
            Err(_) => None,
        };
        hours
            .filter(|h| (AUTOMATIC_CLEANUP_MIN_HOURS..=8760).contains(h))
            .ok_or_else(|| io::Error::other(format!("invalid cleanup hours: {var} or {key}")))
    };
    let floor = read("content_floor_hours", 4)?;
    let _ = home;
    Ok(floor)
}
