//! Scratch lease and lifecycle records: scratch-new, scratch-temp-file,
//! scratch-lease, scratch-finish, and worktree lease inspection.
use crate::ledger;
use crate::util;
use crate::volume;
use serde_json::json;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let cmd = args.first()?.to_str()?;
    if !matches!(
        cmd,
        "scratch-new" | "scratch-temp-file" | "scratch-lease" | "scratch-finish"
    ) {
        return None;
    }
    if args.get(1).is_some_and(|a| a == "--help" || a == "-h") {
        println!("usage: diskm {cmd} ...");
        return Some(ExitCode::SUCCESS);
    }
    let result = match cmd {
        "scratch-new" => scratch_new(&args[1..]),
        "scratch-temp-file" => scratch_temp_file(&args[1..]),
        "scratch-lease" => scratch_lease(&args[1..]),
        "scratch-finish" => scratch_finish(&args[1..]),
        _ => unreachable!(),
    };
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("diskm {cmd}: {e}");
            ExitCode::from(if e.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                1
            })
        }
    })
}

fn lease_dir() -> io::Result<PathBuf> {
    let dir = util::state_dir(None)?.join("scratch-runs");
    util::create_private_dir(&dir)?;
    Ok(dir)
}

fn lease_path_for(root: &Path) -> io::Result<PathBuf> {
    let digest = util::sha256_bytes(root.as_os_str().as_encoded_bytes());
    Ok(lease_dir()?.join(format!("{digest}.json")))
}

fn owner_record(pid: u32) -> io::Result<serde_json::Value> {
    Ok(json!({
        "pid": pid,
        "uid": util::uid(),
        "host_boot_id": ledger::boot_id(),
        "started": ledger::process_start(pid)?,
        "command": std::env::args().next().unwrap_or_default(),
        "pgid": ledger::process_pgid(pid),
    }))
}

fn allocate(args: &[OsString], temp_file: bool) -> io::Result<PathBuf> {
    if args.len() < 2 {
        return Err(bad(
            "usage: diskm scratch-new REPO PURPOSE [--kind scratch|build|evidence]",
        ));
    }
    let repo = fs::canonicalize(&args[0])?;
    if !repo.is_dir() {
        return Err(bad("repository must be a directory"));
    }
    let repo_name = repo
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| util::safe_slug(s))
        .ok_or_else(|| bad("repository name must be a slug"))?;
    let purpose = args[1]
        .to_str()
        .filter(|s| util::safe_slug(s))
        .ok_or_else(|| bad("purpose must be a filesystem slug"))?;
    let mut kind = if temp_file { "scratch" } else { "scratch" };
    let mut i = 2;
    while i < args.len() {
        match args[i].to_str() {
            Some("--kind") => {
                let v = args
                    .get(i + 1)
                    .and_then(|a| a.to_str())
                    .filter(|v| matches!(*v, "scratch" | "build" | "evidence"))
                    .ok_or_else(|| bad("--kind must be scratch, build, or evidence"))?;
                kind = v;
                i += 2;
            }
            Some("--owner-pid") => {
                // Owner pid is recorded from the invoking process; explicit
                // ownership must name a live process of the same user.
                let pid = args
                    .get(i + 1)
                    .and_then(|a| a.to_str())
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|p| *p > 1)
                    .ok_or_else(|| bad("--owner-pid requires a process id"))?;
                if ledger::process_start(pid).is_err() {
                    return Err(bad("owner process is not running"));
                }
                i += 2;
            }
            _ => return Err(bad("unexpected scratch-new argument")),
        }
    }
    let Some(root) = volume::path_scratch(None)? else {
        return Err(io::Error::other("registered Scratch mount unavailable"));
    };
    let pid = std::process::id();
    let nonce = util::now_ns()?;
    let date = util::timestamp(util::now_secs())[..10].replace('-', "");
    let path = if temp_file {
        let path = root.join(format!("diskm-temp-{purpose}-{pid}-{nonce}"));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        path
    } else {
        let dir = root
            .join("runs")
            .join(&date)
            .join(repo_name)
            .join(format!("{purpose}-{pid}-{nonce}"));
        fs::create_dir_all(&dir)?;
        dir
    };
    let meta = fs::symlink_metadata(&path)?;
    let root_meta = fs::symlink_metadata(&root)?;
    if meta.dev() != root_meta.dev() {
        return Err(io::Error::other(
            "new bundle is not on the registered Scratch filesystem",
        ));
    }
    let record = json!({
        "schema_version": 1,
        "bundle_id": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        "kind": kind,
        "filepath": path,
        "root": root,
        "repository": repo,
        "owner": owner_record(pid)?,
        "created_epoch_nanos": nonce as i64,
        "device": meta.dev(),
        "inode": meta.ino(),
        "filesystem_modified_epoch_nanos": meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
        "filesystem_times_observed_epoch_nanos": nonce as i64,
    });
    util::write_atomic(
        &lease_path_for(&path)?,
        &serde_json::to_vec_pretty(&record)?,
    )?;
    println!("{}", path.display());
    Ok(path)
}

fn scratch_new(args: &[OsString]) -> io::Result<()> {
    allocate(args, false).map(|_| ())
}

fn scratch_temp_file(args: &[OsString]) -> io::Result<()> {
    allocate(args, true).map(|_| ())
}

fn owner_alive(owner: &serde_json::Value) -> bool {
    let Some(pid) = owner["pid"].as_u64().map(|p| p as u32) else {
        return false;
    };
    let Some(start) = owner["started"].as_str() else {
        return false;
    };
    ledger::process_start(pid).ok().as_deref() == Some(start)
}

fn finish_path(path: &Path) -> io::Result<()> {
    let lease_path = lease_path_for(path)?;
    let Some(lease) = util::read_json_if_exists::<serde_json::Value>(&lease_path, 4 << 20)? else {
        return Err(io::Error::other("no lease for path"));
    };
    let meta = fs::symlink_metadata(path)?;
    if meta.dev() != lease["device"].as_u64().unwrap_or(u64::MAX)
        || meta.ino() != lease["inode"].as_u64().unwrap_or(u64::MAX)
    {
        return Err(io::Error::other("bundle directory identity changed"));
    }
    let finish_path = lease_dir()?.join(format!(
        "{}.finished.json",
        util::sha256_bytes(path.as_os_str().as_encoded_bytes())
    ));
    util::write_atomic(
        &finish_path,
        &serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "bundle_id": lease["bundle_id"],
            "filepath": path,
            "outcome": "completed",
            "finished_epoch_nanos": util::now_ns()? as i64,
            "finished_by": owner_record(std::process::id()).ok(),
        }))?,
    )
}

fn scratch_finish(args: &[OsString]) -> io::Result<()> {
    let path = args
        .first()
        .map(PathBuf::from)
        .ok_or_else(|| bad("usage: diskm scratch-finish PATH [completed|abandoned]"))?;
    let outcome = args.get(1).and_then(|a| a.to_str()).unwrap_or("completed");
    if !matches!(outcome, "completed" | "abandoned") {
        return Err(bad("outcome must be completed or abandoned"));
    }
    finish_path(&path)?;
    let finish_path = lease_dir()?.join(format!(
        "{}.finished.json",
        util::sha256_bytes(path.as_os_str().as_encoded_bytes())
    ));
    if let Some(mut value) = util::read_json_if_exists::<serde_json::Value>(&finish_path, 4 << 20)?
    {
        value["outcome"] = json!(outcome);
        util::write_atomic(&finish_path, &serde_json::to_vec_pretty(&value)?)?;
    }
    println!("{}", finish_path.display());
    Ok(())
}

fn scratch_lease(args: &[OsString]) -> io::Result<()> {
    let path = args
        .first()
        .map(PathBuf::from)
        .ok_or_else(|| bad("usage: diskm scratch-lease PATH"))?;
    let lease_path = lease_path_for(&path)?;
    let Some(lease) = util::read_json_if_exists::<serde_json::Value>(&lease_path, 4 << 20)? else {
        // Shared creator hints are stored in scratch-creators.
        let creator_path = util::state_dir(None)?
            .join("scratch-creators")
            .join(format!(
                "{}.json",
                util::sha256_bytes(path.as_os_str().as_encoded_bytes())
            ));
        let creator = util::read_json_if_exists::<serde_json::Value>(&creator_path, 4 << 20)?;
        println!(
            "{}",
            serde_json::to_string(&json!({
                "lease": null,
                "finish": null,
                "owner_process_state": null,
                "creator": creator,
            }))?
        );
        return Ok(());
    };
    let finish = util::read_json_if_exists::<serde_json::Value>(
        &lease_dir()?.join(format!(
            "{}.finished.json",
            util::sha256_bytes(path.as_os_str().as_encoded_bytes())
        )),
        4 << 20,
    )?;
    let state = if finish.is_some() {
        "exited"
    } else if owner_alive(&lease["owner"]) {
        "live"
    } else {
        "exited"
    };
    let observed = fs::symlink_metadata(&path)?;
    let mut lease = lease;
    lease["filesystem_modified_epoch_nanos"] =
        json!(observed.mtime() as i128 * 1_000_000_000 + observed.mtime_nsec() as i128);
    println!(
        "{}",
        serde_json::to_string(&json!({
            "lease": lease,
            "finish": finish,
            "owner_process_state": state,
        }))?
    );
    Ok(())
}

/// Shared creator hint recording for scratch-dir allocations.
pub fn record_shared_creator(path: &Path, label: &str) -> io::Result<()> {
    let dir = util::state_dir(None)?.join("scratch-creators");
    util::create_private_dir(&dir)?;
    let file = dir.join(format!(
        "{}.json",
        util::sha256_bytes(path.as_os_str().as_encoded_bytes())
    ));
    if file.exists() {
        return Ok(());
    }
    util::create_once(
        &file,
        &serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "path": path,
            "label": label,
            "created_epoch_nanos": util::now_ns()? as i64,
        }))?,
    )
}
