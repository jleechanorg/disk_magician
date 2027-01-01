//! Read-only Battler snapshot inventory. A report is evidence, never cleanup authority.
//! The live store remains protected; this module never removes or moves a version.
mod restore;
mod open_use;
use crate::inventory;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::{fs::MetadataExt, io::AsRawFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const AGE_FLOOR: u64 = 4 * 60 * 60;
const EVIDENCE_MAX_AGE: u64 = 300;

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }
pub(super) fn is_pin(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn parse_pin(s: &str) -> Option<&str> {
    let s = s.trim_end_matches('\n');
    is_pin(s).then_some(s)
}
fn real_dir(path: &Path) -> io::Result<PathBuf> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_dir() || m.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a real directory"));
    }
    let canonical=path.canonicalize()?;
    if canonical.to_str().is_none(){return Err(io::Error::new(io::ErrorKind::InvalidInput,"non-UTF8 directory"));}
    Ok(canonical)
}
fn offline_git() -> Command {
    let mut c=Command::new("git");
    // Disallow all transport protocols even on Git versions that predate
    // GIT_NO_LAZY_FETCH. Never resolve replacement objects as the pinned tree.
    c.env("GIT_NO_LAZY_FETCH","1").env("GIT_ALLOW_PROTOCOL","")
        .env("GIT_NO_REPLACE_OBJECTS","1").env("GIT_OPTIONAL_LOCKS","0")
        .env("GIT_LFS_SKIP_SMUDGE","1");
    c
}
fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let o = offline_git().arg("-C").arg(root).args(args).output().ok()?;
    o.status.success().then_some(o.stdout)
}

#[derive(Default)]
struct Scan {
    refs: BTreeMap<String, Vec<Value>>,
    unresolved: Vec<Value>,
    checkouts: BTreeSet<PathBuf>,
    inspected: BTreeSet<PathBuf>,
    walked: BTreeSet<(u64,u64)>,
    git_common: BTreeSet<PathBuf>,
    primary_root: Option<PathBuf>,
    registered: BTreeSet<PathBuf>,
    partials: Vec<PathBuf>,
    setup_active: bool,
}
impl Scan {
    fn gap(&mut self, kind: &str, path: &Path) {
        self.unresolved.push(json!({"kind":kind,"path":path.to_string_lossy()}));
    }
    fn reference(&mut self, pin: &str, kind: &str, source: &Path) {
        if !is_pin(pin) { self.gap("invalid_pin", source); return; }
        let row = json!({"kind":kind,"source":source.to_string_lossy()});
        let rows = self.refs.entry(pin.to_owned()).or_default();
        if !rows.contains(&row) { rows.push(row); }
    }
    fn lock(&mut self, root: &Path) -> Option<String> {
        let path = root.join("worldai-assets.lock");
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() && m.len() <= 128 => {
                match fs::read_to_string(&path).ok().and_then(|v| parse_pin(&v).map(str::to_owned)) {
                    Some(pin) => { self.reference(&pin,"lock",&path); Some(pin) }
                    None => { self.gap("invalid_lock",&path); None }
                }
            }
            Ok(_) => { self.gap("unsafe_lock",&path); None }
            Err(_) => { self.gap("missing_or_unreadable_lock",&path); None }
        }
    }
    fn checkout(&mut self, root: &Path, cache: &Path) {
        if !self.inspected.insert(root.to_path_buf()) { return; }
        let pin = self.lock(root);
        if let Some(id) = pin.as_deref() {
            let kind = if self.primary_root.as_deref()==Some(root) {"main_checkout"}
                else if root.join(".git").is_dir() {"standalone_checkout"}
                else if self.registered.contains(root) {"registered_worktree"} else {"disconnected_checkout"};
            self.reference(id, kind, root);
        }
        if root.join(".git").exists() {
            match git(root,&["show","HEAD:worldai-assets.lock"]).and_then(|v|String::from_utf8(v).ok())
                .and_then(|s|parse_pin(&s).map(str::to_owned)) {
                Some(id)=>self.reference(&id,"checked_out_commit",&root.join(".git")),
                None=>self.gap("checkout_commit_pin_unresolved",root),
            }
        }
        let layer = root.join(".worldai-assets");
        match fs::read_link(&layer) {
            Ok(target) => {
                let name = target.file_name().and_then(|s|s.to_str()).unwrap_or("");
                if is_pin(name) {
                    self.reference(name,"tracked_pointer",&layer);
                    if target != Path::new(".assets").join(name) || pin.as_deref() != Some(name) {
                        self.gap("pointer_lock_mismatch",&layer);
                    }
                    if !root.join(".assets").join(name).exists() {
                        self.gap("unresolved_tracked_pointer",&layer);
                    }
                } else { self.gap("invalid_tracked_pointer",&layer); }
            }
            Err(_) => self.gap("missing_or_unreadable_tracked_pointer",&layer),
        }
        let links = root.join(".assets");
        match fs::symlink_metadata(&links) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                match fs::read_dir(&links) {
                    Ok(entries) => for entry in entries {
                        let Ok(entry) = entry else { self.gap("unreadable_asset_link",&links); continue };
                        let path = entry.path();
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if !is_pin(&name) { self.gap("unknown_asset_link",&path); continue; }
                        self.reference(&name,"asset_link_name",&path);
                        match fs::read_link(&path) {
                            Ok(target) => {
                                let absolute = if target.is_absolute() {target} else {links.join(target)};
                                // A dangling cache target still protects the pin.
                                if absolute.parent() == Some(cache) {
                                    if let Some(id) = absolute.file_name().and_then(|s|s.to_str()) {
                                        self.reference(id,"asset_link_target",&path);
                                        if id != name { self.gap("asset_link_pin_mismatch",&path); }
                                    }
                                    if !absolute.exists() { self.gap("dangling_asset_link",&path); }
                                } else {
                                    match fs::canonicalize(&absolute) {
                                        Ok(resolved) => {
                                            if resolved.parent() == Some(cache) {
                                                if let Some(id) = resolved.file_name().and_then(|s|s.to_str()) {
                                                    self.reference(id,"asset_link_target",&path);
                                                    if id != name { self.gap("asset_link_pin_mismatch",&path); }
                                                }
                                            } else if let Some(head) = git(&resolved,&["rev-parse","HEAD"])
                                                .and_then(|v|String::from_utf8(v).ok()) {
                                                if let Some(id) = parse_pin(&head) {
                                                    self.reference(id,"edit_checkout",&path);
                                                    if id != name { self.gap("edit_checkout_pin_mismatch",&path); }
                                                } else { self.gap("unresolved_edit_checkout",&path); }
                                            } else { self.gap("unresolved_edit_checkout",&path); }
                                        }
                                        Err(_) => self.gap("dangling_asset_link",&path),
                                    }
                                }
                            }
                            Err(_) => self.gap("non_symlink_asset_entry",&path),
                        }
                    },
                    Err(_) => self.gap("unreadable_asset_links",&links),
                }
            }
            _ => self.gap("missing_or_unsafe_asset_links",&links),
        }
        if let Some(id) = pin {
            if !cache.join(&id).is_dir() { self.gap("missing_selected_version",&root.join("worldai-assets.lock")); }
        }
    }
    fn walk(&mut self, root: &Path, cache: &Path, dev: u64) {
        if root.to_str().is_none(){self.gap("non_utf8_scan_path",root);return;}
        let m = match fs::symlink_metadata(root) {
            Ok(m) => m,
            Err(_) => { self.gap("unreadable_scan_path",root); return; }
        };
        if m.file_type().is_symlink() || !m.is_dir() { return; }
        if m.dev() != dev { self.gap("unscanned_mount",root); return; }
        if root == cache || root.file_name().is_some_and(|v|v == ".git" || v == ".assets") { return; }
        if !self.walked.insert((m.dev(),m.ino())) { return; }
        let entries = match fs::read_dir(root) {
            Ok(r) => r,
            Err(_) => { self.gap("unreadable_scan_directory",root); return; }
        };
        let mut paths = Vec::new();
        let mut candidate = false;
        let mut git_marker = false;
        for entry in entries {
            let Ok(entry) = entry else { self.gap("unreadable_scan_entry",root); continue };
            let name = entry.file_name();
            git_marker |= name == ".git";
            candidate |= name == "worldai-assets.lock" || name == ".worldai-assets";
            if name == ".assets" {
                // An orphaned second link layer can hold a version even without a lock.
                match fs::symlink_metadata(entry.path()) {
                    Ok(m) if m.is_dir() && !m.file_type().is_symlink() => match fs::read_dir(entry.path()) {
                        Ok(list) => for item in list {
                            match item {
                                Ok(item) => candidate |= is_pin(&item.file_name().to_string_lossy()),
                                Err(_) => self.gap("unreadable_asset_link", &entry.path()),
                            }
                        },
                        Err(_) => self.gap("unreadable_asset_links", &entry.path()),
                    },
                    _ => { if candidate { self.gap("unsafe_asset_links",&entry.path()); } }
                }
            }
            paths.push(entry.path());
        }
        // A sparse/deleted working tree can hide every Battler marker while
        // its committed HEAD still consumes a cache version. Probe the tree
        // offline; an unrelated readable Git tree with no lock is not a consumer.
        if !candidate && git_marker {
            match fs::symlink_metadata(root.join(".git")) {
                Ok(m) if !m.file_type().is_symlink() && (m.is_file() || m.is_dir()) => {
                    match git(root, &["ls-tree", "-z", "--name-only", "HEAD", "--", "worldai-assets.lock"]) {
                        Some(entries) => candidate = !entries.is_empty(),
                        None => self.gap("git_tree_inventory_unresolved",root),
                    }
                }
                _ => self.gap("unsafe_git_marker",root),
            }
        }
        if candidate { self.checkouts.insert(root.to_path_buf()); }
        paths.sort();
        for path in paths {
            // Do not follow symlinks, and record errors rather than silently filter.
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() && !m.file_type().is_symlink() => self.walk(&path,cache,dev),
                Ok(_) => (),
                Err(_) => self.gap("unreadable_scan_entry",&path),
            }
        }
    }
    fn git_checkouts(&mut self, game: &Path) {
        self.registered.insert(game.to_path_buf());
        let common = git(game,&["rev-parse","--path-format=absolute","--git-common-dir"])
            .and_then(|v|String::from_utf8(v).ok()).map(|s|PathBuf::from(s.trim_end_matches('\n')));
        match common {
            Some(p) => { if !self.git_common.insert(p) { return; } }
            None => { self.gap("git_common_dir_unresolved",game); return; }
        }
        let Some(list) = git(game,&["worktree","list","--porcelain","-z"]) else {
            self.gap("registered_worktree_list_failed",game); return;
        };
        for field in list.split(|&b|b == 0) {
            if let Some(raw) = field.strip_prefix(b"worktree ") {
                match std::str::from_utf8(raw) {
                    Ok(p) => { self.registered.insert(PathBuf::from(p)); }
                    Err(_) => self.gap("non_utf8_registered_worktree",game),
                }
            }
        }
        for reference in ["refs/heads/main","refs/remotes/origin/main"] {
            match git(game,&["show",&format!("{reference}:worldai-assets.lock")])
                .and_then(|v|String::from_utf8(v).ok()).and_then(|s|parse_pin(&s).map(str::to_owned)) {
                Some(pin) => self.reference(&pin,"main_ref",&game.join(reference)),
                None => self.gap("main_ref_unresolved",&game.join(reference)),
            }
        }
    }
    fn external(&mut self, path: &Path, time: u64) {
        let value: Value = match read_small(path).ok().and_then(|b|serde_json::from_slice(&b).ok()) {
            Some(v) => v,
            None => { self.gap("external_consumer_evidence_unavailable",path); return; }
        };
        if value["schema"] != "asset-consumer-evidence/v1" {
            self.gap("external_consumer_evidence_schema",path); return;
        }
        let fresh = value["checked_at_unix_seconds"].as_u64()
            .is_some_and(|v|v <= time && time - v <= EVIDENCE_MAX_AGE);
        for kind in ["ci","rollback","open_use"] {
            let section = &value[kind];
            if !fresh || section["complete"] != true { self.gap(kind,path); }
            match section["pins"].as_array() {
                Some(pins) => for pin in pins {
                    if let Some(id) = pin.as_str() { self.reference(id,kind,path); }
                    else { self.gap("invalid_external_pin",path); }
                },
                None => self.gap("missing_external_pins",path),
            }
        }
    }
}

// setup_assets.sh uses flock on this existing file. Never create or truncate it.
extern "C" { fn flock(fd: i32, operation: i32) -> i32; fn geteuid() -> u32; }
fn setup_unlocked(cache: &Path) -> io::Result<bool> {
    let path = cache.join("setup.lock");
    let m = fs::symlink_metadata(&path)?;
    if !m.is_file() || m.file_type().is_symlink() { return Err(io::Error::new(io::ErrorKind::InvalidInput,"unsafe setup lock")); }
    let f = File::open(path)?;
    let opened=f.metadata()?;
    if opened.dev()!=m.dev() || opened.ino()!=m.ino(){return Err(io::Error::other("setup lock identity changed"));}
    // LOCK_SH | LOCK_NB on macOS/Linux. Closing immediately releases our probe.
    let status = unsafe { flock(f.as_raw_fd(),1 | 4) };
    if status == 0 { return Ok(true); }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::WouldBlock { Ok(false) } else { Err(e) }
}
fn read_small(path: &Path) -> io::Result<Vec<u8>> {
    let m=fs::symlink_metadata(path)?;
    if !m.is_file() || m.file_type().is_symlink() || m.len() > (16 << 20) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,"unsafe or oversized evidence file"));
    }
    fs::read(path)
}
fn hold_paths(scan: &mut Scan, path: &Path) -> Vec<PathBuf> {
    let Ok(raw) = read_small(path) else { scan.gap("holds_unreadable",path); return vec![] };
    let Ok(value) = serde_json::from_slice::<BTreeMap<PathBuf,String>>(&raw) else {
        scan.gap("holds_invalid",path); return vec![];
    };
    let mut result = Vec::new();
    for p in value.into_keys() {
        if !p.is_absolute() { scan.gap("hold_not_absolute",path); continue; }
        if let Ok(real) = p.canonicalize() { result.push(real); }
        result.push(p);
    }
    result
}
fn sealed(path: &Path, pin: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return false };
    let marker = path.join(".verified");
    let Ok(m) = fs::symlink_metadata(&marker) else { return false };
    meta.is_dir() && !meta.file_type().is_symlink() && meta.uid()==unsafe{geteuid()} && meta.mode() & 0o222 == 0
        && m.is_file() && !m.file_type().is_symlink() && m.uid()==unsafe{geteuid()} && m.mode() & 0o222 == 0
        && fs::read_to_string(marker).is_ok_and(|v|v == format!("{pin}\n"))
        && fs::symlink_metadata(path.join("layout.json")).is_ok_and(|m|m.is_file() && !m.file_type().is_symlink())
}

fn snapshot_identity(m:&fs::Metadata,facts:Option<&inventory::Facts>)->Value{
    json!({
        "device":m.dev(),"inode":m.ino(),
        "newest_data_ns":facts.and_then(|f|f.newest_data_ns),
        "newest_directory_ns":facts.and_then(|f|f.newest_directory_ns),
        "allocated":facts.map(|f|f.allocated),"apparent":facts.map(|f|f.apparent),
        "shared_hardlinks":facts.map(|f|f.shared_hardlinks)
    })
}

pub(super) fn make_report(cache: &Path, game: &Path, evidence: &Path, holds: &Path, roots: &[PathBuf], time: u64) -> Result<Value,String> {
    let cache = real_dir(cache).map_err(|e|format!("cache: {e}"))?;
    let mut scan = Scan::default();
    let mut pins = BTreeSet::new();
    let mut setup_sidecars=BTreeSet::new();
    for entry in fs::read_dir(&cache).map_err(|e|e.to_string())? {
        match entry {
            Ok(entry) => {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_pin(&name) { pins.insert(name); }
                else if name.strip_suffix(".index").is_some_and(is_pin) || name.strip_suffix(".lfs").is_some_and(is_pin){
                    setup_sidecars.insert(name);
                }
                else if name.starts_with('.') && name != "." && name != ".." {
                    scan.partials.push(entry.path());
                } else if !["repository.git","setup.lock"].contains(&name.as_str()) &&
                    !name.strip_suffix(".index").is_some_and(is_pin) &&
                    !name.strip_suffix(".lfs").is_some_and(is_pin) {
                    scan.gap("unknown_cache_entry",&entry.path());
                }
            }
            Err(_) => scan.gap("unreadable_cache_entry",&cache),
        }
    }
    match setup_unlocked(&cache) {
        Ok(false) => scan.setup_active = true,
        Ok(true) => (),
        Err(_) => scan.gap("setup_lock_unresolved",&cache.join("setup.lock")),
    }
    let game = match real_dir(game) {
        Ok(p) => { scan.git_checkouts(&p); p }
        Err(_) => { scan.gap("game_root_unresolved",game); PathBuf::from(game.to_string_lossy().into_owned()) }
    };
    scan.primary_root=Some(game.clone());
    scan.checkouts.insert(game.clone());
    let mut scanned = Vec::new();
    for root in roots {
        match real_dir(root) {
            Ok(p) => {
                match fs::symlink_metadata(&p) {
                    Ok(m) => { scan.walk(&p,&cache,m.dev()); scanned.push(p); }
                    Err(_) => scan.gap("scan_root_unreadable",&p),
                }
            }
            Err(_) => scan.gap("scan_root_unresolved",root),
        }
    }
    // Standalone clones can have worktrees outside the scanned roots as well.
    let discovered: Vec<_> = scan.checkouts.iter().cloned().collect();
    for p in discovered {
        if p != game && p.join(".git").exists() { scan.git_checkouts(&p); }
    }
    let registered: Vec<_> = scan.registered.iter().cloned().collect();
    scan.checkouts.extend(registered);
    let checkouts: Vec<_> = scan.checkouts.iter().cloned().collect();
    for p in &checkouts { scan.checkout(p,&cache); }
    scan.external(evidence,time);
    match open_use::names(&cache) {
        Ok(probe) => {
            if !probe.complete { scan.gap("local_open_use_probe_incomplete",&cache); }
            for raw in probe.paths {
                let without_deleted=raw.strip_suffix(" (deleted)").unwrap_or(&raw);
                let lexical=Path::new(without_deleted);
                let canonical=lexical.canonicalize().unwrap_or_else(|_|lexical.to_path_buf());
                let p=canonical.as_path();
                if let Ok(rel)=p.strip_prefix(&cache) {
                    if let Some(id)=rel.components().next().and_then(|v|v.as_os_str().to_str()) {
                        if is_pin(id){scan.reference(id,"local_open_use",p);}
                        else if id=="setup.lock"||id.starts_with('.') {scan.setup_active=true;}
                        else if id!="repository.git" && !id.ends_with(".index") && !id.ends_with(".lfs"){
                            scan.gap("unresolved_open_cache_path",p);
                        }
                    } else { scan.gap("open_cache_root",p); }
                } else { scan.gap("unresolved_open_cache_path",&cache); }
            }
        },
        Err(_) => scan.gap("local_open_use_probe_incomplete",&cache),
    }
    // Rerun cold-lock and staging observations after the consumer pass.
    match setup_unlocked(&cache) {
        Ok(false)=>scan.setup_active=true,
        Ok(true)=>(),
        Err(_)=>scan.gap("setup_lock_recheck_unresolved",&cache.join("setup.lock")),
    }
    let mut current_pins=BTreeSet::new();
    match fs::read_dir(&cache) {
        Ok(entries)=>for e in entries {
            match e {
                Ok(e)=>{
                    let name=e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        let p=e.path();if !scan.partials.contains(&p){scan.partials.push(p);}
                    } else if is_pin(&name){current_pins.insert(name);}
                    else if name.strip_suffix(".index").is_some_and(is_pin) || name.strip_suffix(".lfs").is_some_and(is_pin){setup_sidecars.insert(name);}
                    else if !["repository.git","setup.lock"].contains(&name.as_str()){scan.gap("unknown_cache_entry_recheck",&e.path());}
                }
                Err(_)=>scan.gap("cache_recheck_incomplete",&cache)
            }
        },
        Err(_)=>scan.gap("cache_recheck_incomplete",&cache)
    }
    if current_pins!=pins {
        scan.gap("cache_version_set_changed",&cache);
        pins.extend(current_pins);
    }
    let orphan_sidecars:Vec<_>=setup_sidecars.iter().filter(|n|!pins.contains(n.split('.').next().unwrap_or(""))).cloned().collect();
    if let Some(edit) = std::env::var_os("WORLDAI_ASSET_EDIT") {
        let path = PathBuf::from(edit);
        match git(&path,&["rev-parse","HEAD"]).and_then(|v|String::from_utf8(v).ok())
            .and_then(|s|parse_pin(&s).map(str::to_owned)) {
            Some(pin) => scan.reference(&pin,"active_edit_override",&path),
            None => scan.gap("edit_override_unresolved",&path),
        }
    }
    if let Some(common) = git(&game,&["rev-parse","--path-format=absolute","--git-common-dir"])
        .and_then(|v|String::from_utf8(v).ok()).map(|s|PathBuf::from(s.trim_end_matches('\n')))
    {
        if common.join("worldai-assets").canonicalize().ok().as_ref() != Some(&cache) {
            scan.gap("cache_is_not_game_common_store",&cache);
        }
    }
    // Canonical path + containing identity bind the selected input source while
    // permitting normal atomic evidence/hold file replacement at that path.
    let input_identity=|path:&Path|->Option<Value>{
        let real=path.canonicalize().ok()?;
        let parent=fs::metadata(real.parent()?).ok()?;
        Some(json!({"path":real,"parent_device":parent.dev(),"parent_inode":parent.ino()}))
    };
    scanned.sort();scanned.dedup();
    let root_identity:Vec<_>=scanned.iter().filter_map(|p|fs::metadata(p).ok().map(|m|json!({"path":p,"device":m.dev(),"inode":m.ino()}))).collect();
    let game_identity=fs::metadata(&game).ok().map(|m|json!({"path":game,"device":m.dev(),"inode":m.ino()}));
    let evidence_identity=input_identity(evidence);let holds_identity=input_identity(holds);
    if root_identity.len()!=scanned.len()||game_identity.is_none()||evidence_identity.is_none()||holds_identity.is_none(){scan.gap("scan_identity_unresolved",&cache);}
    let coverage=json!({"roots":root_identity,"game":game_identity,"evidence":evidence_identity,"holds":holds_identity});
    let held = hold_paths(&mut scan,holds);
    pins.extend(scan.refs.keys().cloned());
    let mut versions = Vec::new();
    let mut version_incomplete = false;
    let mut unique_snapshot_allocated=0u64;
    let mut shared_seen=BTreeSet::new();
    for pin in pins {
        let path = cache.join(&pin);
        let metadata = fs::symlink_metadata(&path);
        let exists = metadata.is_ok();
        if metadata.as_ref().err().is_some_and(|e|e.kind()!=io::ErrorKind::NotFound) { version_incomplete=true; }
        let mut reasons = BTreeSet::new();
        let refs = scan.refs.get(&pin).cloned().unwrap_or_default();
        if !refs.is_empty() { reasons.insert("referenced"); }
        if held.iter().any(|p|path.starts_with(p) || p.starts_with(&path)) { reasons.insert("keep"); }
        if scan.setup_active || !scan.partials.is_empty() { reasons.insert("setup_in_progress_or_partial"); }
        if !scan.unresolved.is_empty() { reasons.insert("incomplete_scan"); }
        if !exists { reasons.insert("version_missing"); }
        if exists && !sealed(&path,&pin) { reasons.insert("unsealed_version"); }
        if exists && [".index",".lfs"].iter().any(|suffix| !fs::symlink_metadata(cache.join(format!("{pin}{suffix}"))).is_ok_and(|m|m.is_file()&&!m.file_type().is_symlink())) {
            reasons.insert("missing_setup_sidecar");
        }
        let facts = if metadata.as_ref().is_ok_and(|m|m.is_dir() && !m.file_type().is_symlink()) {
            inventory::measure(&path).ok()
        } else { None };
        if exists && facts.as_ref().map_or(true,|f|f.incomplete || f.unsafe_entries) { reasons.insert("incomplete_version"); version_incomplete = true; }
        if let Some(f)=&facts {
            if f.writable_entries {reasons.insert("writable_version_entry");}
            unique_snapshot_allocated=unique_snapshot_allocated.saturating_add(f.allocated.saturating_sub(f.shared_hardlink_bytes));
            for (id,bytes) in &f.shared_hardlink_inodes {
                if shared_seen.insert(*id){unique_snapshot_allocated=unique_snapshot_allocated.saturating_add(*bytes);}
            }
        }
        let age = facts.as_ref().and_then(|f|f.newest_data).and_then(|m|u64::try_from(m).ok())
            .and_then(|m|time.checked_sub(m));
        if exists && age.map_or(true,|a|a < AGE_FLOOR) { reasons.insert("younger_than_four_hours_or_unknown"); }
        if facts.as_ref().is_some_and(|f|f.shared_hardlinks) { reasons.insert("shared_hardlinks"); }
        // APFS clone extents are not exposed by st_nlink/st_blocks; do not infer exclusive allocation.
        if cfg!(target_os="macos") { reasons.insert("shared_extent_measurement_unavailable"); }
        let identity = metadata.ok().map(|m|snapshot_identity(&m,facts.as_ref()));
        versions.push(json!({
            "pin":pin,"path":path,"exists":exists,"references":refs,
            "decision":if reasons.is_empty() {"candidate_needs_recovery"} else {"hold"}, "reasons":reasons,
            "age_seconds":age,"identity":identity,
            "apparent_bytes":facts.as_ref().map(|f|f.apparent),
            "allocated_bytes_including_shared":facts.as_ref().map(|f|f.allocated),
            "observed_shared_hardlink_bytes":facts.as_ref().map(|f|f.shared_hardlink_bytes),
            "live_release_allowed":false
        }));
    }
    Ok(json!({
        "schema":"asset-cache-report/v1","cache":cache,"checked_at_unix_seconds":time,"os":std::env::consts::OS,
        "incomplete":!scan.unresolved.is_empty() || version_incomplete,"unresolved":scan.unresolved,
        "scan_roots":scanned,"coverage":coverage,"registered_worktrees":scan.registered,"discovered_checkouts":checkouts,
        "setup_active":scan.setup_active,"partials":scan.partials.iter().map(|p|p.to_string_lossy()).collect::<Vec<_>>(),"orphan_setup_sidecars":orphan_sidecars,"versions":versions,
        "snapshots_allocated_bytes_hardlinks_deduped":unique_snapshot_allocated,
        "allocation_note":"Per-version allocation includes shared blocks; never sum as reclaimable. APFS cloned extents are unmeasured.",
        "external_note":"External CI/rollback/open evidence is supplied by the operator; no live release authority follows.",
        "protected_store":true,"live_release_allowed":false
    }))
}

pub(super) fn report(args: Vec<OsString>) -> Result<(),String> {
    if args.len() < 5 { return Err("asset-cache-report CACHE GAME EVIDENCE HOLDS SCAN_ROOT ...".into()); }
    let paths: Vec<PathBuf> = args.into_iter().map(PathBuf::from).collect();
    let value = make_report(&paths[0],&paths[1],&paths[2],&paths[3],&paths[4..],now())?;
    println!("{}",serde_json::to_string_pretty(&value).map_err(|e|e.to_string())?);
    if value["incomplete"] == true { Err("consumer scan incomplete; see unresolved rows".into()) } else { Ok(()) }
}

pub(super) fn restore_check(args: Vec<OsString>) -> Result<(),String> { restore::run(args) }


/// Re-evaluate a candidate against a fresh report and proof from the same exact
/// source. This returns a fixture decision only; it is not an actuator or a
/// permission to remove data. Existing protected-store policy is unchanged.
fn fixture_decision(previous:&Value,fresh:&Value,proof:&Value,pin:&str)->&'static str{
    if !is_pin(pin) || previous["schema"]!="asset-cache-report/v1"
        || fresh["schema"]!="asset-cache-report/v1" || previous["cache"]!=fresh["cache"]
        || previous["incomplete"]!=false || fresh["incomplete"]!=false {return "hold_incomplete";}
    if previous["coverage"].is_null() || previous["coverage"]!=fresh["coverage"] {return "hold_coverage_changed";}
    let Some(before)=previous["versions"].as_array().and_then(|v|v.iter().find(|r|r["pin"]==pin))
        else{return "hold_no_prior_identity";};
    let after=fresh["versions"].as_array().and_then(|v|v.iter().find(|r|r["pin"]==pin));
    if after.is_none() {
        return if before["exists"]==true {"already_absent"}else{"hold_no_prior_identity"};
    }
    let after=after.unwrap();
    if before["exists"]!=true || after["exists"]!=true {return "hold_missing_or_referenced";}
    if before["decision"]!="candidate_needs_recovery" || after["decision"]!="candidate_needs_recovery"{
        return "hold_consumer_age_shared_or_setup";
    }
    if before["identity"].is_null() || before["identity"]!=after["identity"]{
        return "hold_identity_changed";
    }
    if proof["schema"]!="asset-cache-restore-proof/v1" || proof["verified"]!=true
        || proof["pin"]!=pin || proof["source"]!=after["path"] || proof["source_identity"]!=after["identity"]
        || proof["files"].as_array().map_or(true,|v|v.is_empty()){
        return "hold_recovery_unverified";
    }
    "restored_fixture_candidate"
}

/// Explicit read-only decision recheck plus a fresh restore into a caller's
/// separate empty directory. No live archival command is introduced.
pub(super) fn recheck(args:Vec<OsString>)->Result<(),String>{
    if args.len()<9{
        return Err("asset-cache-recheck CACHE GAME EVIDENCE HOLDS PRIOR_REPORT PIN PRIVATE_GIT_DIR EMPTY_DEST SCAN_ROOT ...".into());
    }
    let paths:Vec<PathBuf>=args.into_iter().map(PathBuf::from).collect();
    let pin=paths[5].to_str().ok_or("invalid pin")?;
    let prior:Value=serde_json::from_slice(&read_small(&paths[4]).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
    // Check absence before attempting reconstruction, so repeat reviews are idempotent.
    // Absence is not an archival receipt; this command never performs an archive.
    let first=make_report(&paths[0],&paths[1],&paths[2],&paths[3],&paths[8..],now())?;
    let initial=fixture_decision(&prior,&first,&Value::Null,pin);
    if initial!="hold_recovery_unverified" {
        println!("{}",json!({"fixture_decision":initial,"fresh_report":first,"archive_receipt_verified":false,"live_release_allowed":false}));
        return if initial=="already_absent" {Ok(())} else {Err("candidate recheck held".into())};
    }
    let proof=restore::verify(&paths[0],pin,&paths[6],&paths[7],None)?;
    let fresh=make_report(&paths[0],&paths[1],&paths[2],&paths[3],&paths[8..],now())?;
    let result=fixture_decision(&prior,&fresh,&proof,pin);
    println!("{}",serde_json::to_string_pretty(&json!({"fixture_decision":result,
        "fresh_report":fresh,"restore_proof":proof,"archive_receipt_verified":false,"live_release_allowed":false})).map_err(|e|e.to_string())?);
    if result=="restored_fixture_candidate" || result=="already_absent" {Ok(())}
    else {Err("candidate recheck held".into())}
}

#[cfg(test)]
mod tests;
