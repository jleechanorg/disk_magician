use anyhow::{ensure, Context, Result};
use clap::Parser;
use rustix::fs::{mkdirat, openat, Mode, OFlags};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};
#[path = "cleanup.rs"]
mod cleanup;
#[path = "run.rs"]
mod run;

#[derive(Parser)]
#[command(name = "diskm")]
enum Action {
    /// Stream filesystem facts as JSON Lines.
    Inventory {
        #[arg(required = true)]
        roots: Vec<PathBuf>,
        #[arg(long)]
        files: bool,
    },
    /// Print the operator review skill.
    Review,
    /// Resolve the registered Scratch mount or verify its exact path.
    Volume { operation: String, value: PathBuf },
    /// Resolve Scratch and optionally create a contained directory.
    ScratchDir { subpath: Option<PathBuf> },
    /// Create one private file for a small standalone output.
    ScratchTempFile { repo: PathBuf, purpose: String },
    /// Launch a job with a shared reservation and measured output budget.
    Run(run::Job),
    /// Sweep declared single-artifact builds under Scratch/runs-v2.
    Cleanup(cleanup::Sweep),
}
pub fn dispatch() -> Result<u8> {
    let action = Action::try_parse().unwrap_or_else(|e| {
        if e.kind() == clap::error::ErrorKind::InvalidSubcommand {
            eprintln!("unknown command");
        }
        e.exit()
    });
    match action {
        Action::Inventory { roots, files } => crate::inventory::run(roots, files),
        Action::Review => {
            print!("{}", include_str!("../../.agents/skills/diskm/SKILL.md"));
            Ok(0)
        }
        Action::Run(job) => job.launch(),
        Action::Cleanup(sweep) => sweep.execute(),
        request => resolve(request),
    }
}
fn resolve(request: Action) -> Result<u8> {
    let Ok((mut root, _)) = scratch() else {
        return Ok(75);
    };
    match request {
        Action::Volume { operation, value } => {
            if operation == "verify-mount" {
                return Ok(if value == root { 0 } else { 75 });
            }
            let valid = operation == "path" && value == Path::new("scratch");
            ensure!(valid, "unknown volume");
        }
        Action::ScratchDir { subpath } => {
            let path = subpath.unwrap_or_else(|| PathBuf::from("."));
            ensure!(!path.as_os_str().is_empty(), "empty path");
            let mut fd = File::open(&root)?;
            for part in path
                .components()
                .filter(|p| *p != std::path::Component::CurDir)
            {
                let std::path::Component::Normal(name) = part else {
                    anyhow::bail!("invalid path")
                };
                match mkdirat(&fd, name, Mode::RWXU) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY;
                let child = File::from(openat(&fd, name, flags, Mode::empty())?);
                let dev = fd.metadata()?.dev();
                ensure!(child.metadata()?.dev() == dev, "mount boundary");
                fd = child;
                root.push(name);
            }
        }
        Action::ScratchTempFile { repo, purpose } => {
            validate(&repo, &purpose)?;
            root = directory(&root.join("temp-v2"))?.join(format!("{purpose}-{}", now()));
            create(&root)?;
        }
        _ => unreachable!(),
    }
    println!("{}", root.display());
    Ok(0)
}
fn validate(repo: &Path, purpose: &str) -> Result<()> {
    let valid = !purpose.is_empty() && !purpose.contains(['/', '\n', '\r']);
    ensure!(repo.is_dir() && valid, "invalid repo or purpose");
    Ok(())
}
fn open(path: &Path, flags: OFlags) -> Result<File> {
    let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    Ok(rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR)?.into())
}
fn create(path: &Path) -> Result<File> {
    open(path, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)
}
fn now() -> u128 {
    UNIX_EPOCH.elapsed().unwrap().as_nanos()
}
fn setting(key: &str, suffix: &str) -> PathBuf {
    env::var_os(key)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(suffix))
}
fn state() -> PathBuf {
    setting("DISK_MAGICIAN_STATE_DIR", ".disk_magician_state")
}
fn private(m: &fs::Metadata) -> bool {
    m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
}
fn directory(p: &Path) -> Result<PathBuf> {
    let mut dirs = fs::DirBuilder::new();
    dirs.mode(0o700).recursive(true).create(p)?;
    let m = fs::symlink_metadata(p)?;
    ensure!(
        m.is_dir() && private(&m) && p.canonicalize()? == p,
        "unsafe directory {p:?}"
    );
    Ok(p.into())
}
fn file(p: &Path, flags: OFlags) -> Result<File> {
    let f = open(p, flags)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && private(&m),
        "unsafe file {p:?}"
    );
    Ok(f)
}
fn read(p: &Path) -> Result<Value> {
    Ok(serde_json::from_reader(file(p, OFlags::RDONLY)?)?)
}
fn optional(p: &Path, missing: Value) -> Result<Value> {
    if p.try_exists()? {
        read(p)
    } else {
        Ok(missing)
    }
}
fn save(p: &Path, v: &Value) -> Result<()> {
    let tmp = p.with_extension(format!("{}-{}.tmp", std::process::id(), now()));
    let f = create(&tmp)?;
    serde_json::to_writer(&f, v)?;
    f.sync_all()?;
    fs::rename(tmp, p)?;
    File::open(p.parent().unwrap())?.sync_all()?;
    Ok(())
}
fn lock(p: &Path, flags: i32) -> Result<File> {
    let f = file(p, OFlags::RDWR | OFlags::CREATE)?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | flags) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(f)
}
fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.env("LC_ALL", "C").output()?;
    ensure!(out.status.success(), "probe failed: {cmd:?}");
    Ok(String::from_utf8(out.stdout)?)
}
fn scratch() -> Result<(PathBuf, PathBuf)> {
    let cfg = setting("DISK_MAGICIAN_CONFIG", ".config/disk-magician/config.json");
    let config: Value = serde_json::from_reader(File::open(cfg)?)?;
    let reg = read(&state().join("volumes/registry.json"))?;
    let s = &reg["volumes"]["scratch"];
    let p = Path::new(s["mountpoint"].as_str().context("no Scratch")?);
    ensure!(
        reg["schema_version"] == 1
            && s["state"] == "active"
            && s["quota_bytes"].as_u64().unwrap_or(0) > 0
            && s["mountpoint"] == config["volumes"]["classes"]["scratch"]["mountpoint"],
        "Scratch registry mismatch"
    );
    let volume = s["volume_root"].as_str().map(Path::new).unwrap_or(p);
    ensure!(
        p.is_dir()
            && p.canonicalize()? == p
            && p.starts_with(volume)
            && volume.metadata()?.dev() == p.metadata()?.dev()
            && volume.parent().context("invalid mount")?.metadata()?.dev() != p.metadata()?.dev(),
        "Scratch unmounted"
    );
    #[cfg(target_os = "linux")]
    let backing = {
        let dev = p.metadata()?.dev();
        let (major, minor) = (libc::major(dev), libc::minor(dev));
        let sys = format!("/sys/dev/block/{major}:{minor}/loop/backing_file");
        let actual = PathBuf::from(fs::read_to_string(sys)?.trim_end());
        ensure!(s["image_path"] == json!(actual), "wrong loop image");
        actual
    };
    #[cfg(target_os = "macos")]
    let backing = match s["image_path"].as_str() {
        Some(image) => PathBuf::from(image),
        None => {
            let info = output(Command::new("diskutil").arg("info").arg(volume))?;
            let uuid = s["uuid"].as_str().context("APFS uuid")?;
            ensure!(
                info.lines()
                    .any(|l| l.trim().starts_with("Volume UUID:") && l.ends_with(uuid)),
                "APFS mismatch"
            );
            PathBuf::from("/System/Volumes/Data")
        }
    };
    Ok((p.into(), backing.canonicalize()?))
}
fn field(row: &str, n: usize) -> Result<&str> {
    row.split_whitespace()
        .nth(n)
        .context("invalid probe output")
}
fn free(p: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(p)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}
fn identity(path: &Path) -> Result<Value> {
    let m = fs::symlink_metadata(path)?;
    ensure!(m.is_dir() && path.canonicalize()? == path, "invalid unit");
    Ok(json!([m.dev(), m.ino()]))
}

fn artifact_key(f: &File) -> Result<Value> {
    let m = f.metadata()?;
    Ok(json!([m.dev(), m.ino(), m.created()?]))
}
