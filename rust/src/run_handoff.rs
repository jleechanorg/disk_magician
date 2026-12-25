//! Explicit, single-file publication of sanitized run evidence.

use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const BUCKET: &str = "wa-test-evidence";
const PREFIX: &str = "agent-evidence-7d";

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
    v.pointer("/lifecycle_config/rule")
        .and_then(Value::as_array)
        .is_some_and(|rules| {
            rules.iter().any(|rule| {
                let action = rule.pointer("/action/type").and_then(Value::as_str);
                let condition = &rule["condition"];
                let age = condition["age"].as_u64();
                let prefix = condition["matchesPrefix"].as_array().is_some_and(|values| {
                    values
                        .iter()
                        .any(|p| p.as_str() == Some("agent-evidence-7d/"))
                });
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

fn excluded_secret(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    let exts = [".key", ".pem", ".p12", ".pfx"];
    let exact = ["credentials.json", "id_rsa", "id_ed25519"];
    l.starts_with(".env")
        || l.contains("secret")
        || exts.iter().any(|e| l.ends_with(e))
        || exact.contains(&l.as_str())
}

fn collect_uploadable(
    base: &Path,
    dir: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
    skipped: &mut bool,
) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let (path, meta) = (entry.path(), fs::symlink_metadata(entry.path())?);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if name.eq_ignore_ascii_case(".git") {
                continue;
            }
            if excluded_secret(name) {
                *skipped = true;
                continue;
            }
            collect_uploadable(base, &path, out, skipped)?;
        } else if meta.is_file() {
            if excluded_secret(name) {
                *skipped = true;
            } else {
                let rel = path
                    .strip_prefix(base)
                    .map_err(io::Error::other)?
                    .to_path_buf();
                out.push((path, rel));
            }
        }
    }
    Ok(())
}

/// Offload regular non-secret files under `root` to the 7-day GCS evidence prefix.
pub fn offload_evidence_dir_with(root: &Path, unit: &str, gcloud: &Path) -> io::Result<String> {
    verify_lifecycle(gcloud)?;
    let raw: String = unit
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug: String = Some(raw.trim_matches(['.', '-']))
        .filter(|s| !s.is_empty())
        .unwrap_or("unit")
        .chars()
        .take(80)
        .collect();
    let ts = crate::job_receipt::timestamp(std::time::SystemTime::now())?.replace(':', "-");
    let prefix = format!("gs://{BUCKET}/{PREFIX}/expired-evidence/{slug}-{ts}/");
    let (mut files, mut skipped, meta) = (Vec::new(), false, fs::symlink_metadata(root)?);
    if meta.file_type().is_symlink() {
        return Err(io::Error::other(
            "refusing to offload symlink evidence root",
        ));
    } else if meta.is_dir() {
        collect_uploadable(root, root, &mut files, &mut skipped)?;
    } else if meta.is_file() {
        let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        if excluded_secret(name) {
            return Err(io::Error::other("refusing to offload excluded secret file"));
        }
        files.push((root.to_path_buf(), PathBuf::from(name)));
    } else {
        return Err(io::Error::other(
            "refusing to offload non-regular evidence root",
        ));
    }
    if files.is_empty() {
        let msg = if skipped {
            "only secret/excluded files present"
        } else {
            "no uploadable regular files present"
        };
        return Err(io::Error::other(msg));
    }
    for (local, rel) in files {
        let dest = format!(
            "{prefix}{}",
            rel.to_str()
                .ok_or_else(|| invalid("non-UTF-8 evidence filename"))?
        );
        let out = Command::new(gcloud)
            .args(["storage", "cp", "--if-generation-match=0"])
            .arg(&local)
            .arg(&dest)
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "evidence offload failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    Ok(prefix)
}
