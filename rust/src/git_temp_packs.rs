//! Narrow maintenance for incomplete Git pack writes. Only the exact names Git
//! reports as garbage are considered. Never invoke pruning or rewrite refs.
use crate::{job_receipt, scratch_file_transaction as tx, scratch_target, time_windows};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process::{Command, ExitCode},
    time::SystemTime,
};

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "git-temp-packs" {
        return None;
    }
    let (root, manifest) = match &args[1..] {
        [r, p] if r == "--repo" => (p, None),
        [r, p, c, b, m] if r == "--repo" && c == "--clean" && b == "--backup-manifest" => {
            (p, Some(m))
        }
        _ => {
            eprintln!("expected --repo PATH [--clean --backup-manifest PATH]");
            return Some(ExitCode::from(2));
        }
    };
    Some(match sweep(Path::new(root), manifest.map(Path::new)) {
        Ok(d) => {
            println!("{d}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("git-temp-packs: {e}");
            ExitCode::from(75)
        }
    })
}

fn sweep(root: &Path, manifest: Option<&Path>) -> io::Result<Value> {
    let pack = root.join(".git/objects/pack");
    if !root.is_absolute()
        || root.parent().is_none()
        || pack.canonicalize()? != pack
        || !root.join(".git/HEAD").is_file()
        || root
            .to_str()
            .is_none_or(|s| s.chars().any(char::is_control))
        || !tx::staging_root_protected(&pack)?
        || root.join(".git/objects/info/alternates").try_exists()?
    {
        return Err(io::Error::other("unsafe or unsupported repository"));
    }
    let metadata = pack.metadata()?;
    let identity = (metadata.dev(), metadata.ino());
    let backup: Option<BTreeMap<String, String>> = manifest
        .map(|p| -> io::Result<_> {
            Ok(serde_json::from_slice(&job_receipt::read_bounded(
                p,
                1 << 20,
            )?)?)
        })
        .transpose()?;
    let mut git = Command::new("git");
    git.current_dir(root)
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_COMMON_DIR")
        .args(["count-objects", "-v"]);
    let (status, _, warnings) =
        tx::run_capture(&mut git, None, time_windows::GIT_REMOTE_PROBE_TIMEOUT)?;
    if !status.success() {
        return Err(io::Error::other("git count-objects failed"));
    }
    let cutoff = crate::preview::current_cutoff(time_windows::CONTENT_FLOOR_HOURS)?;
    let mut entries = Vec::new();
    let mut removed = 0u64;
    let warnings = String::from_utf8_lossy(&warnings);
    let names: Vec<_> = warnings
        .lines()
        .filter_map(|line| line.strip_prefix("warning: garbage found: .git/objects/pack/"))
        .filter(|name| {
            name.strip_prefix("tmp_pack_")
                .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
                && backup.as_ref().is_none_or(|b| b.contains_key(*name))
        })
        .map(|s| pack.join(s))
        .collect();
    let busy = !names.is_empty()
        && tx::open_paths_any(&names.iter().map(|p| p.as_path()).collect::<Vec<_>>())?;
    for p in names {
        let name = p.file_name().unwrap().to_str().unwrap();

        let m = p.symlink_metadata()?;
        if !m.is_file()
            || m.nlink() != 1
            || m.uid() != metadata.uid()
            || m.dev() != identity.0
            || m.mtime() >= cutoff
            || (busy && tx::open_paths(&p)?)
        {
            continue;
        }
        let id = tx::FileIdentity::read(&m);
        let mut src = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&p)?;
        if tx::FileIdentity::read(&src.metadata()?) != id || m.len() < 12 {
            continue;
        }
        let mut header = [0; 12];
        src.read_exact(&mut header)?;
        if &header[..4] != b"PACK" || !matches!(header[4..8], [0, 0, 0, 2 | 3]) {
            continue;
        }
        let mut hash = Sha256::new();
        hash.update(header);
        io::copy(&mut src, &mut hash)?;
        drop(src);
        if tx::FileIdentity::read(&p.symlink_metadata()?) != id {
            continue;
        }
        let digest = format!("{:x}", hash.finalize());
        let mut row =
            json!({"path":p,"sha256":digest,"bytes":id.size,"allocated_bytes":m.blocks()*512});
        if let Some(ref b) = backup {
            if b[name] != digest {
                return Err(io::Error::other("backup digest mismatch"));
            }
            let log = scratch_target::deletion_log_path()?;
            let stage = format!(".diskm-remove-{}-{name}", std::process::id());
            let audit = |event: &str| -> io::Result<()> {
                let ts = job_receipt::timestamp(SystemTime::now())?;
                let line = format!(
                    "{ts}\tdiskm-git-temp\t{event}\t{}\t{}\t{digest}\t{stage}\n",
                    m.blocks() / 2,
                    p.display()
                );
                scratch_target::flush_audit(&mut Some((log.clone(), line)), false)
            };
            audit("prepare")?;
            let outcome = tx::remove_exact(
                &pack,
                identity,
                tx::BatchItem {
                    relative: Path::new(name),
                    expected: id,
                    stage_name: stage.as_ref(),
                    expected_sha256: Some(&digest),
                },
                None,
                |_| Ok(()),
            )?;
            if let tx::Outcome::Removed {
                allocated_bytes, ..
            } = outcome
            {
                removed += allocated_bytes;
                audit("remove")?;
            }
            row["outcome"] = json!(outcome);
        }
        entries.push(row);
    }
    Ok(json!({"clean":manifest.is_some(),"entries":entries,"removed_bytes":removed}))
}
