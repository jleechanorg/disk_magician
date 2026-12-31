//! Prepare a private, complete recovery manifest from configured reviewed files.

use serde_json::json;
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::Instant,
};

pub(crate) fn policy() -> io::Result<Option<crate::run_handoff::PrivateMedia>> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?;
    let mut config = crate::volume_config::configuration(Path::new(&home))?;
    let v = config["scratch_private_media_offload"].take();
    if v.is_null() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_value(v)?))
}

pub(crate) fn prepare(
    root: &Path,
    path: &Path,
    state: &Path,
    key: &str,
    policy: &crate::run_handoff::PrivateMedia,
    end: Instant,
) -> io::Result<Option<PathBuf>> {
    if path.canonicalize()? != path || !path.starts_with(root.join("runs")) {
        return Ok(None);
    }
    let mut files: BTreeMap<PathBuf, (String, PathBuf)> = BTreeMap::new();
    let dev = fs::metadata(root)?.dev();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        for item in fs::read_dir(dir)? {
            let item = item?;
            let p = item.path();
            let m = fs::symlink_metadata(&p)?;
            if m.dev() != dev || m.uid() != unsafe { libc::geteuid() } {
                return Ok(None);
            }
            if m.is_dir() && !m.file_type().is_symlink() {
                stack.push(p);
                continue;
            }
            if !m.is_file() || m.file_type().is_symlink() || m.nlink() != 1 {
                return Ok(None);
            }
            let rel = p
                .strip_prefix(path)
                .map_err(io::Error::other)?
                .to_path_buf();
            let run_rel = p
                .strip_prefix(root)
                .map_err(io::Error::other)?
                .to_path_buf();
            crate::owner_handoff::validate_rel_path(&rel, false, false, false, false)?;
            let digest = match policy.reviewed.get(&run_rel) {
                Some(sha) => sha.clone(),
                None => return Ok(None),
            };
            files.insert(rel, (digest, run_rel));
        }
    }
    if files.is_empty() {
        return Ok(None);
    }
    let digest = format!(
        "{:x}",
        Sha256::digest([key.as_bytes(), path.as_os_str().as_encoded_bytes()].concat())
    );
    let mut entries = BTreeMap::new();
    crate::run_handoff::with_private_archive(end, |policy| {
        for (rel, (sha, run_rel)) in files {
            let uri = crate::run_handoff::archive_reviewed(
                root,
                key,
                &run_rel,
                &sha,
                &digest,
                end,
                (policy, Path::new("gcloud")),
            )?;
            entries.insert(rel, json!({"sha256":sha,"recovery":uri}));
        }
        Ok(())
    })?;
    let bytes = serde_json::to_vec(
        &json!({"run":path,"run_key":key,"owner_clearance":"automatic-private-recovery","files":entries}),
    )?;
    let dir = state.join("auto-recovery");
    fs::create_dir_all(&dir)?;
    if dir.canonicalize()? != dir {
        return Err(io::Error::other("invalid receipt directory"));
    }
    let out = dir.join(format!("{:x}.json", Sha256::digest(&bytes)));
    if !out.try_exists()? {
        crate::job_receipt::create_once(&out, &bytes)?;
    }
    if crate::job_receipt::read_bounded(&out, bytes.len() as u64)? != bytes {
        return Err(io::Error::other("receipt changed"));
    }
    Ok(Some(out))
}
