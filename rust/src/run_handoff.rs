//! Explicit, single-file publication of sanitized run evidence.

use crate::scratch_file_transaction::FileIdentity;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const BUCKET: &str = "wa-test-evidence";
const PREFIX: &str = "agent-evidence-7d";

fn default_retention_days() -> u32 {
    7
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

fn command_json(gcloud: &Path, args: &[&str]) -> io::Result<Value> {
    let output = Command::new(gcloud).args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "gcloud command failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    serde_json::from_slice(&output.stdout).map_err(io::Error::other)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrivateMedia {
    bucket: String,
    prefix: String,
    #[serde(default)]
    durable: bool,
    #[serde(default = "default_retention_days")]
    retention_days: u32,
    audience_sha256: String,
    pub reviewed: std::collections::BTreeMap<PathBuf, String>,
}

impl PrivateMedia {
    fn check_audience(&self, gcloud: &Path, end: std::time::Instant) -> io::Result<()> {
        use serde_json::Value;
        let call = |args: &[&str]| {
            let time = end.saturating_duration_since(std::time::Instant::now());
            if time.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "media deadline"));
            }
            let (status, out, _) = crate::scratch_file_transaction::capture_bytes(
                Command::new(gcloud).args(args),
                None,
                time,
            )?;
            if !status.success() {
                return Err(invalid("cannot verify private audience"));
            }
            serde_json::from_slice(&out).map_err(io::Error::other)
        };
        let bucket = format!("gs://{}", self.bucket);
        let project = call(&[
            "storage",
            "buckets",
            "describe",
            &bucket,
            "--raw",
            "--format=json(projectNumber)",
        ])?;
        let id = project["projectNumber"]
            .as_str()
            .ok_or_else(|| invalid("missing project number"))?;
        let parents = call(&["projects", "get-ancestors", id, "--format=json"])?;
        let folders = call(&[
            "storage",
            "managed-folders",
            "list",
            &bucket,
            "--format=json",
        ])?;
        if folders.as_array().is_none_or(|a| !a.is_empty()) {
            return Err(invalid("unverified managed folder grants"));
        }
        let mut policy = vec![call(&[
            "storage",
            "buckets",
            "get-iam-policy",
            &bucket,
            "--format=json(bindings)",
        ])?];
        let chain = parents
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| invalid("missing project hierarchy"))?;
        if chain[0]["type"] != "project" {
            return Err(invalid("invalid project hierarchy"));
        }
        for parent in chain {
            let id = parent["id"]
                .as_str()
                .ok_or_else(|| invalid("missing ancestor"))?;
            let args = match parent["type"].as_str() {
                Some("project") => {
                    vec!["projects", "get-iam-policy", id, "--format=json(bindings)"]
                }
                Some("folder") => vec![
                    "resource-manager",
                    "folders",
                    "get-iam-policy",
                    id,
                    "--format=json(bindings)",
                ],
                Some("organization") => vec![
                    "organizations",
                    "get-iam-policy",
                    id,
                    "--format=json(bindings)",
                ],
                _ => return Err(invalid("unknown ancestor")),
            };
            policy.push(call(&args)?);
        }
        if !policy.iter().all(|v| v["bindings"].is_array())
            || audience_hash(&bucket, &parents, &policy)? != self.audience_sha256
        {
            return Err(invalid("private audience changed or not reviewed"));
        }
        Ok(())
    }

    pub(crate) fn retention_days(&self) -> u32 {
        self.retention_days
    }

    pub(crate) fn upload(
        &self,
        root: &Path,
        relative: &Path,
        gcloud: &Path,
        end: std::time::Instant,
        expected: FileIdentity,
    ) -> io::Result<String> {
        self.upload_retention(root, relative, gcloud, end, expected, 7)
    }

    pub(crate) fn upload_retention(
        &self,
        root: &Path,
        relative: &Path,
        gcloud: &Path,
        end: std::time::Instant,
        expected: FileIdentity,
        required_days: u32,
    ) -> io::Result<String> {
        if self.durable
            || self.retention_days != required_days
            || !matches!(required_days, 7 | 60)
            || (required_days == 60 && self.bucket == BUCKET)
        {
            return Err(invalid(
                "private backup requires the exact retention class and destination",
            ));
        }
        use sha2::{Digest, Sha256};
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let valid = |s: &str| valid_slug(s) && s != "." && s != "..";
        if !valid(&self.bucket)
            || !self.prefix.split('/').all(valid)
            || relative
                .components()
                .any(|p| !matches!(p, Component::Normal(_)))
        {
            return Err(invalid("invalid private media target"));
        }
        let path = root.join(relative);
        if path.canonicalize()? != path {
            return Err(invalid("media path changed"));
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || FileIdentity::read(&meta) != expected {
            return Err(invalid("invalid media identity"));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(usize::try_from(meta.len()).map_err(io::Error::other)?)
            .map_err(io::Error::other)?;
        (&file).take(meta.len()).read_to_end(&mut bytes)?;
        if FileIdentity::read(&file.metadata()?) != expected {
            return Err(invalid("reviewed media changed during read"));
        }
        let digest = format!("{:x}", Sha256::digest(&bytes));
        if bytes.len() as u64 != meta.len() || self.reviewed.get(relative) != Some(&digest) {
            return Err(invalid("media differs from reviewed SHA-256"));
        }
        let call = |args: &[&str], input| {
            let time = end.saturating_duration_since(std::time::Instant::now());
            if time.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "media deadline"));
            }
            crate::scratch_file_transaction::capture_bytes(
                Command::new(gcloud).args(args),
                input,
                time,
            )
        };
        let bucket = format!("gs://{}", self.bucket);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let name = format!("{}/{digest}-{nonce}", self.prefix);
        let check_bucket = || -> io::Result<()> {
            let (status, out, _) = call(
                &["storage", "buckets", "describe", &bucket,
                 "--format=json(public_access_prevention,uniform_bucket_level_access,lifecycle_config)"],
                None,
            )?;
            let info: Value = serde_json::from_slice(&out)?;
            if !status.success()
                || info["public_access_prevention"] != "enforced"
                || info["uniform_bucket_level_access"] != true
                || !private_retention(&info, &name, self.durable, self.retention_days)
            {
                return Err(invalid("private bucket access or retention unverified"));
            }
            Ok(())
        };
        check_bucket()?;
        self.check_audience(gcloud, end)?;
        let object = format!("{bucket}/{name}");
        // A generation that predates this handoff could already be expiring.
        let (created, _, _) = call(
            &["storage", "cp", "--if-generation-match=0", "-", &object],
            Some(bytes),
        )?;
        if !created.success() {
            return Err(invalid("fresh upload not confirmed"));
        }
        let (status, out, _) = call(
            &[
                "storage",
                "objects",
                "describe",
                &object,
                "--format=json(generation,size)",
            ],
            None,
        )?;
        let obj: Value = serde_json::from_slice(&out)?;
        let number = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
        let generation = number(&obj["generation"])
            .filter(|g| *g > 0)
            .ok_or_else(|| invalid("invalid object generation"))?;
        if !status.success() || number(&obj["size"]) != Some(meta.len()) {
            return Err(invalid("object size mismatch"));
        }
        let pinned = format!("{object}#{generation}");
        let (status, out, _) = call(&["storage", "cat", &pinned], None)?;
        if !status.success() || format!("{:x}", Sha256::digest(&out)) != digest {
            return Err(invalid("private object readback mismatch"));
        }
        self.check_audience(gcloud, end)?;
        check_bucket()?;
        Ok(pinned)
    }
}

pub(crate) fn audience_hash(
    bucket: &str,
    parents: &Value,
    policies: &[Value],
) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(bucket, parents, policies))?)
    ))
}

#[cfg(test)]
#[path = "../tests/unit/private_offload.rs"]
mod private_offload_tests;

#[cfg(test)]
#[path = "../tests/unit/owner_gcs.rs"]
mod owner_gcs_tests;

// A filtered or overlapping Delete rule cannot prove the required retention.
fn private_retention(info: &Value, name: &str, durable: bool, retention_days: u32) -> bool {
    let config = &info["lifecycle_config"];
    if config.is_null() {
        return durable;
    }
    let Some(rules) = config["rule"].as_array() else {
        return false;
    };
    let mut covered = false;
    for rule in rules {
        if rule["action"]["type"] != "Delete" {
            continue;
        }
        let Some(c) = rule["condition"].as_object() else {
            return false;
        };
        if let Some(prefixes) = c.get("matchesPrefix") {
            let Some(prefixes) = prefixes.as_array() else {
                return false;
            };
            if prefixes.is_empty() || prefixes.iter().any(|p| !p.is_string()) {
                return false;
            }
            if !prefixes
                .iter()
                .any(|p| name.starts_with(p.as_str().unwrap()))
            {
                continue;
            }
        }
        if durable {
            let Some(prefixes) = c.get("matchesPrefix").and_then(Value::as_array) else {
                return false;
            };
            if c.keys().any(|key| key != "matchesPrefix")
                || prefixes.iter().any(|p| {
                    p.as_str()
                        .is_none_or(|p| name.starts_with(p) || p.starts_with(name))
                })
            {
                return false;
            }
            continue;
        }
        if c.get("age").and_then(Value::as_u64) != Some(u64::from(retention_days))
            || c.keys().any(|k| k != "age" && k != "matchesPrefix")
        {
            return false;
        }
        covered = true;
    }
    durable || covered
}

fn verify_lifecycle(gcloud: &Path) -> io::Result<()> {
    let bucket = format!("gs://{BUCKET}");
    let args = [
        "storage",
        "buckets",
        "describe",
        &bucket,
        "--format=json(lifecycle_config)",
    ];
    if !has_seven_day_delete_rule(&command_json(gcloud, &args)?) {
        return Err(io::Error::other(
            "required age-7 Delete rule does not cover evidence prefix",
        ));
    }
    Ok(())
}

fn has_seven_day_delete_rule(v: &Value) -> bool {
    seven_day_prefix(v, "agent-evidence-7d/")
}
fn seven_day_prefix(v: &Value, expected: &str) -> bool {
    v.pointer("/lifecycle_config/rule")
        .and_then(Value::as_array)
        .is_some_and(|rules| {
            rules.iter().any(|rule| {
                let action = rule.pointer("/action/type").and_then(Value::as_str);
                let condition = &rule["condition"];
                let age = condition["age"].as_u64();
                let prefix = condition["matchesPrefix"]
                    .as_array()
                    .is_some_and(|values| values.iter().any(|p| p.as_str() == Some(expected)));
                action == Some("Delete") && age == Some(7) && prefix
            })
        })
}

fn md5_base64(path: &Path) -> io::Result<String> {
    let output = Command::new("openssl")
        .args(["dgst", "-md5", "-binary"])
        .arg(path)
        .output()?;
    if !output.status.success() || output.stdout.len() != 16 {
        return Err(io::Error::other("could not calculate local MD5"));
    }
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = &output.stdout;
    let mut encoded = String::with_capacity(24);
    for chunk in b.chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((chunk.get(1).copied().unwrap_or(0) as u32) << 8)
            | chunk.get(2).copied().unwrap_or(0) as u32;
        encoded.push(TABLE[((n >> 18) & 63) as usize] as char);
        encoded.push(TABLE[((n >> 12) & 63) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    Ok(encoded)
}

/// Publish exactly one caller-selected sanitized file. The bucket lifecycle is
/// checked before upload and the uploaded generation is verified afterwards.
pub(crate) fn publish(root: &Path, repo: &str, id: &str, relative: &Path) -> io::Result<Value> {
    if !valid_slug(repo)
        || !valid_slug(id)
        || relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(invalid("invalid evidence path, repository, or run id"));
    }
    let root = root.canonicalize()?;
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(invalid("evidence must be one regular non-symlink file"));
    }
    let canonical = path.canonicalize()?;
    if canonical != path
        || !canonical.starts_with(&root)
        || std::os::unix::fs::MetadataExt::nlink(&metadata) != 1
        || !relative
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(b))
    {
        return Err(invalid("evidence path escapes output root"));
    }
    let bytes = metadata.len();
    let digest = md5_base64(&canonical)?;
    verify_lifecycle(Path::new("gcloud"))?;

    let object = format!("gs://{BUCKET}/{PREFIX}/{repo}/{id}/{}", relative.display());
    let upload = Command::new("gcloud")
        .args(["storage", "cp", "--if-generation-match=0"])
        .arg(&canonical)
        .arg(&object)
        .output()?;
    if !upload.status.success() {
        return Err(io::Error::other(format!(
            "evidence upload failed: {}",
            String::from_utf8_lossy(&upload.stderr).trim()
        )));
    }
    let described = command_json(
        Path::new("gcloud"),
        &["storage", "objects", "describe", &object, "--format=json"],
    )?;
    let generation = described["generation"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| described["generation"].as_u64().map(|n| n.to_string()))
        .ok_or_else(|| io::Error::other("uploaded object has no generation"))?;
    let pinned = format!("{object}#{generation}");
    let verified = command_json(
        Path::new("gcloud"),
        &["storage", "objects", "describe", &pinned, "--format=json"],
    )?;
    let remote_size = verified["size"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| verified["size"].as_u64())
        .unwrap_or(u64::MAX);
    if remote_size != bytes
        || verified["md5Hash"]
            .as_str()
            .or_else(|| verified["md5_hash"].as_str())
            != Some(&digest)
    {
        return Err(io::Error::other(
            "uploaded generation checksum or size mismatch; local evidence retained",
        ));
    }
    Ok(serde_json::json!({
        "event":"handoff", "id":id, "bytes":bytes, "uri":pinned,
        "generation":generation, "md5":digest
    }))
}

/// Verify a generation-pinned object in the configured durable owner archive.
pub(crate) fn verify_recovery(
    uri: &str,
    sha256: &str,
    size: u64,
    end: std::time::Instant,
) -> io::Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let home = std::env::var_os("HOME").ok_or_else(|| invalid("missing home"))?;
    let config = crate::volume_config::configuration(Path::new(&home))?;
    let media: PrivateMedia =
        serde_json::from_value(config["scratch_private_media_offload"].clone())?;
    let (bucket, object, generation) = recovery_uri(uri)?;
    if bucket != media.bucket
        || !durable_owner_object(object)
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid("recovery identity mismatch"));
    }
    let gcloud = Path::new("gcloud");
    let call = |args: &[&str]| -> io::Result<Value> {
        let time = end.saturating_duration_since(std::time::Instant::now());
        if time.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "recovery deadline"));
        }
        let (status, out, err) = crate::scratch_file_transaction::capture_bytes(
            Command::new(gcloud).args(args),
            None,
            time,
        )?;
        if !status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&err).into_owned()));
        }
        serde_json::from_slice(&out).map_err(io::Error::other)
    };
    let bucket_uri = format!("gs://{bucket}");
    let info = call(&[
        "storage",
        "buckets",
        "describe",
        &bucket_uri,
        "--format=json(public_access_prevention,uniform_bucket_level_access,lifecycle_config)",
    ])?;
    if info["public_access_prevention"] != "enforced"
        || info["uniform_bucket_level_access"] != true
        || !private_retention(&info, object, true, 60)
    {
        return Err(invalid("recovery bucket privacy or retention mismatch"));
    }
    media.check_audience(gcloud, end)?;
    let pinned = format!("gs://{bucket}/{object}#{generation}");
    use std::io::Read;
    let mut child = Command::new(gcloud)
        .args(["storage", "cat", &pinned])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut output = child
        .stdout
        .take()
        .ok_or_else(|| invalid("missing readback stream"))?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut buffer = [0; 65536];
        loop {
            match output.read(&mut buffer) {
                Ok(0) => {
                    let _ = tx.send(Ok(Vec::new()));
                    break;
                }
                Ok(n) => {
                    if tx.send(Ok(buffer[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    });
    let mut hash = Sha256::new();
    let mut count = 0u64;
    loop {
        let wait = end.saturating_duration_since(std::time::Instant::now());
        let chunk = match rx.recv_timeout(wait) {
            Ok(v) => v?,
            Err(_) => {
                unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
                let _ = child.wait();
                return Err(io::Error::new(io::ErrorKind::TimedOut, "recovery deadline"));
            }
        };
        if chunk.is_empty() {
            break;
        }
        count = count
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| invalid("readback size overflow"))?;
        if count > size {
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            let _ = child.wait();
            return Err(invalid("recovery size mismatch"));
        }
        hash.update(&chunk);
    }
    if !child.wait()?.success() || count != size || format!("{:x}", hash.finalize()) != sha256 {
        return Err(invalid("recovery readback mismatch"));
    }
    media.check_audience(gcloud, end)?;
    Ok(())
}

fn durable_owner_object(object: &str) -> bool {
    object.starts_with("unsure-archive-20261228/") && object.split('/').count() >= 4
}

fn recovery_uri(uri: &str) -> io::Result<(&str, &str, u64)> {
    let rest = uri
        .strip_prefix("gs://")
        .ok_or_else(|| invalid("invalid recovery URI"))?;
    let (bucket, object) = rest
        .split_once('/')
        .ok_or_else(|| invalid("invalid recovery URI"))?;
    let (object, generation) = object
        .rsplit_once('#')
        .ok_or_else(|| invalid("generation pin required"))?;
    let parts: Vec<_> = object.split('/').collect();
    let generation = generation
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("invalid generation"))?;
    if parts.len() < 4
        || parts[0] != "unsure-archive-20261228"
        || parts
            .iter()
            .any(|p| !valid_slug(p) || *p == "." || *p == "..")
    {
        return Err(invalid("recovery URI outside owner archive"));
    }
    Ok((bucket, object, generation))
}
