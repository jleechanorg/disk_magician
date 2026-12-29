//! Observational attribution only. No paths or arguments leave the probe.
use crate::{
    evidence_holds::UpdateLock, job_receipt, preview, scratch_file_transaction::run_capture,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    process::Command,
};

type Files<'a> = BTreeMap<(u64, u64), Option<(u32, &'a Path)>>;
type Snapshot = BTreeMap<String, (u32, String, String, u64)>;

fn opened(data: &[u8]) -> Files<'_> {
    let mut files = Files::new();
    let mut pid = None;
    let (mut writable, mut regular, mut device, mut inode) = (false, false, None, None);
    // lsof terminates fields with NUL and records with an extra newline.
    for field in data.split(|b| *b == 0) {
        let field = field.strip_prefix(b"\n").unwrap_or(field);
        let Some((&tag, value)) = field.split_first() else {
            continue;
        };
        let text = || std::str::from_utf8(value).unwrap_or_default();
        match tag {
            b'p' => pid = text().parse().ok(),
            b'f' => (writable, regular, device, inode) = (false, false, None, None),
            b'a' => writable = matches!(value, b"w" | b"u"),
            b't' => regular = value == b"REG",
            b'D' => device = u64::from_str_radix(text().trim_start_matches("0x"), 16).ok(),
            b'i' => inode = text().parse().ok(),
            b'n' if writable && regular => {
                if let (Some(p), Some(d), Some(i)) = (pid, device, inode) {
                    let path = Path::new(std::ffi::OsStr::from_bytes(value));
                    files
                        .entry((d, i))
                        .and_modify(|v| {
                            if v.is_some_and(|(owner, _)| owner != p) {
                                *v = None;
                            }
                        })
                        .or_insert(Some((p, path)));
                }
            }
            _ => {}
        }
    }
    files
}

fn growth(old: &Snapshot, now: &Snapshot) -> Vec<Value> {
    let mut sums = BTreeMap::new();
    for (key, (pid, name, start, bytes)) in now {
        let Some((owner, command, birth, before)) = old.get(key) else {
            continue;
        };
        if pid == owner && name == command && start == birth && bytes > before {
            if let Some((dev, _)) = key.split_once(':') {
                *sums.entry((dev, pid, name)).or_insert(0u64) += bytes - before;
            }
        }
    }
    let mut rows: Vec<_> = sums
        .into_iter()
        .map(|((dev, pid, name), bytes)| json!({"device":dev,"pid":pid,"name":name,"bytes":bytes}))
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r["bytes"].as_u64()));
    rows
}

fn changed_owners(old: &Snapshot, new: &Snapshot) -> BTreeSet<u64> {
    old.keys()
        .chain(new.keys())
        .filter_map(|k| {
            if let (Some(a), Some(b)) = (old.get(k), new.get(k)) {
                if a.0 == b.0 && a.1 == b.1 && a.2 == b.2 {
                    return None;
                }
            }
            k.split_once(':')?.0.parse().ok()
        })
        .collect()
}

fn probe(tool: &str, args: &[&str]) -> io::Result<Vec<u8>> {
    let (status, out, _) = run_capture(
        Command::new(tool)
            .args(args)
            .env("LC_ALL", "C")
            .env("TZ", "UTC"),
        None,
        crate::time_windows::WRITER_SAMPLE_INTERVAL,
    )?;
    if !status.success() {
        return Err(io::Error::other("writer probe incomplete"));
    }
    Ok(out)
}

pub fn sample(state: &Path, pools: &Value, manual: bool) -> io::Result<Value> {
    let name = if manual {
        "writers-manual"
    } else {
        "writers-timer"
    };
    let Some(_lock) = UpdateLock::try_named(state, &format!("{name}.lock"))? else {
        return Err(io::Error::other("writer observation busy"));
    };
    let path = state.join(format!("{name}.json"));
    let old: Option<(u64, Snapshot)> = job_receipt::read_json_if_exists(&path, 64 << 20)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let uid = unsafe { libc::geteuid() }.to_string();
    let ps = probe("/bin/ps", &["-axo", "pid=,uid=,lstart=,comm="])?;
    let mut owners = BTreeMap::new();
    for line in String::from_utf8_lossy(&ps).lines() {
        let mut words = line.split_whitespace();
        let Some(pid) = words.next().and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        if words.next() != Some(uid.as_str()) {
            continue;
        }
        let start = words.by_ref().take(5).collect::<Vec<_>>().join(" ");
        let cmd = words.collect::<Vec<_>>().join(" ");
        if let Some(name) = Path::new(&cmd).file_name() {
            owners.insert(pid, (start, name.to_string_lossy().into_owned()));
        }
    }
    let data = probe("lsof", &["-nP", "-a", "-u", &uid, "-F0pfatDin"])?;
    let pools = pools
        .as_array()
        .ok_or_else(|| io::Error::other("unknown volumes"))?;
    let runs = pools
        .iter()
        .find(|p| p["scratch"] == true)
        .and_then(|p| p["path"].as_str())
        .map(|p| Path::new(p).join("runs"));
    let mut rows = Snapshot::new();
    let mut unknown = 0;
    let mut uncertain = BTreeSet::new();
    for ((dev, ino), owner) in opened(&data) {
        if !pools.iter().any(|p| p["device"].as_u64() == Some(dev)) {
            continue;
        }
        let Some((pid, file)) = owner else {
            uncertain.insert(dev);
            unknown += 1;
            continue;
        };
        if runs.as_ref().is_some_and(|r| file.starts_with(r)) {
            continue;
        }
        let Some((start, name)) = owners.get(&pid) else {
            uncertain.insert(dev);
            unknown += 1;
            continue;
        };
        let Ok(m) = fs::symlink_metadata(file) else {
            uncertain.insert(dev);
            unknown += 1;
            continue;
        };
        if !m.is_file() || m.nlink() != 1 || (m.dev(), m.ino()) != (dev, ino) {
            uncertain.insert(dev);
            unknown += 1;
            continue;
        }
        rows.insert(
            format!("{dev}:{ino}"),
            (
                pid,
                name.clone(),
                start.clone(),
                m.blocks().saturating_mul(512),
            ),
        );
    }
    let old = old.filter(|(at, _)| {
        *at <= now && now - at <= 2 * crate::time_windows::SCRATCH_PRESSURE_INTERVAL.as_secs()
    });
    if let Some((_, v)) = &old {
        uncertain.extend(changed_owners(v, &rows));
    }
    let writers = old
        .as_ref()
        .map(|(_, v)| growth(v, &rows))
        .unwrap_or_default();
    preview::write_checkpoint(&path, &(now, &rows))?;
    Ok(
        json!({"writers":writers,"observed_files":rows.len(),"unknown_files":unknown,"uncertain_devices":uncertain,"baseline":old.is_none(),"incomplete":pools.is_empty()}),
    )
}

#[cfg(test)]
#[path = "../tests/unit/writers.rs"]
mod tests;
