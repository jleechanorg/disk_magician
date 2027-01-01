use serde_json::json;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
const LARGE: u64 = 100 * 1024 * 1024;
#[derive(Default)]
struct Facts {
    apparent: u64,
    allocated: u64,
    data: Option<i64>,
    git: Option<i64>,
    directory: Option<i64>,
    incomplete: bool,
}
fn emit(v: serde_json::Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &v)?;
    out.write_all(b"\n")
}
fn max(slot: &mut Option<i64>, value: Option<i64>) {
    if let Some(v) = value {
        *slot = Some(slot.map_or(v, |o| o.max(v)));
    }
}
fn error_row(path: &Path, e: &io::Error) -> io::Result<()> {
    emit(
        json!({"schema_version":1,"kind":"error","path":path.to_string_lossy(),"incomplete":true,"error":e.to_string()}),
    )
}
fn row(kind: &str, path: &Path, m: &fs::Metadata, f: &Facts) -> serde_json::Value {
    json!({"schema_version":1,"kind":kind,"path":path.to_string_lossy(),"device":m.dev(),"inode":m.ino(),"hard_links":m.nlink(),"apparent_bytes":f.apparent,"allocated_bytes":f.allocated,"mtime_unix_seconds":m.mtime(),"newest_data_mtime_unix_seconds":f.data,"newest_git_admin_mtime_unix_seconds":f.git,"newest_directory_mtime_unix_seconds":f.directory,"git_marker":"none","incomplete":f.incomplete,"error":null})
}
fn walk(
    path: &Path,
    device: u64,
    all: bool,
    explicit: bool,
    links: &mut HashSet<(u64, u64)>,
) -> io::Result<Facts> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            error_row(path, &e)?;
            return Ok(Facts {
                incomplete: true,
                ..Default::default()
            });
        }
    };
    if path.to_str().is_none() {
        error_row(
            path,
            &io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 path, display only"),
        )?;
        return Ok(Facts {
            incomplete: true,
            ..Default::default()
        });
    }
    if meta.dev() != device {
        emit(
            json!({"schema_version":1,"kind":"mount_boundary","path":path.to_string_lossy(),"device":meta.dev(),"incomplete":true}),
        )?;
        return Ok(Facts {
            incomplete: true,
            ..Default::default()
        });
    }
    let link = meta.file_type().is_symlink();
    if meta.is_file() || link {
        let admin = path.components().any(|p| p.as_os_str() == ".git");
        let mut f = Facts {
            apparent: meta.len(),
            ..Default::default()
        };
        if meta.nlink() <= 1 || links.insert((meta.dev(), meta.ino())) {
            f.allocated = meta.blocks().saturating_mul(512);
        }
        if admin {
            max(&mut f.git, Some(meta.mtime()));
        } else {
            max(&mut f.data, Some(meta.mtime()));
        }
        if link {
            emit(row("symlink", path, &meta, &f))?;
        } else if explicit || all || meta.len() >= LARGE {
            emit(row("file", path, &meta, &f))?;
        }
        return Ok(f);
    }
    if !meta.is_dir() {
        emit(row("other", path, &meta, &Facts::default()))?;
        return Ok(Facts::default());
    }
    let mut f = Facts {
        apparent: meta.len(),
        allocated: meta.blocks().saturating_mul(512),
        ..Default::default()
    };
    if path.components().any(|p| p.as_os_str() == ".git") {
        f.git = Some(meta.mtime());
    } else {
        f.directory = Some(meta.mtime());
    }
    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(e) => {
            error_row(path, &e)?;
            f.incomplete = true;
            emit(row("directory", path, &meta, &f))?;
            return Ok(f);
        }
    };
    let mut kids: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => kids.push(e.path()),
            Err(e) => {
                error_row(path, &e)?;
                f.incomplete = true;
            }
        }
    }
    kids.sort();
    for kid in kids {
        let c = walk(&kid, device, all, false, links)?;
        f.apparent = f.apparent.saturating_add(c.apparent);
        f.allocated = f.allocated.saturating_add(c.allocated);
        f.incomplete |= c.incomplete;
        max(&mut f.directory, c.directory);
        max(&mut f.data, c.data);
        max(&mut f.git, c.git);
    }
    let mut value = row("directory", path, &meta, &f);
    value["git_marker"] = json!(match fs::symlink_metadata(path.join(".git")) {
        Ok(g) if g.is_file() => "worktree_file",
        Ok(g) if g.is_dir() => "repository_directory",
        _ => "none",
    });
    emit(value)?;
    Ok(f)
}
pub fn run(args: Vec<OsString>) -> Result<(), String> {
    let (mut all, mut paths) = (false, Vec::new());
    for arg in args {
        if arg == "--files" {
            all = true;
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    if paths.is_empty() {
        return Err("inventory requires at least one root".into());
    }
    let (mut links, mut incomplete) = (HashSet::new(), false);
    for path in paths {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                error_row(&path, &e).map_err(|x| x.to_string())?;
                incomplete = true;
                continue;
            }
        };
        incomplete |= walk(&path, meta.dev(), all, meta.is_file(), &mut links)
            .map_err(|e| e.to_string())?
            .incomplete;
    }
    if incomplete {
        Err("inventory incomplete; see error and mount_boundary rows".into())
    } else {
        Ok(())
    }
}
