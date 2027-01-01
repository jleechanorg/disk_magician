use serde_json::json;
use std::collections::HashSet;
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
fn error_row(path: &Path, e: &io::Error) -> io::Result<()> {
    emit(
        json!({"schema_version":1,"kind":"error","path":path.to_string_lossy(),"incomplete":true,"error":e.to_string()}),
    )
}
fn row(kind: &str, path: &Path, m: &fs::Metadata, f: &Facts) -> serde_json::Value {
    json!({"schema_version":1,"kind":kind,"path":path.to_string_lossy(),
        "device":m.dev(),"inode":m.ino(),"hard_links":m.nlink(),
        "apparent_bytes":f.apparent,"allocated_bytes":f.allocated,
        "mtime_unix_seconds":m.mtime(),"newest_data_mtime_unix_seconds":f.data,
        "newest_git_admin_mtime_unix_seconds":f.git,
        "newest_directory_mtime_unix_seconds":f.directory,
        "git_marker":"none","incomplete":f.incomplete,"error":null})
}
fn walk(
    path: &Path,
    device: Option<u64>,
    all: bool,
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
    if device.is_some_and(|d| meta.dev() != d) {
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
            f.git = Some(meta.mtime());
        } else {
            f.data = Some(meta.mtime());
        }
        if link {
            emit(row("symlink", path, &meta, &f))?;
        } else if device.is_none() || all || meta.len() >= LARGE {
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
    for entry in entries {
        let kid = match entry {
            Ok(e) => e.path(),
            Err(e) => {
                error_row(path, &e)?;
                f.incomplete = true;
                continue;
            }
        };
        let c = walk(&kid, Some(meta.dev()), all, links)?;
        f.apparent = f.apparent.saturating_add(c.apparent);
        f.allocated = f.allocated.saturating_add(c.allocated);
        f.incomplete |= c.incomplete;
        f.directory = f.directory.max(c.directory);
        f.data = f.data.max(c.data);
        f.git = f.git.max(c.git);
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
pub fn run(paths: Vec<PathBuf>, all: bool) -> anyhow::Result<u8> {
    let (mut links, mut incomplete) = (HashSet::new(), false);
    for path in paths {
        incomplete |= walk(&path, None, all, &mut links)?.incomplete;
    }
    anyhow::ensure!(
        !incomplete,
        "inventory incomplete; see error and mount_boundary rows"
    );
    Ok(0)
}
