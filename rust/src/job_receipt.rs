//! Append-only native terminal receipts. Each run owns one immutable file.

use serde_json::{json, Value};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
#[path = "../tests/unit/history_compression.rs"]
mod history_compression_tests;

pub fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(io::Error::other(
            "JSON input must be a bounded regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("JSON input exceeds the size limit"));
    }
    Ok(bytes)
}

pub fn read_json_if_exists<T: serde::de::DeserializeOwned>(
    path: &Path,
    limit: u64,
) -> io::Result<Option<T>> {
    let bytes = match read_bounded(path, limit) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
}

pub fn state_dir(override_path: Option<&Path>) -> io::Result<PathBuf> {
    let root = override_path
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("DISK_MAGICIAN_STATE_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".disk_magician_state"))
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is unavailable"))?;
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state directory must be absolute",
        ));
    }
    Ok(root)
}

pub fn timestamp(value: SystemTime) -> io::Result<String> {
    let seconds = value
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    let seconds = libc::time_t::try_from(seconds).map_err(io::Error::other)?;
    let mut utc = std::mem::MaybeUninit::<libc::tm>::uninit();
    if unsafe { libc::gmtime_r(&seconds, utc.as_mut_ptr()) }.is_null() {
        return Err(io::Error::other("cannot represent receipt timestamp"));
    }
    let utc = unsafe { utc.assume_init() };
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        utc.tm_year + 1900,
        utc.tm_mon + 1,
        utc.tm_mday,
        utc.tm_hour,
        utc.tm_min,
        utc.tm_sec
    ))
}

pub enum Completion<'a> {
    Success,
    Partial(&'a str),
    Error(&'a str),
}

/// Publish a terminal receipt through create-once publication and directory
/// fsync. Concurrent runs never rewrite one another's records or take an
/// application lock. Unknown byte counts stay JSON null.
pub fn publish_terminal(
    state: &Path,
    job: &str,
    started: SystemTime,
    completion: Completion<'_>,
    precondition: Value,
    postcondition: Value,
    publication: Value,
) -> io::Result<Value> {
    if !job
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid job name",
        ));
    }
    let (outcome, reason) = match completion {
        Completion::Success => ("success", None),
        Completion::Partial(reason) => ("partial", Some(reason)),
        Completion::Error(reason) => ("error", Some(reason)),
    };
    let ended = SystemTime::now();
    let run_id = format!(
        "{:x}-{}-{:x}",
        started
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos(),
        std::process::id(),
        ended
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos()
    );
    let started_at = timestamp(started)?;
    let ended_at = timestamp(ended)?;
    let document = json!({
        "schema_version": 1,
        "id": run_id,
        "run_id": run_id,
        "job": job,
        "trigger": std::env::var("DISK_MAGICIAN_TRIGGER").unwrap_or_else(|_| "native".into()),
        "identity": {
            "kind": "native_rust",
            "source_sha": std::env::var("DISKM_SOURCE_SHA").ok(),
            "revision": std::env::var("DISKM_SOURCE_SHA").ok()
        },
        "outcome": outcome,
        "reason": reason,
        "times": {
            "started_at": started_at,
            "ended_at": ended_at,
            "duration_seconds": ended.duration_since(started).map_err(io::Error::other)?.as_secs_f64()
        },
        "safety": {"status":"not_applicable","reason":null,"delegated":false},
        "candidates": {"count":null,"bytes":null},
        "precondition": precondition,
        "postcondition": postcondition,
        "publication": publication,
        "lock": {"held":false,"acquired":false}
    });
    let directory = state.join("receipts").join(job);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    if !fs::symlink_metadata(&directory)?.is_dir() {
        return Err(io::Error::other(
            "receipt directory is not a real directory",
        ));
    }
    let path = directory.join(format!("{run_id}.json"));
    let mut bytes = serde_json::to_vec(&document).map_err(io::Error::other)?;
    bytes.push(b'\n');
    create_once(&path, &bytes)?;
    Ok(document)
}

pub(crate) fn create_once(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let temp = path.with_extension(format!("tmp-{}-{}", std::process::id(), nonce));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::hard_link(&temp, path));
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    fs::remove_file(temp)?;
    File::open(
        path.parent()
            .ok_or_else(|| io::Error::other("record has no parent"))?,
    )?
    .sync_all()
}

// Jeffrey, Dec 30: convert closed records losslessly. Never rotate the ledger.
pub(crate) fn compress_history(state: &Path, end: std::time::Instant) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let floor =
        std::time::Duration::from_secs(u64::from(crate::time_windows::CONTENT_FLOOR_HOURS) * 3600);
    let mut saved = 0;
    let mut records = Vec::new();
    let receipts = state.join("receipts/scratch_sweep");
    let sweeps = state.join("sweeps");
    for root in [&receipts, &sweeps] {
        if !root.try_exists()? || root.canonicalize()? != *root {
            continue;
        }
        if crate::scratch_file_transaction::open_paths_any_until(&[root], end)? {
            continue;
        }
        for entry in fs::read_dir(root)? {
            if std::time::Instant::now() >= end {
                return Ok(saved);
            }
            let p = entry?.path();
            if root == &receipts {
                if p.file_stem().and_then(|v| v.to_str()).is_some_and(|s| {
                    s.split('-').count() == 3
                        && s.split('-').all(|part| {
                            !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                }) && p.extension().is_some_and(|v| v == "json")
                    && fs::symlink_metadata(&p)?.is_file()
                {
                    records.push((fs::metadata(&p)?.modified()?, p));
                }
            } else if fs::symlink_metadata(&p)?.is_dir() {
                // Never infer completion from age or change a resume pointer.
                let manifest = p.join("manifest.json");
                let terminal = read_bounded(&manifest, 1024 * 1024)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|j| matches!(j["outcome"].as_str(), Some("success" | "error")));
                if terminal && !p.join("resume.json").try_exists()? {
                    records.push((fs::metadata(&manifest)?.modified()?, manifest));
                }
            }
        }
        records.sort_unstable();
        if root == &receipts {
            records.pop();
        }
        for (mtime, path) in records.drain(..) {
            if std::time::Instant::now() >= end {
                return Ok(saved);
            }
            if mtime.elapsed().unwrap_or_default() < floor {
                continue;
            }
            let m = fs::symlink_metadata(&path)?;
            if m.blocks() <= 8 || m.uid() != unsafe { libc::geteuid() } || m.nlink() != 1 {
                continue;
            }
            saved += compress_record(
                state,
                &path,
                &crate::scratch_target::deletion_log_path()?,
                end,
            )?;
        }
    }
    Ok(saved)
}

fn compress_record(
    state: &Path,
    path: &Path,
    log: &Path,
    end: std::time::Instant,
) -> io::Result<u64> {
    use crate::scratch_file_transaction::{capture_file, capture_stream, FileIdentity};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    let remaining = || end.saturating_duration_since(std::time::Instant::now());
    let output = path.with_extension("json.gz");
    let check = |p: &Path| -> io::Result<_> {
        let m = fs::symlink_metadata(p)?;
        if !m.is_file()
            || m.nlink() != 1
            || m.uid() != unsafe { libc::geteuid() }
            || p.canonicalize()? != p
        {
            return Err(io::Error::other("unsafe history record"));
        }
        Ok((FileIdentity::read(&m), m.blocks()))
    };
    let (original, blocks) = check(path)?;
    let protected = || -> io::Result<bool> {
        let holds = crate::scratch_expired::read_hold_entries(&state.join("evidence-holds.json"))?;
        Ok(holds.keys().any(|p| {
            crate::scratch_expired::held_under(path, p)
                || crate::scratch_expired::held_under(&output, p)
        }))
    };
    if protected()? {
        return Ok(0);
    }
    let mut source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if FileIdentity::read(&source.metadata()?) != original {
        return Ok(0);
    }
    let mut digest = Sha256::new();
    io::copy(&mut source, &mut digest)?;
    let expected = format!("{:x}", digest.finalize());
    if !output.try_exists()? {
        use std::io::Seek;
        source.rewind()?;
        let (status, bytes, _) = capture_file(
            Command::new("/usr/bin/gzip").args(["-nc", "-1"]),
            source,
            remaining(),
        )?;
        if !status.success() {
            return Err(io::Error::other("gzip failed"));
        }
        if (bytes.len() as u64).div_ceil(4096) * 8 >= blocks {
            return Ok(0);
        }
        create_once(&output, &bytes)?;
    }
    let (copy, after) = check(&output)?;
    let Ok((status, hash, _)) = capture_stream(
        Command::new("/usr/bin/gzip").arg("-dc").arg(&output),
        None,
        remaining(),
        Some(original.size),
    ) else {
        return Ok(0);
    };
    if !status.success() || hash != expected.as_bytes() || after >= blocks {
        return Ok(0);
    }
    let _lock = crate::evidence_holds::UpdateLock::acquire_before(state, Some(end))?;
    if protected()? {
        return Ok(0);
    }
    let mut audit = Some((
        log.to_owned(),
        format!(
            "{}\tdiskm-history\tcompress\t{}\t{}\t{expected}\n",
            timestamp(SystemTime::now())?,
            (blocks - after) / 2,
            path.display()
        ),
    ));
    crate::scratch_target::flush_audit(&mut audit, false)?;
    if check(path)?.0 != original || check(&output)?.0 != copy {
        return Err(io::Error::other("history changed during compression"));
    }
    fs::remove_file(path)?;
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok((blocks - after) * 512)
}
