//! Parallel top-down frontier scanner producing `ledger/topdown-5g.json`.

use crate::{job_receipt, preview, scan, status};
use scan::ScanGapKind::{self, Deadline, Metadata, ReadDirectory};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, Metadata as FsMeta};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Mutex, OnceLock};
use std::{
    io,
    time::{Duration, Instant, SystemTime},
};

const MIB: u64 = 1024 * 1024;
const T: u64 = scan::ITEMIZATION_THRESHOLD_BYTES;
pub struct Options {
    pub root: Option<PathBuf>,
    pub min_mb: u64,
    pub deadline: Duration,
    pub output: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
}
type Hl = Mutex<HashSet<(u64, u64)>>;
type Gap = (String, ScanGapKind, String);
type Rows = Vec<Value>;
type Acc = (
    Rows,
    Rows,
    Rows,
    Vec<Gap>,
    u64,
    u64,
    BTreeSet<String>,
    Vec<Value>,
);
const READ_DIR_WORKERS: usize = 4;
use crate::time_windows::READ_DIR_BUDGET;
type ReadDirJob = Box<dyn FnOnce() + Send>;
static READ_DIR_QUEUE: OnceLock<mpsc::SyncSender<ReadDirJob>> = OnceLock::new();

fn read_dir_queue() -> &'static mpsc::SyncSender<ReadDirJob> {
    READ_DIR_QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<ReadDirJob>(64);
        let receiver = std::sync::Arc::new(Mutex::new(rx));
        for index in 0..READ_DIR_WORKERS {
            let receiver = receiver.clone();
            let _ = std::thread::Builder::new()
                .name(format!("diskm-frontier-read-dir-{index}"))
                .spawn(move || loop {
                    let job = match receiver.lock() {
                        Ok(rx) => rx.recv(),
                        Err(_) => return,
                    };
                    match job {
                        Ok(job) => job(),
                        Err(_) => return,
                    }
                });
        }
        tx
    })
}

fn bounded_call<T: Send + 'static>(
    end: Option<Instant>,
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let limit = Instant::now() + READ_DIR_BUDGET;
    let deadline = end.map_or(limit, |end| end.min(limit));
    let (tx, rx) = mpsc::sync_channel(1);
    read_dir_queue()
        .try_send(Box::new(move || {
            if Instant::now() < deadline {
                let _ = tx.send(operation());
            }
        }))
        .map_err(|_| io::Error::other("read_dir queue unavailable"))?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

#[cfg(test)]
#[path = "../tests/support/frontier_bounded.rs"]
mod bounded_read_tests;

fn pstr(p: &Path) -> String {
    scan::path_parts_for_report(p).0
}
fn exp(end: Option<Instant>) -> bool {
    end.is_none_or(|e| Instant::now() >= e)
}
fn pgap(acc: &mut Acc, p: &Path, k: ScanGapKind, m: &str) {
    acc.3.push((pstr(p), k, m.into()));
}
fn leaf(p: &Path, alloc: u64, app: u64, kind: &str) -> Value {
    json!({"path": pstr(p), "measured_kb": alloc / 1024, "apparent_bytes": app, "kind": kind})
}
pub(crate) fn temp_pack_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    ["tmp_pack_", "tmp_idx_", "tmp_rev_"]
        .iter()
        .any(|pfx| name.starts_with(pfx))
}
fn orphan_temp_pack(p: &Path) -> bool {
    let Some(name) = p.file_name() else {
        return false;
    };
    let temp = temp_pack_name(name);
    temp && p
        .parent()
        .and_then(|pack| pack.file_name())
        .is_some_and(|d| d == "pack")
        && p.parent()
            .and_then(|pack| pack.parent())
            .and_then(|o| o.file_name())
            .is_some_and(|d| d == "objects")
}

fn add_file(p: &Path, m: &FsMeta, hl: &Hl, b: &mut Vec<Value>, o: &mut Vec<Value>) -> (u64, u64) {
    let (fa, mut fl) = (m.len(), scan::allocated_bytes(m));
    let kind = if m.is_symlink() { "symlink" } else { "file" };
    if m.nlink() > 1 && !hl.lock().unwrap().insert((m.dev(), m.ino())) {
        fl = 0;
    }
    if fa >= T || fl >= T {
        o.push(leaf(p, fl, fa, kind));
    } else if fl >= MIB {
        b.push(leaf(p, fl, fa, kind));
    }
    (fa, fl)
}
fn opt<T>(r: io::Result<T>, acc: &mut Acc, p: &Path, k: ScanGapKind, m: &str) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            pgap(acc, p, k, m);
            None
        }
    }
}
fn fail_dir(acc: &mut Acc, p: &Path, k: ScanGapKind, m: &str, root: bool) -> (u64, u64) {
    pgap(acc, p, k, m);
    acc.4 += u64::from(root);
    acc.5 += u64::from(root);
    (0, 0)
}
fn walk(
    dir: &Path,
    metadata: &FsMeta,
    cfg: (usize, u64, Option<Instant>),
    hl: &Hl,
    acc: &mut Acc,
) -> (u64, u64) {
    let (depth, min_b, end) = cfg;
    let root = depth == 0;
    if exp(end) {
        return fail_dir(acc, dir, Deadline, "deadline exceeded", root);
    }
    let path = dir.to_path_buf();
    let entries = match bounded_call(end, move || Ok(fs::read_dir(path)?.collect::<Vec<_>>())) {
        Ok(entries) => entries,
        Err(e) if !root && e.kind() == io::ErrorKind::NotFound => return (0, 0),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            return fail_dir(acc, dir, Deadline, "deadline exceeded", root)
        }
        Err(_) => return fail_dir(acc, dir, ReadDirectory, "read_dir failed", root),
    };
    let g0 = acc.3.len();
    let (mut app, mut alloc) = (metadata.len(), scan::allocated_bytes(metadata));
    let (mut sub_b, mut dirs) = (vec![], vec![]);
    for (i, entry) in entries.into_iter().enumerate() {
        if i & 63 == 63 && exp(end) {
            pgap(acc, dir, Deadline, "deadline exceeded");
            break;
        }
        let Some(e) = opt(entry, acc, dir, ReadDirectory, "entry failed") else {
            continue;
        };
        let p = e.path();
        let Some(m) = opt(fs::symlink_metadata(&p), acc, &p, Metadata, "lstat failed") else {
            continue;
        };
        if m.dev() != metadata.dev() {
            acc.6.insert(pstr(&p));
        } else if m.is_dir() {
            dirs.push((p, m));
        } else {
            acc.4 += u64::from(root);
            let dst = if root { &mut acc.1 } else { &mut sub_b };
            let (fa, fl) = add_file(&p, &m, hl, dst, &mut acc.2);
            if orphan_temp_pack(&p) {
                acc.7.push(json!({"path": pstr(&p), "allocated_bytes": fl, "apparent_bytes": fa, "read_only": true, "kind": "git-temp-pack"}));
            }
            app += fa;
            alloc += fl;
        }
    }
    if root || (depth < 3 && dirs.len() > 1) {
        if root {
            let errs = (acc.3.len() - g0) as u64;
            acc.4 += dirs.len() as u64 + errs;
            acc.5 += errs;
        }
        for (ca, cl, c) in crate::scan::parallel(&dirs, (!root).then_some(4), |(path, metadata)| {
            let mut c = Acc::default();
            let (ca, cl) = walk(path, metadata, (depth + 1, min_b, end), hl, &mut c);
            (ca, cl, c)
        }) {
            acc.5 += u64::from(root && !c.3.is_empty());
            app += ca;
            alloc += cl;
            acc.0.extend(c.0);
            (if root { &mut acc.1 } else { &mut sub_b }).extend(c.1);
            acc.2.extend(c.2);
            acc.3.extend(c.3);
            acc.6.extend(c.6);
            acc.7.extend(c.7);
        }
    } else {
        for (sub, metadata) in dirs {
            let saved = std::mem::take(&mut acc.1);
            let (ca, cl) = walk(&sub, &metadata, (depth + 1, min_b, end), hl, acc);
            app += ca;
            alloc += cl;
            sub_b.extend(std::mem::replace(&mut acc.1, saved));
        }
    }
    if alloc >= min_b {
        acc.0.push(json!({"path": pstr(dir), "size_mb": alloc / MIB, "measured_kb": alloc / 1024, "allocated_bytes": alloc, "apparent_bytes": app}));
    }
    if app >= T || alloc >= T {
        acc.1.extend(sub_b);
    } else if !root && (alloc > 0 || app > 0) {
        acc.1.push(leaf(dir, alloc, app, "dir"));
    }
    (app, alloc)
}
pub fn run(options: &Options) -> io::Result<(Value, bool)> {
    let end = Instant::now().checked_add(options.deadline);
    let cwd = std::env::current_dir()?;
    let data = Path::new("/System/Volumes/Data");
    let mut root = cwd.join(options.root.as_deref().unwrap_or(Path::new("/")));
    if cfg!(target_os = "macos") && data.is_dir() && root == Path::new("/") {
        root = data.into();
    }
    let metadata = fs::symlink_metadata(&root)?;
    if !metadata.is_dir() {
        return Err(io::Error::other("frontier root must be a directory"));
    }
    let cap = status::status(&root, None)?.capacity;
    let host_out = Command::new("hostname").output()?.stdout;
    let host = std::str::from_utf8(&host_out)
        .map_err(io::Error::other)?
        .trim();
    if host.is_empty() {
        return Err(io::Error::other("cannot identify host"));
    }
    let captured_at = job_receipt::timestamp(SystemTime::now())?;
    let mut acc = Acc::default();
    let total_b = walk(
        &root,
        &metadata,
        (0, options.min_mb.saturating_mul(MIB), end),
        &Mutex::new(HashSet::new()),
        &mut acc,
    )
    .1;
    for (l, k) in [
        (&mut acc.0, "size_mb"),
        (&mut acc.1, "measured_kb"),
        (&mut acc.2, "measured_kb"),
    ] {
        l.sort_by(|a, b| {
            b[k].as_u64()
                .cmp(&a[k].as_u64())
                .then_with(|| a["path"].as_str().cmp(&b["path"].as_str()))
        });
    }
    let complete = acc.3.is_empty();
    let mode = if complete { "complete" } else { "partial" };
    let fda = if acc.3.iter().any(|g| g.1 != Deadline) {
        "partial"
    } else {
        "granted"
    };
    let unfinished: BTreeSet<String> = acc.3.iter().map(|g| g.0.clone()).collect();
    let gaps: Vec<_> = acc
        .3
        .into_iter()
        .map(|(p, k, m)| json!({"path": p, "kind": k, "message": m}))
        .collect();
    let (disk_used_kb, measured_total_kb) = (cap.used_bytes / 1024, total_b / 1024);
    let sum = |v: &[Value]| -> u64 { v.iter().filter_map(|x| x["measured_kb"].as_u64()).sum() };
    let (db_kb, ov_kb) = (sum(&acc.1), sum(&acc.2));
    let res_raw = i128::from(disk_used_kb) - i128::from(measured_total_kb);
    let gib = |b| b as f64 / 1_073_741_824.0;
    let report = json!({
        "schema_version": 2, "mode": mode, "canonical": complete, "publication_kind": mode, "captured_at": captured_at, "root": pstr(&root), "hostname": host,
        "scope": { "root": pstr(&root), "hostname": host, "mounted_at": cap.mounted_at, "filesystem": cap.filesystem },
        "min_mb": options.min_mb, "disk_total_kb": cap.total_bytes / 1024, "disk_used_kb": disk_used_kb, "disk_free_kb": cap.available_bytes / 1024,
        "disk_total_gb": gib(cap.total_bytes), "disk_used_gb": gib(cap.used_bytes), "disk_free_gb": gib(cap.available_bytes),
        "measured_total_kb": measured_total_kb, "entries": acc.0, "granularity_buckets": acc.1, "oversize_indivisible_files": acc.2,
        "opaque_intrinsic_gates": [], "frontier_unfinished": unfinished, "unfinished": unfinished, "gaps": gaps, "excluded_mounts": acc.6,
        "orphan_git_temp_packs": acc.7, "orphan_git_temp_pack_bytes": acc.7.iter().filter_map(|e| e["allocated_bytes"].as_u64()).sum::<u64>(),
        "coverage_envelope": { "complete": complete, "fda_preflight_status": fda, "fda_user_preflight_status": fda, "reachable_top_level_roots": acc.4, "measured_top_level_roots": acc.4.saturating_sub(acc.5), "unfinished_top_level_roots": acc.5 },
        "accounting_equation": { "data_used_kb": disk_used_kb, "displayed_buckets_kb": db_kb, "oversize_indivisible_files_kb": ov_kb, "sub_granularity_tail_kb": measured_total_kb.saturating_sub(db_kb + ov_kb), "purgeable_kb": 0, "residual_kb": res_raw.max(0) as u64, "clone_shared_kb": res_raw.min(0) as i64, "display_ledger_valid": true, "displayed_balanced": true },
    });
    let wjson = |p: PathBuf, v: &Value| {
        fs::create_dir_all(p.parent().unwrap())?;
        preview::write_checkpoint(&p, v)
    };
    if let Some(out) = &options.output {
        wjson(cwd.join(out), &report)?;
    } else if let Some(sd) = &options.state_dir {
        let dir = cwd.join(sd).join("ledger");
        wjson(cwd.join(sd).join(crate::history::LEDGER_PATH), &report)?;
        wjson(
            dir.join("topdown-5g.status.json"),
            &json!({"status": if complete { "published" } else { "partial" }, "reason": if complete { Value::Null } else { json!("incomplete_frontier_scan") }, "captured_at": captured_at, "mode": mode, "coverage_envelope": &report["coverage_envelope"]}),
        )?;
    }
    Ok((report, complete))
}
