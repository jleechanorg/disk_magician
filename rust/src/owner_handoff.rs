//! Exact owner-cleared recovery manifest for one finished evidence run.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::Instant,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Archive {
    pub(crate) uri: String,
    pub(crate) sha256: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) sha256: String,
    pub(crate) recovery: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    run: PathBuf,
    run_key: String,
    owner_clearance: String,
    #[serde(default)]
    archives: BTreeMap<String, Archive>,
    #[serde(default)]
    symlinks: BTreeMap<PathBuf, String>,
    #[serde(default)]
    allow_discard_only: bool,
    files: BTreeMap<PathBuf, Entry>,
}

pub(crate) struct Handoff {
    pub(crate) run: PathBuf,
    pub(crate) run_key: String,
    pub(crate) owner_clearance: String,
    pub(crate) archives: BTreeMap<String, Archive>,
    pub(crate) symlinks: BTreeMap<PathBuf, String>,
    pub(crate) allow_discard_only: bool,
    pub(crate) files: BTreeMap<PathBuf, Entry>,
    root: PathBuf,
    manifest: PathBuf,
    pub(crate) digest: String,
}

fn bad(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, s)
}

impl Handoff {
    pub(crate) fn load(manifest: &Path, run: &Path, root: &Path) -> io::Result<Self> {
        let m = fs::symlink_metadata(manifest)?;
        if !manifest.is_absolute()
            || !m.is_file()
            || m.file_type().is_symlink()
            || m.nlink() != 1
            || m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o077 != 0
            || manifest.canonicalize()? != manifest
            || manifest.starts_with(root)
        {
            return Err(bad("manifest must be a private file outside Scratch"));
        }
        let rp = run.canonicalize()?;
        let rr = root.canonicalize()?;
        if run != rp || !rp.starts_with(rr.join("runs")) || rp == rr {
            return Err(bad("run must be inside registered Scratch runs"));
        }
        let bytes = crate::job_receipt::read_bounded(manifest, 32 << 20)?;
        let doc: Document = serde_json::from_slice(&bytes).map_err(bad_json)?;
        if doc.run != rp
            || doc.run_key.is_empty()
            || !doc
                .run_key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            || doc.owner_clearance.trim().is_empty()
            || doc.files.is_empty()
        {
            return Err(bad("invalid run identity or empty clearance"));
        }
        for (name, arch) in &doc.archives {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
                || !arch.uri.starts_with("gs://")
            {
                return Err(bad("invalid archive specification"));
            }
            validate_sha(&arch.sha256)?;
        }
        for (p, target) in &doc.symlinks {
            validate_rel_path(p, true)?;
            if target.is_empty() {
                return Err(bad("empty symlink target"));
            }
        }
        for (p, e) in &doc.files {
            let allow_repo_or_jsonl = !e.recovery.starts_with("gs://");
            validate_rel_path(p, allow_repo_or_jsonl)?;
            validate_sha(&e.sha256)?;
            validate_recovery(&e.recovery, &doc.archives, &rr)?;
        }
        Ok(Self {
            run: rp,
            run_key: doc.run_key,
            owner_clearance: doc.owner_clearance,
            archives: doc.archives,
            symlinks: doc.symlinks,
            allow_discard_only: doc.allow_discard_only,
            files: doc.files,
            root: rr,
            manifest: manifest.to_path_buf(),
            digest: format!("{:x}", Sha256::digest(bytes)),
        })
    }

    // The owner supplies this separate acknowledgement after reviewing the
    // exact recovery and discard inventory. Never infer consent from age.
    pub(crate) fn approved(&self, state: &Path) -> bool {
        let ack = state
            .join("owner-clearances")
            .join(format!("{}.sha256", self.run_key));
        fs::symlink_metadata(&ack).is_ok_and(|m| {
            m.is_file()
                && m.nlink() == 1
                && m.uid() == unsafe { libc::geteuid() }
                && m.mode() & 0o077 == 0
        }) && ack.canonicalize().is_ok_and(|p| p == ack)
            && crate::job_receipt::read_bounded(&ack, 128)
                .is_ok_and(|b| b == format!("APPROVED {}\n", self.digest).as_bytes())
    }

    pub(crate) fn verify(&self, actual: &Path, end: Instant, remote: bool) -> io::Result<()> {
        if Instant::now() >= end
            || format!(
                "{:x}",
                Sha256::digest(crate::job_receipt::read_bounded(&self.manifest, 32 << 20)?)
            ) != self.digest
            || actual.canonicalize()? != actual
        {
            return Err(bad("handoff identity or deadline changed"));
        }
        let mut seen = 0;
        let mut seen_symlinks = 0;
        let mut recoverable = false;
        let mut archive_reqs: BTreeMap<String, BTreeMap<String, (String, u64)>> = BTreeMap::new();
        let device = fs::metadata(actual)?.dev();
        let mut stack = vec![actual.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for item in fs::read_dir(dir)? {
                if Instant::now() >= end {
                    return Err(bad("handoff verification deadline"));
                }
                let item = item?;
                let p = item.path();
                let rel = p.strip_prefix(actual).map_err(io::Error::other)?;
                let m = fs::symlink_metadata(&p)?;
                if m.uid() != unsafe { libc::geteuid() } || m.dev() != device {
                    return Err(bad("foreign handoff content"));
                }
                if m.file_type().is_symlink() {
                    validate_rel_path(rel, true)?;
                    let expected_target = self
                        .symlinks
                        .get(rel)
                        .ok_or_else(|| bad("undeclared symlink in handoff run"))?;
                    let actual_target = fs::read_link(&p)?;
                    if actual_target.to_string_lossy() != expected_target.as_str() {
                        return Err(bad("symlink target changed in handoff run"));
                    }
                    seen_symlinks += 1;
                } else if m.is_dir() {
                    validate_rel_path(rel, true)?;
                    stack.push(p)
                } else if m.is_file() {
                    let expected = self
                        .files
                        .get(rel)
                        .ok_or_else(|| bad("extra file in handoff run"))?;
                    let allow_repo_or_jsonl = !expected.recovery.starts_with("gs://");
                    validate_rel_path(rel, allow_repo_or_jsonl)?;
                    let (sha, size) = hash_file(&p, end)?;
                    if sha != expected.sha256 {
                        return Err(bad("handoff content changed"));
                    }
                    if let Some(local_str) = expected.recovery.strip_prefix("local:") {
                        verify_local_recovery(Path::new(local_str), &self.root, &sha, size, end)?;
                    } else if let Some(rest) = expected.recovery.strip_prefix("archive:") {
                        let (aname, member) = rest
                            .split_once(':')
                            .ok_or_else(|| bad("invalid archive recovery entry"))?;
                        archive_reqs
                            .entry(aname.to_string())
                            .or_default()
                            .insert(member.to_string(), (sha, size));
                    } else if remote && expected.recovery != "discard" {
                        crate::run_handoff::verify_recovery(&expected.recovery, &sha, size, end)?;
                    }
                    seen += 1;
                    recoverable |= expected.recovery != "discard" && size > 0;
                } else {
                    return Err(bad("unsupported handoff entry"));
                }
            }
        }
        if (!recoverable && !self.allow_discard_only)
            || seen != self.files.len()
            || seen_symlinks != self.symlinks.len()
        {
            return Err(bad("handoff manifest does not cover the complete run"));
        }
        if remote {
            for (aname, reqs) in &archive_reqs {
                let arch = self
                    .archives
                    .get(aname)
                    .ok_or_else(|| bad("missing archive spec"))?;
                crate::run_handoff::verify_archive_members(&arch.uri, &arch.sha256, reqs, end)?;
            }
        }
        Ok(())
    }
}

fn bad_json(e: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}
fn validate_sha(s: &str) -> io::Result<()> {
    if s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(bad("invalid SHA-256"))
    }
}
fn validate_rel_path(p: &Path, allow_repo_or_jsonl: bool) -> io::Result<()> {
    if p.as_os_str().is_empty()
        || p.components().any(|c| !matches!(c, Component::Normal(_)))
        || p.components().any(|c| {
            let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
            s == "memory"
                || s == "sessions"
                || s == "conversations"
                || s == ".env"
                || s.starts_with(".env.")
                || s.contains("credential")
                || s.contains("secret")
                || s.contains("token")
                || (!allow_repo_or_jsonl && (s == ".git" || s.ends_with(".jsonl")))
                || crate::session_prune::protected_data(&s)
        })
    {
        Err(bad("protected or invalid handoff path"))
    } else {
        Ok(())
    }
}
fn validate_recovery(
    recovery: &str,
    archives: &BTreeMap<String, Archive>,
    scratch_root: &Path,
) -> io::Result<()> {
    if recovery == "discard" || recovery.starts_with("gs://") {
        return Ok(());
    }
    if let Some(rest) = recovery.strip_prefix("archive:") {
        let Some((aname, member)) = rest.split_once(':') else {
            return Err(bad("archive recovery must be archive:<name>:<member>"));
        };
        if !archives.contains_key(aname) || member.is_empty() {
            return Err(bad("unknown archive name or empty member path"));
        }
        return validate_rel_path(Path::new(member), true);
    }
    if let Some(local_str) = recovery.strip_prefix("local:") {
        let lp = Path::new(local_str);
        if !lp.is_absolute() || lp.starts_with(scratch_root) {
            return Err(bad("local recovery must be an absolute path outside Scratch"));
        }
        return Ok(());
    }
    Err(bad(
        "recovery must be discard, gs://, archive:<name>:<member>, or local:<path>",
    ))
}
fn verify_local_recovery(
    path: &Path,
    scratch_root: &Path,
    expected_sha: &str,
    expected_size: u64,
    end: Instant,
) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    if !path.is_absolute()
        || !m.is_file()
        || m.file_type().is_symlink()
        || m.nlink() != 1
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || path.canonicalize()? != path
        || path.starts_with(scratch_root)
    {
        return Err(bad("local recovery must be a private file outside Scratch"));
    }
    let (sha, size) = hash_file(path, end)?;
    if sha != expected_sha || size != expected_size {
        return Err(bad("local recovery digest or size mismatch"));
    }
    Ok(())
}
fn hash_file(p: &Path, end: Instant) -> io::Result<(String, u64)> {
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    if !f.metadata()?.is_file() {
        return Err(bad("expected a regular file"));
    }
    let mut h = Sha256::new();
    let mut total = 0u64;
    let mut b = [0u8; 65536];
    loop {
        if Instant::now() >= end {
            return Err(bad("handoff hashing deadline"));
        }
        let n = f.read(&mut b)?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| bad("file too large"))?;
        h.update(&b[..n]);
    }
    Ok((format!("{:x}", h.finalize()), total))
}

#[cfg(test)]
#[path = "../tests/unit/owner_handoff.rs"]
mod tests;
