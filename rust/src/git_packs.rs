//! Inventory and safely remove Git's abandoned temporary pack files.
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

fn candidate(path: &Path, pack: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(suffix) = name.strip_prefix("tmp_pack_") else {
        return false;
    };
    suffix.len() == 6
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        && path.parent() == Some(pack)
}

fn inventory(repo: &Path) -> io::Result<Vec<PathBuf>> {
    let git = repo.join(".git");
    let objects = git.join("objects");
    let pack = objects.join("pack");
    for path in [&git, &objects, &pack] {
        let m = fs::symlink_metadata(path)?;
        if !m.is_dir() || m.file_type().is_symlink() {
            return Err(io::Error::other(
                "Git object path contains a symlink or is not a directory",
            ));
        }
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(&pack)? {
        let path = entry?.path();
        if candidate(&path, &pack) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn run_git(repo: &Path, args: &[&str]) -> io::Result<()> {
    let result = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other("Git integrity check failed"));
    }
    Ok(())
}

fn locks(repo: &Path) -> io::Result<bool> {
    let pack = repo.join(".git/objects/pack");
    for entry in fs::read_dir(&pack)? {
        if entry?.file_name().to_string_lossy().ends_with(".lock") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn no_writer(path: &Path) -> io::Result<bool> {
    crate::scratch_file_transaction::open_paths_any(&[path]).map(|open| !open)
}

/// Back up stale temporary pack files to a private bucket, then remove only
/// individually verified files. Preview mode performs no upload or deletion.
pub fn recover(repo: &Path, bucket: &str, clean: bool) -> io::Result<Value> {
    let repo = repo.canonicalize()?;
    if !repo.join(".git").is_dir() {
        return Err(io::Error::other(
            "expected a repository with a .git directory",
        ));
    }
    let mut rows = Vec::new();
    let mut freed = 0_u64;
    for path in inventory(&repo)? {
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.nlink() != 1 {
            continue;
        }
        let age = SystemTime::now()
            .duration_since(meta.modified()?)
            .unwrap_or_default();
        if age.as_secs() < u64::from(crate::time_windows::resolved_content_floor_hours()) * 3600 {
            continue;
        }
        if locks(&repo)? || !no_writer(&path)? {
            continue;
        }
        run_git(&repo, &["fsck", "--connectivity-only", "--no-reflogs"])?;
        let mut status = "eligible";
        let mut backup_receipt = Value::Null;
        if clean {
            let backup = crate::offload::backup(&path, bucket)?;
            let bytes = backup["size"]
                .as_u64()
                .ok_or_else(|| io::Error::other("backup lacks size"))?;
            backup["uri"]
                .as_str()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| io::Error::other("backup lacks URI"))?;
            backup["generation"]
                .as_str()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| io::Error::other("backup lacks generation"))?;
            backup_receipt = backup;
            if bytes != meta.len() {
                return Err(io::Error::other("backup size differs from source"));
            }
            if locks(&repo)? || !no_writer(&path)? {
                continue;
            }
            run_git(&repo, &["fsck", "--connectivity-only", "--no-reflogs"])?;
            let now = fs::symlink_metadata(&path)?;
            if now.dev() != meta.dev()
                || now.ino() != meta.ino()
                || now.len() != meta.len()
                || now.modified()? != meta.modified()?
            {
                return Err(io::Error::other("source changed during backup"));
            }
            fs::remove_file(&path)?;
            let log = crate::scratch_target::deletion_log_path()?;
            if let Some(parent) = log.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(log)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("deletion log must be a regular file"));
            }
            writeln!(
                file,
                "{}\tdiskm-git-temp-pack\tremove\t{}\t{}\t{}\t{}",
                crate::job_receipt::timestamp(SystemTime::now())?,
                bytes,
                path.display(),
                backup_receipt["uri"].as_str().unwrap_or(""),
                backup_receipt["generation"].as_str().unwrap_or("")
            )?;
            status = "removed";
            freed += bytes;
        }
        rows.push(
            json!({"path":path,"bytes":meta.len(),"backup":backup_receipt,"status":status}),
        );
    }
    Ok(
        json!({"root":repo,"clean":clean,"minimum_age_hours":crate::time_windows::resolved_content_floor_hours(),"freed_bytes":freed,"files":rows}),
    )
}

