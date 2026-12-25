//! Immutable private GCS copies. Local removal is restricted to explicit receipt archives.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
};

fn require(ok: bool, why: &str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(why.to_owned()))
    }
}

fn cloud(args: &[&str]) -> io::Result<Value> {
    let out = Command::new("gcloud")
        .args(["storage", "--quiet"])
        .args(args)
        .arg("--format=json")
        .env(
            "CLOUDSDK_STORAGE_PARALLEL_COMPOSITE_UPLOAD_ENABLED",
            "false",
        )
        .env("CLOUDSDK_CORE_DISABLE_PROMPTS", "1")
        .output()?;
    require(out.status.success(), "GCS operation failed")?;
    if out.stdout.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&out.stdout).map_err(io::Error::other)
}

fn private(bucket: &str) -> io::Result<()> {
    require(
        bucket.strip_prefix("gs://").is_some_and(|n| {
            n.len() >= 3
                && n.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
        }),
        "expected gs://bucket",
    )?;
    let b = cloud(&["buckets", "describe", bucket])?;
    require(
        b["public_access_prevention"] == "enforced" && b["uniform_bucket_level_access"] == true,
        "bucket requires enforced public access prevention and uniform access",
    )
}

fn signature(p: &Path) -> io::Result<(u64, u64, u64, i64, i64, i64, i64)> {
    let m = p.symlink_metadata()?;
    require(
        p.is_absolute()
            && p.canonicalize()? == p
            && m.is_file()
            && m.nlink() == 1
            && m.uid() == unsafe { libc::geteuid() }
            && m.len() > 0,
        "expected an owned nonempty regular file without links",
    )?;
    Ok((
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}

fn append(p: &Path, line: &str) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(p)?;
    writeln!(f, "{line}")?;
    f.sync_data()
}

fn copy(p: &Path, bucket: &str, key: &str, existing: bool) -> io::Result<Value> {
    let id = signature(p)?;
    let path = p
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF8 path"))?;
    require(
        !path.contains(['*', '?', '[', ']', '#', '\t', '\n', '\r']),
        "unsafe cloud path",
    )?;
    private(bucket)?;
    let hash = cloud(&["hash", path])?;
    let local = &hash[0];
    let uri = format!("{bucket}/{key}");
    if !existing {
        // Never replace an existing recovery object. A retry must still match its checksum.
        let _ = cloud(&["cp", "--if-generation-match=0", path, &uri]);
    }
    let remote = cloud(&["objects", "describe", &uri])?;
    require(
        remote["size"] == id.2
            && remote["generation"]
                .as_str()
                .is_some_and(|g| g.parse::<u64>().is_ok_and(|n| n > 0))
            && local["crc32c_hash"].as_str().is_some_and(|v| v.len() == 8)
            && local["crc32c_hash"] == remote["crc32c_hash"]
            && (remote["md5_hash"].is_null() || remote["md5_hash"] == local["md5_hash"])
            && remote["time_deleted"].is_null()
            && remote["custom_time"].is_null()
            && signature(p)? == id,
        "object generation, identity or checksum mismatch",
    )?;
    let receipt = json!({"path":p,"uri":uri,"generation":remote["generation"],"size":id.2,"crc32c":remote["crc32c_hash"],"md5":local["md5_hash"]});
    let state = crate::job_receipt::state_dir(None)?.join("offload");
    fs::create_dir_all(&state)?;
    append(&state.join("verified.jsonl"), &receipt.to_string())?;
    Ok(receipt)
}

/// Back up one verified Git pack. Retain it independently of disposable cache expiry.
pub(crate) fn backup(path: &Path, bucket: &str) -> io::Result<Value> {
    let mut digest = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut digest)?;
    copy(
        path,
        bucket,
        &format!("recovery/git/{:x}", digest.finalize()),
        false,
    )
}

pub fn home() -> io::Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.parent().is_some())
        .ok_or_else(|| io::Error::other("HOME missing"))
}
pub fn archive(
    path: &Path,
    bucket: &str,
    existing: bool,
    clean: bool,
    disposable: bool,
) -> io::Result<Value> {
    let root = home()?.join(".disk_magician_state/receipts");
    let rel = path
        .strip_prefix(&root)
        .map_err(io::Error::other)?
        .to_str()
        .ok_or_else(|| io::Error::other("invalid path"))?;
    require(
        rel.split('/').count() >= 2
            && rel.split('/').all(|s| {
                !s.is_empty()
                    && !s.starts_with('.')
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            && [".tar", ".tar.gz", ".tar.zst"]
                .iter()
                .any(|ext| rel.ends_with(ext)),
        "expected a receipt archive",
    )?;
    let id = signature(path)?;
    require(
        id.0 == root.metadata()?.dev()
            && !crate::scratch_file_transaction::open_paths_any(&[path])?,
        "busy or different mount",
    )?;
    let host = if cfg!(target_os = "linux") {
        "ubuntu"
    } else {
        "mac"
    };
    let prefix = if disposable { "disposable/" } else { "" };
    let mut receipt = copy(
        path,
        bucket,
        &format!("{prefix}{host}/receipts/{rel}"),
        existing,
    )?;
    if clean {
        let log = crate::scratch_target::deletion_log_path()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        require(
            !crate::scratch_file_transaction::open_paths_any(&[path])? && signature(path)? == id,
            "changed or in use",
        )?;
        let row = format!(
            "{}\t{}\t{}",
            id.2.div_ceil(1024),
            path.display(),
            receipt["generation"]
        );
        append(&log, &format!("{now}\tdiskm-offload\tintent\t{row}"))?;
        require(signature(path)? == id, "changed before removal")?;
        fs::remove_file(path)?;
        append(&log, &format!("{now}\tdiskm-offload\tremove\t{row}"))?;
    }
    receipt["removed"] = json!(clean);
    Ok(receipt)
}
