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
    fn check_bucket(
        &self,
        gcloud: &Path,
        name: &str,
        durable: bool,
        end: std::time::Instant,
    ) -> io::Result<()> {
        let bucket = format!("gs://{}", self.bucket);
        let (status,out,_)=crate::scratch_file_transaction::capture_bytes(
            Command::new(gcloud).args(["storage","buckets","describe",&bucket,"--format=json(public_access_prevention,uniform_bucket_level_access,lifecycle_config)"]),
            None,end.saturating_duration_since(std::time::Instant::now()))?;
        let info: Value = serde_json::from_slice(&out)?;
        if !status.success()
            || info["public_access_prevention"] != "enforced"
            || info["uniform_bucket_level_access"] != true
            || !private_retention(&info, name, durable, self.retention_days)
        {
            return Err(invalid("private bucket access or retention unverified"));
        }
        Ok(())
    }

    fn check_audience(&self, gcloud: &Path, end: std::time::Instant) -> io::Result<()> {
        let call = |args: &[&str]| -> io::Result<Value> {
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
        let check_bucket = || self.check_bucket(gcloud, &name, self.durable, end);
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

/// Archive one exact file from an owner-reviewed inventory. The object name is
/// stable across retries and binds the approved manifest and relative path.
pub(crate) fn archive_reviewed(
    root: &Path,
    run_key: &str,
    relative: &Path,
    digest: &str,
    manifest_digest: &str,
    end: std::time::Instant,
) -> io::Result<String> {
    let home = std::env::var_os("HOME").ok_or_else(|| invalid("missing HOME"))?;
    let config = crate::volume_config::configuration(Path::new(&home))?;
    let policy: PrivateMedia =
        serde_json::from_value(config["scratch_private_media_offload"].clone())?;
    archive_reviewed_with_policy(
        root,
        run_key,
        relative,
        digest,
        manifest_digest,
        end,
        (&policy, Path::new("gcloud")),
    )
}

fn archive_reviewed_with_policy(
    root: &Path,
    run_key: &str,
    relative: &Path,
    digest: &str,
    manifest_digest: &str,
    end: std::time::Instant,
    (policy, gcloud): (&PrivateMedia, &Path),
) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    if !valid_slug(run_key)
        || relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        || digest.len() != 64
        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        || manifest_digest.len() != 64
        || !manifest_digest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid("invalid reviewed archive identity"));
    }
    if !valid_slug(&policy.bucket)
        || !policy
            .prefix
            .split('/')
            .all(|v| valid_slug(v) && v != "." && v != "..")
        || policy.durable
        || policy.retention_days != 7
    {
        return Err(invalid("archive requires private seven-day policy"));
    }
    let path = root.join(relative);
    if path.canonicalize()? != path {
        return Err(invalid("reviewed path changed"));
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let meta = file.metadata()?;
    let expected = FileIdentity::read(&meta);
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(invalid("invalid reviewed file"));
    }
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        if std::time::Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        size += n as u64;
    }
    let actual = format!("{:x}", hash.finalize());
    if size != meta.len() || actual != digest || FileIdentity::read(&file.metadata()?) != expected {
        return Err(invalid("reviewed bytes changed"));
    }
    let key = format!(
        "{}:{}:{}:{}",
        run_key,
        manifest_digest,
        relative.display(),
        digest
    );
    let object_id = format!("{:x}", Sha256::digest(key.as_bytes()));
    let name = format!("{}/{}/{}", policy.prefix, run_key, object_id);
    policy.check_bucket(gcloud, &name, false, end)?;
    policy.check_audience(gcloud, end)?;
    let bucket = format!("gs://{}", policy.bucket);
    let object = format!("{bucket}/{name}");
    let remaining = || end.saturating_duration_since(std::time::Instant::now());
    let describe = || {
        crate::scratch_file_transaction::capture_bytes(
            Command::new(gcloud).args([
                "storage",
                "objects",
                "describe",
                &object,
                "--format=json(generation,size)",
            ]),
            None,
            remaining(),
        )
    };
    let (mut status, mut data, _) = describe()?;
    if !status.success() {
        use std::io::Seek;
        file.rewind()?;
        let (uploaded, _, _) = crate::scratch_file_transaction::capture_file(
            Command::new(gcloud).args(["storage", "cp", "--if-generation-match=0", "-", &object]),
            file.try_clone()?,
            remaining(),
        )?;
        if !uploaded.success() || FileIdentity::read(&file.metadata()?) != expected {
            return Err(invalid("archive upload failed or file changed"));
        }
        (status, data, _) = describe()?;
    }
    let info: Value = serde_json::from_slice(&data)?;
    let number = |k: &str| info[k].as_u64().or_else(|| info[k].as_str()?.parse().ok());
    if !status.success() || number("size") != Some(size) {
        return Err(invalid("archive size mismatch"));
    }
    let generation = number("generation")
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("missing archive generation"))?;
    let pinned = format!("{object}#{generation}");
    let (status, out, _) = crate::scratch_file_transaction::capture_stream(
        Command::new(gcloud).args(["storage", "cat", &pinned]),
        None,
        end.saturating_duration_since(std::time::Instant::now()),
        Some(size),
    )?;
    if !status.success()
        || String::from_utf8_lossy(&out) != digest
        || FileIdentity::read(&file.metadata()?) != expected
    {
        return Err(invalid("pinned archive verification failed"));
    }
    policy.check_bucket(gcloud, &name, false, end)?;
    policy.check_audience(gcloud, end)?;
    Ok(pinned)
}

/// Recheck a private short-retention generation without accepting durable or
/// otherwise configured recovery prefixes.
pub(crate) fn verify_private_recovery(
    uri: &str,
    sha256: &str,
    size: u64,
    end: std::time::Instant,
) -> io::Result<()> {
    let home = std::env::var_os("HOME").ok_or_else(|| invalid("missing home"))?;
    let config = crate::volume_config::configuration(Path::new(&home))?;
    let media: PrivateMedia =
        serde_json::from_value(config["scratch_private_media_offload"].clone())?;
    if media.durable || media.retention_days != 7 {
        return Err(invalid("private recovery requires seven-day policy"));
    }
    let (bucket, object, generation) = pinned_uri(uri)?;
    let expected_prefix = format!("{}/", media.prefix);
    if bucket != media.bucket
        || !object.starts_with(&expected_prefix)
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid("private recovery identity mismatch"));
    }
    let gcloud = Path::new("gcloud");
    media.check_bucket(gcloud, object, false, end)?;
    media.check_audience(gcloud, end)?;
    let pinned = format!("gs://{bucket}/{object}#{generation}");
    let (status, digest, _) = crate::scratch_file_transaction::capture_stream(
        Command::new(gcloud).args(["storage", "cat", &pinned]),
        None,
        end.saturating_duration_since(std::time::Instant::now()),
        Some(size),
    )?;
    if !status.success() || digest != sha256.as_bytes() {
        return Err(invalid("private recovery readback mismatch"));
    }
    media.check_audience(gcloud, end)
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
            return false;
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
    let home = std::env::var_os("HOME").ok_or_else(|| invalid("missing home"))?;
    let config = crate::volume_config::configuration(Path::new(&home))?;
    let media: PrivateMedia =
        serde_json::from_value(config["scratch_private_media_offload"].clone())?;
    let (bucket, object, generation) = recovery_uri(uri)?;
    if bucket != media.bucket
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid("recovery identity mismatch"));
    }
    let gcloud = Path::new("gcloud");
    let check = || -> io::Result<()> {
        media.check_audience(gcloud, end)?;
        media.check_bucket(gcloud, object, true, end)
    };
    check()?;
    let pinned = format!("gs://{bucket}/{object}#{generation}");
    let (status, digest, _) = crate::scratch_file_transaction::capture_stream(
        Command::new(gcloud).args(["storage", "cat", &pinned]),
        None,
        end.saturating_duration_since(std::time::Instant::now()),
        Some(size),
    )?;
    if !status.success() || digest != sha256.as_bytes() {
        return Err(invalid("recovery readback mismatch"));
    }
    check()
}

/// Verify a generation-pinned tar archive and its required regular-file members.
pub(crate) fn verify_archive_members(
    uri: &str,
    expected_sha256: &str,
    required: &std::collections::BTreeMap<String, (String, u64)>,
    end: std::time::Instant,
) -> io::Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    let home = std::env::var_os("HOME").ok_or_else(|| invalid("missing home"))?;
    let config = crate::volume_config::configuration(Path::new(&home))?;
    let media: PrivateMedia =
        serde_json::from_value(config["scratch_private_media_offload"].clone())?;
    let (bucket, object, generation) = recovery_uri(uri)?;
    if bucket != media.bucket
        || expected_sha256.len() != 64
        || !expected_sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid("archive recovery identity mismatch"));
    }
    let gcloud = Path::new("gcloud");
    let check = || -> io::Result<()> {
        media.check_audience(gcloud, end)?;
        media.check_bucket(gcloud, object, true, end)
    };
    check()?;
    let pinned = format!("gs://{bucket}/{object}#{generation}");
    let mut child = Command::new(gcloud)
        .args(["storage", "cat", &pinned])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| invalid("missing cat stdout"))?;
    let res = verify_tar_stream(stdout, expected_sha256, required, end);
    if res.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return res;
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(invalid("archive stream command failed"));
    }
    check()
}

pub(crate) fn verify_tar_stream<R: io::Read>(
    mut reader: R,
    expected_sha256: &str,
    required: &std::collections::BTreeMap<String, (String, u64)>,
    end: std::time::Instant,
) -> io::Result<()> {
    use sha2::{Digest, Sha256};
    let mut full = Sha256::new();
    let mut matched = std::collections::BTreeSet::new();
    let mut seen_required = std::collections::BTreeSet::new();
    let mut long_name: Option<String> = None;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut zero_blocks = 0u8;
    let mut hdr = [0u8; 512];
    let mut buf = [0u8; 65536];

    loop {
        if std::time::Instant::now() >= end {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "archive verification deadline",
            ));
        }
        let n = read_full_or_eof(&mut reader, &mut hdr)?;
        if n == 0 {
            break;
        }
        full.update(&hdr[..n]);
        if n < 512 {
            return Err(invalid("truncated tar header"));
        }
        if hdr.iter().all(|&b| b == 0) {
            zero_blocks = zero_blocks.saturating_add(1);
            if zero_blocks >= 2 {
                drain_zero_tail(&mut reader, &mut full, &mut buf, end)?;
                break;
            }
            continue;
        }
        if zero_blocks > 0 {
            return Err(invalid("unexpected data after zero tar block"));
        }
        let raw_size = parse_tar_size(&hdr[124..136])?;
        let tflag = hdr[156];

        if tflag == b'L' || tflag == b'K' || tflag == b'x' || tflag == b'g' {
            if raw_size > (1 << 20) {
                return Err(invalid("oversized tar metadata entry"));
            }
            let pad = (512 - (raw_size % 512)) % 512;
            let mut data = vec![0u8; raw_size as usize];
            read_exact_hashed(&mut reader, &mut data, &mut full, end)?;
            discard_hashed(&mut reader, pad, &mut full, &mut buf, end)?;
            if tflag == b'L' {
                let s =
                    std::str::from_utf8(&data).map_err(|_| invalid("non-utf8 gnu long name"))?;
                long_name = Some(s.trim_end_matches('\0').to_string());
            } else if tflag == b'x' {
                parse_pax_records(&data, &mut pax_path, &mut pax_size)?;
            }
            continue;
        }

        let size = pax_size.take().unwrap_or(raw_size);
        let pad = (512 - (size % 512)) % 512;
        let skip_total = size
            .checked_add(pad)
            .ok_or_else(|| invalid("tar entry size overflow"))?;
        let name = pax_path
            .take()
            .or_else(|| long_name.take())
            .unwrap_or_else(|| parse_tar_name(&hdr));

        let norm = normalize_tar_member(&name)?;
        let is_reg = tflag == b'0' || tflag == 0;
        if let Some((exp_sha, exp_size)) = required.get(&norm) {
            if !is_reg {
                return Err(invalid("non-regular archive entry shadows required member"));
            }
            if !seen_required.insert(norm.clone()) {
                return Err(invalid("duplicate archive entry for required member"));
            }
            if *exp_size != size {
                return Err(invalid("archive member size mismatch"));
            }
            let mut mh = Sha256::new();
            let mut rem = size;
            while rem > 0 {
                if std::time::Instant::now() >= end {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "archive member deadline",
                    ));
                }
                let want = rem.min(buf.len() as u64) as usize;
                let got = reader.read(&mut buf[..want])?;
                if got == 0 {
                    return Err(invalid("truncated tar member"));
                }
                full.update(&buf[..got]);
                mh.update(&buf[..got]);
                rem -= got as u64;
            }
            discard_hashed(&mut reader, pad, &mut full, &mut buf, end)?;
            if format!("{:x}", mh.finalize()) != *exp_sha {
                return Err(invalid("archive member digest mismatch"));
            }
            matched.insert(norm);
        } else {
            discard_hashed(&mut reader, skip_total, &mut full, &mut buf, end)?;
        }
    }

    if format!("{:x}", full.finalize()) != expected_sha256 {
        return Err(invalid("archive sha256 mismatch"));
    }
    if matched.len() != required.len() {
        return Err(invalid("archive missing required recovery members"));
    }
    Ok(())
}

fn drain_zero_tail<R: io::Read>(
    r: &mut R,
    full: &mut sha2::Sha256,
    buf: &mut [u8],
    end: std::time::Instant,
) -> io::Result<()> {
    use sha2::Digest;
    loop {
        if std::time::Instant::now() >= end {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "archive tail deadline",
            ));
        }
        let n = r.read(buf)?;
        if n == 0 {
            return Ok(());
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Err(invalid("non-zero trailing data after tar EOF"));
        }
        full.update(&buf[..n]);
    }
}

fn read_full_or_eof<R: io::Read>(r: &mut R, dst: &mut [u8]) -> io::Result<usize> {
    let mut off = 0;
    while off < dst.len() {
        let n = r.read(&mut dst[off..])?;
        if n == 0 {
            break;
        }
        off += n;
    }
    Ok(off)
}

fn read_exact_hashed<R: io::Read>(
    r: &mut R,
    dst: &mut [u8],
    full: &mut sha2::Sha256,
    end: std::time::Instant,
) -> io::Result<()> {
    use sha2::Digest;
    let mut off = 0;
    while off < dst.len() {
        if std::time::Instant::now() >= end {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "archive metadata deadline",
            ));
        }
        let n = r.read(&mut dst[off..])?;
        if n == 0 {
            return Err(invalid("truncated tar metadata"));
        }
        full.update(&dst[off..off + n]);
        off += n;
    }
    Ok(())
}

fn discard_hashed<R: io::Read>(
    r: &mut R,
    mut rem: u64,
    full: &mut sha2::Sha256,
    buf: &mut [u8],
    end: std::time::Instant,
) -> io::Result<()> {
    use sha2::Digest;
    while rem > 0 {
        if std::time::Instant::now() >= end {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "archive skip deadline",
            ));
        }
        let want = rem.min(buf.len() as u64) as usize;
        let n = r.read(&mut buf[..want])?;
        if n == 0 {
            return Err(invalid("truncated tar payload"));
        }
        full.update(&buf[..n]);
        rem -= n as u64;
    }
    Ok(())
}

fn parse_tar_size(field: &[u8]) -> io::Result<u64> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        if field.len() != 12 || field[0] != 0x80 || field[1..4].iter().any(|&b| b != 0) {
            return Err(invalid("unsupported or negative base-256 tar size"));
        }
        let mut v = 0u64;
        for &b in &field[4..] {
            v = (v << 8) | u64::from(b);
        }
        return Ok(v);
    }
    let s = std::str::from_utf8(field)
        .map_err(|_| invalid("invalid tar size"))?
        .trim_matches(|c| c == '\0' || c == ' ');
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| invalid("invalid octal tar size"))
}

fn parse_tar_name(hdr: &[u8; 512]) -> String {
    let take = |slice: &[u8]| {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[..end]).into_owned()
    };
    let name = take(&hdr[0..100]);
    let prefix = take(&hdr[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

fn parse_pax_records(
    data: &[u8],
    path: &mut Option<String>,
    size: &mut Option<u64>,
) -> io::Result<()> {
    let mut i = 0;
    while i < data.len() {
        let sp = data[i..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| invalid("malformed pax record"))?;
        let len_str =
            std::str::from_utf8(&data[i..i + sp]).map_err(|_| invalid("non-utf8 pax length"))?;
        let len = len_str
            .parse::<usize>()
            .map_err(|_| invalid("invalid pax length"))?;
        let end_idx = i
            .checked_add(len)
            .ok_or_else(|| invalid("pax length overflow"))?;
        if len <= sp + 2 || end_idx > data.len() || data[end_idx - 1] != b'\n' {
            return Err(invalid("invalid pax record bounds"));
        }
        let rec = &data[i + sp + 1..end_idx - 1];
        if let Some(rest) = rec.strip_prefix(b"path=") {
            let s = std::str::from_utf8(rest).map_err(|_| invalid("non-utf8 pax path"))?;
            *path = Some(s.to_string());
        } else if let Some(rest) = rec.strip_prefix(b"size=") {
            let s = std::str::from_utf8(rest).map_err(|_| invalid("non-utf8 pax size"))?;
            let v = s.parse::<u64>().map_err(|_| invalid("invalid pax size"))?;
            *size = Some(v);
        }
        i = end_idx;
    }
    Ok(())
}

pub(crate) fn normalize_tar_member(raw: &str) -> io::Result<String> {
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(invalid("parent traversal in tar member path"));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

fn recovery_uri(uri: &str) -> io::Result<(&str, &str, u64)> {
    let parsed = pinned_uri(uri)?;
    if !parsed.1.starts_with("unsure-archive-20261228/") || parsed.1.split('/').count() < 4 {
        return Err(invalid("recovery URI outside owner archive"));
    }
    Ok(parsed)
}

fn pinned_uri(uri: &str) -> io::Result<(&str, &str, u64)> {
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
    if !valid_slug(bucket)
        || parts
            .iter()
            .any(|p| !valid_slug(p) || *p == "." || *p == "..")
    {
        return Err(invalid("recovery URI outside owner archive"));
    }
    Ok((bucket, object, generation))
}
