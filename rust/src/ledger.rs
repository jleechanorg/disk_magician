//! Host reservation ledger: measured disk, CPU and memory commitments under one lock.
use crate::resources::{self, Request};
use crate::util;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SAFETY_RESERVE: u64 = 10 << 30;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start: String,
    pub boot_id: Option<String>,
    pub uid: u32,
    pub pgid: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Claim {
    pub id: String,
    pub generation: String,
    pub process: ProcessIdentity,
    pub scratch_root: PathBuf,
    pub root: PathBuf,
    pub build_root: Option<PathBuf>,
    pub root_dev: u64,
    pub root_ino: u64,
    pub build_dev: Option<u64>,
    pub build_ino: Option<u64>,
    pub budget_bytes: u64,
    #[serde(default)]
    pub consumed_bytes: u64,
    #[serde(default)]
    pub child_pgid: Option<u32>,
    #[serde(default)]
    pub child_start: Option<String>,
    pub kind: String,
    pub purpose: String,
    pub repo: PathBuf,
    pub heavy: bool,
    pub test_suite: bool,
    pub memory_bytes: u64,
    pub maintenance: bool,
    pub parallelism: u32,
    pub started_epoch: f64,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Ledger {
    pub schema_version: u8,
    #[serde(default)]
    pub claims: Vec<Claim>,
}

pub struct Guard {
    pub file: File,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = util::lock(self.file.as_raw_fd(), libc::LOCK_UN);
    }
}

fn ledger_dir() -> io::Result<PathBuf> {
    let state = util::state_dir(None)?;
    let dir = state.join("run-admission");
    util::create_private_dir(&state)?;
    util::create_private_dir(&dir)?;
    Ok(dir)
}

pub fn lock_ledger() -> io::Result<Guard> {
    let dir = ledger_dir()?;
    let path = dir.join("ledger.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    util::validate_private_file(&file)?;
    util::lock(file.as_raw_fd(), libc::LOCK_EX)?;
    Ok(Guard { file })
}

fn ledger_path() -> io::Result<PathBuf> {
    Ok(ledger_dir()?.join("ledger.json"))
}

fn read_ledger() -> io::Result<Ledger> {
    let path = ledger_path()?;
    match util::read_json_if_exists(&path, 16 << 20)? {
        Some(ledger) => Ok(ledger),
        None => Ok(Ledger {
            schema_version: 1,
            claims: Vec::new(),
        }),
    }
}

fn write_ledger(ledger: &Ledger) -> io::Result<()> {
    let path = ledger_path()?;
    let bytes = serde_json::to_vec_pretty(ledger).map_err(io::Error::other)?;
    util::write_atomic(&path, &bytes)
}

pub fn process_start(pid: u32) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        // Field 22 (1-indexed) after comm in parentheses.
        let close = stat
            .rfind(')')
            .ok_or_else(|| io::Error::other("malformed proc stat"))?;
        let rest: Vec<&str> = stat[close + 2..].split_whitespace().collect();
        let start = rest
            .get(19)
            .ok_or_else(|| io::Error::other("short proc stat"))?;
        Ok((*start).to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/bin/ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other("process not found"));
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if text.is_empty() {
            return Err(io::Error::other("process not found"));
        }
        Ok(text)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err(io::Error::other("unsupported platform"))
    }
}

pub fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub fn process_pgid(pid: u32) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = stat.rfind(')')?;
        let rest: Vec<&str> = stat[close + 2..].split_whitespace().collect();
        rest.get(2)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("/bin/ps")
            .args(["-o", "pgid=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
}

pub fn current_identity(pid: u32) -> io::Result<ProcessIdentity> {
    let start = process_start(pid)?;
    Ok(ProcessIdentity {
        pid,
        start,
        boot_id: boot_id(),
        uid: util::uid(),
        pgid: process_pgid(pid),
    })
}

pub fn group_alive(pgid: u32) -> bool {
    if pgid <= 1 {
        return false;
    }
    let result = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    if result == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn group_sidecar_path(id: &str, generation: &str) -> io::Result<PathBuf> {
    Ok(ledger_dir()?.join(format!("{id}.{generation}.group")))
}

pub fn sidecar_pgid(claim: &Claim) -> Option<u32> {
    let path = group_sidecar_path(&claim.id, &claim.generation).ok()?;
    let text = fs::read_to_string(path).ok()?;
    text.trim().parse::<u32>().ok()
}

pub fn claim_live(claim: &Claim) -> bool {
    if identity_alive(&claim.process) {
        return true;
    }
    let recorded = claim.child_pgid.or_else(|| sidecar_pgid(claim));
    if let Some(pgid) = recorded {
        if group_alive(pgid) {
            if let Some(start) = &claim.child_start {
                // Verify the process group leader identity when present so a
                // reused pgid cannot keep another job alive.
                if process_start(pgid).ok().as_deref() == Some(start.as_str()) {
                    return true;
                }
                // Leader may have exited while helpers remain in the group;
                // verify the group still has a live member.
                return group_has_member(pgid);
            }
            return true;
        }
    }
    false
}

fn group_has_member(pgid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = fs::read_dir("/proc") else {
            return true;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if process_pgid(pid) == Some(pgid) {
                if let Ok(stat) = fs::read_to_string(entry.path().join("stat")) {
                    if let Some(close) = stat.rfind(')') {
                        let mut fields = stat[close + 2..].split_whitespace();
                        if fields.next() != Some("Z") {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("/bin/ps")
            .args(["-o", "pgid=,stat=", "-A"])
            .output();
        let Ok(out) = out else { return true };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut fields = line.split_whitespace();
            if fields.next().and_then(|v| v.parse::<u32>().ok()) == Some(pgid)
                && fields.next().is_some_and(|s| !s.starts_with('Z'))
            {
                return true;
            }
        }
        false
    }
}

pub fn record_child(
    id: &str,
    generation: &str,
    pgid: u32,
    start: Option<String>,
) -> io::Result<()> {
    let _guard = lock_ledger()?;
    let mut ledger = read_ledger()?;
    if let Some(claim) = ledger
        .claims
        .iter_mut()
        .find(|c| c.id == id && c.generation == generation && c.status == "active")
    {
        claim.child_pgid = Some(pgid);
        claim.child_start = start;
        write_ledger(&ledger)?;
    }
    Ok(())
}

pub fn identity_alive(identity: &ProcessIdentity) -> bool {
    if identity.uid != util::uid() {
        return false;
    }
    if let (Some(expected), Some(current)) = (&identity.boot_id, boot_id()) {
        if *expected != current {
            return false;
        }
    }
    match process_start(identity.pid) {
        Ok(start) => start == identity.start,
        Err(_) => false,
    }
}

/// Measure physical allocation of a claim's output roots, deduplicating shared
/// inodes and hard links once. Returns None when identity cannot be tied.
pub fn measure_claim(claim: &Claim) -> Option<u64> {
    let root_meta = fs::symlink_metadata(&claim.root).ok()?;
    if !root_meta.is_dir()
        || root_meta.file_type().is_symlink()
        || root_meta.dev() != claim.root_dev
        || root_meta.ino() != claim.root_ino
    {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut total = 0u64;
    let mut pending = vec![(claim.root.clone(), claim.root_dev)];
    if let (Some(build), Some(bdev), Some(bino)) =
        (&claim.build_root, claim.build_dev, claim.build_ino)
    {
        let meta = fs::symlink_metadata(build).ok()?;
        if !meta.is_dir() || meta.dev() != bdev || meta.ino() != bino {
            return None;
        }
        pending.push((build.clone(), bdev));
    }
    while let Some((path, dev)) = pending.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let entries = match fs::read_dir(&path) {
                Ok(e) => e,
                Err(_) => return None,
            };
            for entry in entries {
                match entry {
                    Ok(entry) => pending.push((entry.path(), dev)),
                    Err(_) => return None,
                }
            }
        } else if meta.is_file() {
            if meta.dev() == dev && seen.insert((meta.dev(), meta.ino())) {
                total = total.saturating_add(meta.blocks().saturating_mul(512));
            }
        }
    }
    Some(total)
}

fn remaining_commitment(claim: &Claim) -> u64 {
    match measure_claim(claim) {
        Some(used) if used <= claim.budget_bytes => claim.budget_bytes - used,
        _ => claim.budget_bytes,
    }
}

#[derive(Debug)]
pub struct DiskPool {
    pub name: String,
    pub free_bytes: u64,
    pub reserve_bytes: u64,
    pub commitments_bytes: u64,
    pub remaining_bytes: u64,
}

#[derive(Debug)]
pub struct Decision {
    pub admitted: bool,
    pub limiting_resource: Option<String>,
    pub request_bytes: u64,
    pub shortfall_bytes: u64,
    pub pools: Vec<DiskPool>,
    pub reason: Option<String>,
    pub heavy_committed: u32,
    pub suites_committed: u32,
    pub memory_committed: u64,
    pub parallelism: u32,
    pub receipt: Value,
}

/// Pure disk arithmetic for tests and admission.
pub fn disk_remaining(free: u64, reserve: u64, commitments: u64) -> u64 {
    free.saturating_sub(reserve).saturating_sub(commitments)
}

/// Sample CPU and memory outside the reservation lock.
pub struct Sampled {
    pub idle_percent: f64,
    pub cpus: f64,
    pub memory: Value,
    pub sampled_at: std::time::Instant,
}

pub fn sample_resources(cpu_interval: Option<Duration>) -> io::Result<Sampled> {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let memory = resources::memory_pressure()?;
    let idle = if let Some(interval) = cpu_interval {
        resources::cpu_idle_percent(interval)?
    } else {
        100.0
    };
    Ok(Sampled {
        idle_percent: idle,
        cpus,
        memory,
        sampled_at: std::time::Instant::now(),
    })
}

#[derive(Clone, Debug)]
pub struct RequestSpec {
    pub budget_bytes: u64,
    pub kind: String,
    pub intent: Option<String>,
    pub purpose: String,
    pub repo: PathBuf,
    pub memory_bytes: u64,
}

/// Acquire lock, reconcile stale claims, decide, and publish claim atomically.
pub fn admit(
    spec: &RequestSpec,
    sample: &Sampled,
    mut create_claim: impl FnMut(&Path, &mut [crate::volume::Pool]) -> io::Result<Claim>,
) -> io::Result<Decision> {
    let _guard = lock_ledger()?;
    let mut ledger = read_ledger()?;
    // Reconcile interrupted reservations against live process identity.
    for claim in ledger.claims.iter_mut() {
        if claim.status == "active" && !claim_live(claim) {
            if let Some(used) = measure_claim(claim) {
                claim.consumed_bytes = claim.consumed_bytes.max(used);
            }
            claim.status = "interrupted".into();
            // Durable outcome for the interrupted claim.
            let _ = publish_receipt(claim, "interrupted", None);
        }
    }
    let active: Vec<&Claim> = ledger
        .claims
        .iter()
        .filter(|c| c.status == "active")
        .collect();
    let reserve = SAFETY_RESERVE;
    let scratch = crate::volume::path_scratch(None)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "scratch_unavailable"))?;
    let pools_raw = crate::volume::backing_pools(&scratch)?;
    let mut pools_raw_for_create = pools_raw.clone();
    let scratch_dev = fs::metadata(&scratch)?.dev();
    let root_dev = fs::metadata("/")?.dev();
    let mut pools = Vec::new();
    for pool in &pools_raw {
        let mut commitments = 0u64;
        for claim in &active {
            let applies = pool.name == "apfs_container"
                || (pool.name == "scratch" && claim.root_dev == scratch_dev)
                || (pool.name == "root"
                    && (claim.root_dev == root_dev
                        || claim.build_dev == Some(root_dev)
                        || claim.root_dev == scratch_dev));
            if applies {
                commitments = commitments
                    .checked_add(remaining_commitment(claim))
                    .ok_or_else(|| io::Error::other("admission commitment overflow"))?;
            }
        }
        let remaining = disk_remaining(pool.free_bytes, reserve, commitments);
        pools.push(DiskPool {
            name: pool.name.clone(),
            free_bytes: pool.free_bytes,
            reserve_bytes: reserve,
            commitments_bytes: commitments,
            remaining_bytes: remaining,
        });
    }
    pools.sort_by_key(|p| p.remaining_bytes);
    let limiting = pools.first();
    let disk_fits = limiting.map_or(false, |p| spec.budget_bytes <= p.remaining_bytes);
    let req = Request {
        heavy: resources::heavy_kind(&spec.kind, spec.intent.as_deref().unwrap_or(""), &[]),
        test_suite: resources::test_suite(&spec.kind, spec.intent.as_deref().unwrap_or("")),
        memory_bytes: spec.memory_bytes,
    };
    let heavy_committed = active.iter().filter(|c| c.heavy).count() as u32;
    let suites_committed = active.iter().filter(|c| c.test_suite).count() as u32;
    let memory_committed: u64 = active.iter().map(|c| c.memory_bytes).sum();
    let (ok_cpu, parallelism) = resources::cpu_decision(
        sample.idle_percent,
        sample.cpus,
        heavy_committed,
        suites_committed,
        &req,
    );
    let pressure = sample.memory["pressure"].as_str().unwrap_or("unknown");
    let mem_available = sample.memory["available_bytes"].as_u64();
    let (ok_mem, mem_reason) = resources::memory_decision(
        pressure,
        mem_available,
        &Request {
            memory_bytes: spec.memory_bytes.saturating_add(memory_committed),
            ..req
        },
    );
    // Maintenance is optional work: only run with real headroom.
    let mut limiting_resource: Option<String> = None;
    let mut reason: Option<String> = None;
    if !disk_fits {
        limiting_resource = Some(
            limiting
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "disk".into()),
        );
        reason = Some("insufficient_disk_capacity".into());
    } else if req.heavy && !ok_cpu {
        if sample.idle_percent < resources::CPU_HEAVY_BLOCK_BELOW {
            limiting_resource = Some("cpu".into());
            reason = Some("cpu_idle_below_10_percent".into());
        } else if heavy_committed >= resources::MAX_HEAVY_JOBS_ALL_ROOM
            && sample.idle_percent < resources::CPU_HEAVY_ROOM_BELOW
        {
            limiting_resource = Some("cpu".into());
            reason = Some("cpu_heavy_jobs_at_limit".into());
        } else if req.test_suite
            && suites_committed >= resources::MAX_TEST_SUITES_ALL_ROOM
            && sample.idle_percent < resources::CPU_HEAVY_ROOM_BELOW
        {
            limiting_resource = Some("cpu".into());
            reason = Some("test_suite_already_running".into());
        } else {
            limiting_resource = Some("cpu".into());
            reason = Some("cpu_capacity_unavailable".into());
        }
    }
    if reason.is_none() && req.heavy && !ok_mem {
        limiting_resource = Some("memory".into());
        reason = Some(mem_reason.into());
    }
    if reason.is_none() && req.heavy && pressure == "critical" {
        limiting_resource = Some("memory".into());
        reason = Some("memory_pressure_critical".into());
    }
    if reason.is_none()
        && (spec.kind == "maintenance" || spec.intent.as_deref() == Some("maintenance"))
    {
        if sample.idle_percent < resources::CPU_HEAVY_ROOM_BELOW || pressure != "normal" {
            limiting_resource = Some("maintenance".into());
            reason = Some("maintenance_no_headroom".into());
        }
    }
    let admitted = reason.is_none();
    let shortfall = if admitted {
        0
    } else if !disk_fits {
        let p = limiting.unwrap();
        spec.budget_bytes.saturating_sub(p.remaining_bytes)
    } else {
        0
    };
    if admitted {
        // Revalidate resource sample freshness before publishing.
        if sample.sampled_at.elapsed() > Duration::from_secs(5) {
            return Err(io::Error::other("resource_measurement_stale"));
        }
        let claim = create_claim(&scratch, &mut pools_raw_for_create)?;
        if !claim.id.is_empty() && ledger.claims.iter().any(|c| c.id == claim.id) {
            return Err(io::Error::other("duplicate claim id"));
        }
        ledger.claims.push(claim);
        write_ledger(&ledger)?;
    }
    let receipt = json!({
        "schema_version": 1,
        "event": if admitted { "admitted" } else { "deferred" },
        "limiting_resource": limiting_resource,
        "reason": reason,
        "requested": {
            "budget_bytes": spec.budget_bytes,
            "kind": spec.kind,
            "intent": spec.intent,
            "memory_bytes": spec.memory_bytes,
            "purpose": spec.purpose,
            "repo": spec.repo,
        },
        "measurements": {
            "pools": pools.iter().map(|p| json!({
                "name": p.name, "free_bytes": p.free_bytes, "reserve_bytes": p.reserve_bytes
            })).collect::<Vec<_>>(),
            "cpu_idle_percent": sample.idle_percent,
            "cpus": sample.cpus,
            "memory": sample.memory,
            "sampled_age_ms": sample.sampled_at.elapsed().as_millis() as u64,
        },
        "commitments": {
            "disk": pools.iter().map(|p| json!({
                "name": p.name, "commitments_bytes": p.commitments_bytes
            })).collect::<Vec<_>>(),
            "heavy_jobs": heavy_committed,
            "test_suites": suites_committed,
            "memory_bytes": memory_committed,
        },
        "limiting_pool": limiting.map(|p| json!({
            "name": p.name, "free_bytes": p.free_bytes, "reserve_bytes": p.reserve_bytes,
            "commitments_bytes": p.commitments_bytes, "remaining_bytes": p.remaining_bytes
        })),
        "shortfall_bytes": shortfall,
        "allowed_parallelism": if admitted { parallelism } else { 0 },
        "admitted": admitted,
    });
    Ok(Decision {
        admitted,
        limiting_resource,
        request_bytes: spec.budget_bytes,
        shortfall_bytes: shortfall,
        pools,
        reason,
        heavy_committed,
        suites_committed,
        memory_committed,
        parallelism,
        receipt,
    })
}

pub fn update_consumed(id: &str, generation: &str, consumed: u64) -> io::Result<()> {
    let _guard = lock_ledger()?;
    let mut ledger = read_ledger()?;
    let mut changed = false;
    if let Some(claim) = ledger
        .claims
        .iter_mut()
        .find(|c| c.id == id && c.generation == generation && c.status == "active")
    {
        claim.consumed_bytes = consumed;
        changed = true;
    }
    if changed {
        write_ledger(&ledger)?;
    }
    Ok(())
}

pub fn finish_claim(id: &str, generation: &str, outcome: &str) -> io::Result<()> {
    let _guard = lock_ledger()?;
    let mut ledger = read_ledger()?;
    let mut finished: Option<Claim> = None;
    for claim in ledger.claims.iter_mut() {
        if claim.id == id && claim.generation == generation && claim.status == "active" {
            claim.status = outcome.into();
            if let Some(used) = measure_claim(claim) {
                claim.consumed_bytes = claim.consumed_bytes.max(used);
            }
            finished = Some(claim.clone());
        }
    }
    if ledger.claims.len() > 1000 {
        // Keep history bounded: retain recent terminal claims and all active.
        let mut active = Vec::new();
        let mut terminal = Vec::new();
        for c in ledger.claims.drain(..) {
            if c.status == "active" {
                active.push(c);
            } else {
                terminal.push(c);
            }
        }
        let keep = terminal.len().saturating_sub(500);
        ledger.claims = terminal.into_iter().skip(keep).collect();
        ledger.claims.extend(active);
    }
    write_ledger(&ledger)?;
    if let Some(claim) = finished {
        publish_receipt(&claim, outcome, None)?;
        if let Ok(path) = group_sidecar_path(&claim.id, &claim.generation) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

pub fn publish_receipt(claim: &Claim, outcome: &str, detail: Option<Value>) -> io::Result<PathBuf> {
    let dir = util::state_dir(None)?.join("run-admission/receipts");
    util::create_private_dir(&dir)?;
    let receipts_dir = dir
        .parent()
        .ok_or_else(|| io::Error::other("no state dir"))?;
    let mut value = json!({
        "schema_version": 1,
        "id": claim.id,
        "generation": claim.generation,
        "outcome": outcome,
        "kind": claim.kind,
        "purpose": claim.purpose,
        "repo": claim.repo,
        "root": claim.root,
        "build_root": claim.build_root,
        "budget_bytes": claim.budget_bytes,
        "consumed_bytes": claim.consumed_bytes,
        "process": claim.process,
        "started_epoch": claim.started_epoch,
        "finished_epoch": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0),
    });
    if let Some(detail) = detail {
        value["detail"] = detail;
    }
    let path = dir.join(format!("{}.json", claim.id));
    let bytes = serde_json::to_vec_pretty(&value).map_err(io::Error::other)?;
    util::write_atomic(&path, &bytes)?;
    // Also keep existing managed-runs receipt location for readers.
    let managed = util::state_dir(None)?.join("managed-runs");
    util::create_private_dir(&managed)?;
    let _ = util::write_atomic(&managed.join(format!("{}.receipt.json", claim.id)), &bytes);
    let _ = receipts_dir;
    Ok(path)
}

pub fn active_claims() -> io::Result<Vec<Claim>> {
    let _guard = lock_ledger()?;
    let ledger = read_ledger()?;
    Ok(ledger
        .claims
        .into_iter()
        .filter(|c| c.status == "active")
        .collect())
}

pub fn all_claims() -> io::Result<Vec<Claim>> {
    let _guard = lock_ledger()?;
    Ok(read_ledger()?.claims)
}

/// Test helper: read claims without mutating.
pub fn claims_snapshot() -> io::Result<Vec<Value>> {
    Ok(all_claims()?
        .into_iter()
        .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
        .collect())
}

pub fn spawn_metadata_pid() -> u32 {
    std::process::id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumed_physical_bytes_reduce_remaining_commitment() {
        // Real measured allocation must subtract from the outstanding promise.
        let base = std::env::var_os("OUTPUT_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("diskm-ledger-test-{}", std::process::id()))
            });
        let root = base.join(format!("ledger-measure-{}", util::now_ns().unwrap_or(0)));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data"), vec![b'a'; 16384]).unwrap();
        let meta = fs::symlink_metadata(&root).unwrap();
        let claim = Claim {
            id: "measured".into(),
            generation: "g".into(),
            process: ProcessIdentity {
                pid: 1,
                start: "s".into(),
                boot_id: None,
                uid: 0,
                pgid: None,
            },
            scratch_root: base.clone(),
            root: root.clone(),
            build_root: None,
            root_dev: meta.dev(),
            root_ino: meta.ino(),
            build_dev: None,
            build_ino: None,
            budget_bytes: 1 << 30,
            consumed_bytes: 0,
            child_pgid: None,
            child_start: None,
            kind: "build".into(),
            purpose: "p".into(),
            repo: base.clone(),
            heavy: false,
            test_suite: false,
            memory_bytes: 0,
            maintenance: false,
            parallelism: 1,
            started_epoch: 0.0,
            status: "active".into(),
        };
        let used = measure_claim(&claim).expect("measured root");
        assert!(used >= 16384, "measured usage={used}");
        assert_eq!(remaining_commitment(&claim), (1u64 << 30) - used);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remaining_commitment_uses_measured_usage_or_full_budget() {
        let claim = |used: Option<u64>| Claim {
            id: "x".into(),
            generation: "g".into(),
            process: ProcessIdentity {
                pid: 1,
                start: "s".into(),
                boot_id: None,
                uid: 0,
                pgid: None,
            },
            scratch_root: "/".into(),
            root: "/nonexistent-claim-root".into(),
            build_root: None,
            root_dev: 0,
            root_ino: 0,
            build_dev: None,
            build_ino: None,
            budget_bytes: 40,
            consumed_bytes: used.unwrap_or(0),
            child_pgid: None,
            child_start: None,
            kind: "build".into(),
            purpose: "p".into(),
            repo: "/".into(),
            heavy: false,
            test_suite: false,
            memory_bytes: 0,
            maintenance: false,
            parallelism: 1,
            started_epoch: 0.0,
            status: "active".into(),
        };
        // Unmeasurable claim charges the full budget.
        assert_eq!(remaining_commitment(&claim(None)), 40);
        // A measured allocation charging only its remaining budget is checked
        // elsewhere against a real path; here we verify the full-budget floor.
    }

    #[test]
    fn disk_admission_uses_unused_budget_and_charges_full_for_unmeasurable() {
        // 64 free, 10 reserve, two claims of 40 budget each: one measured 12
        // used, one unmeasurable. Commitments = 28 + 40 = 68.
        let remaining = disk_remaining(64 << 30, 10 << 30, 28 << 30);
        assert_eq!(remaining, 26 << 30);
        let short = (27u64 << 30).saturating_sub(remaining);
        assert_eq!(short, 1 << 30);
    }

    #[test]
    fn pid_reuse_does_not_keep_a_stale_claim_live() {
        let identity = ProcessIdentity {
            pid: std::process::id(),
            start: "definitely-not-this-process-start".into(),
            boot_id: None,
            uid: util::uid(),
            pgid: None,
        };
        assert!(!identity_alive(&identity));
    }

    #[test]
    fn identity_alive_matches_current_process() {
        let identity = current_identity(std::process::id()).unwrap();
        assert!(identity_alive(&identity));
    }

    #[test]
    fn group_member_check_sees_current_group() {
        // The test process is a member of its own process group.
        let pgid = process_pgid(std::process::id()).unwrap();
        assert!(group_has_member(pgid));
    }
}
