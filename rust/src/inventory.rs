//! Read-only filesystem facts for model-assisted disk review.

use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const LARGE_FILE: u64 = 100 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Facts {
    pub(crate) apparent: u64,
    pub(crate) allocated: u64,
    pub(crate) shared_hardlink_bytes: u64,
    pub(crate) shared_hardlinks: bool,
    pub(crate) shared_hardlink_inodes: BTreeMap<(u64,u64),u64>,
    pub(crate) writable_entries: bool,
    pub(crate) unsafe_entries: bool,
    pub(crate) newest_data: Option<i64>,
    pub(crate) newest_data_ns: Option<i64>,
    pub(crate) newest_directory_ns: Option<i64>,
    pub(crate) newest_git: Option<i64>,
    pub(crate) newest_directory: Option<i64>,
    pub(crate) incomplete: bool,
}

fn emit(value: serde_json::Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    out.write_all(b"\n")
}

fn newest(slot: &mut Option<i64>, value: i64) {
    *slot = Some(slot.map_or(value, |old| old.max(value)));
}

fn row(kind: &str, path: &Path, meta: &fs::Metadata, facts: &Facts) -> serde_json::Value {
    json!({
        "schema_version": 1,
        "kind": kind,
        "path": path.to_string_lossy(),
        "device": meta.dev(),
        "inode": meta.ino(),
        "hard_links": meta.nlink(),
        "apparent_bytes": facts.apparent,
        "allocated_bytes": facts.allocated,
        "mtime_unix_seconds": meta.mtime(),
        "newest_data_mtime_unix_seconds": facts.newest_data,
        "newest_git_admin_mtime_unix_seconds": facts.newest_git,
        "newest_directory_mtime_unix_seconds": facts.newest_directory,
        "git_marker": "none",
        "incomplete": facts.incomplete,
        "error": null
    })
}

fn error_row(path: &Path, error: &io::Error) -> io::Result<()> {
    emit(json!({
        "schema_version": 1, "kind": "error", "path": path.to_string_lossy(),
        "incomplete": true, "error": error.to_string()
    }))
}

fn walk(
    path: &Path,
    device: u64,
    all_files: bool,
    explicit_file: bool,
    links: &mut HashSet<(u64, u64)>,
    emit_rows: bool,
    force_data: bool,
) -> io::Result<Facts> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) => {
            if emit_rows { error_row(path, &error)?; }
            return Ok(Facts {
                incomplete: true,
                ..Facts::default()
            });
        }
    };
    if path.to_str().is_none() {
        if emit_rows { error_row(
            path,
            &io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 path, display only"),
        )?; }
        return Ok(Facts {
            incomplete: true,
            ..Facts::default()
        });
    }
    if meta.dev() != device {
        if emit_rows { emit(
            json!({"schema_version":1,"kind":"mount_boundary","path":path.to_string_lossy(),"device":meta.dev(),"incomplete":true}),
        )?; }
        return Ok(Facts {
            incomplete: true,
            ..Facts::default()
        });
    }
    let link = meta.file_type().is_symlink();
    if meta.is_file() || link {
        let admin = !force_data && path.components().any(|part| part.as_os_str() == ".git");
        let mut facts = Facts {
            apparent: meta.len(),
            ..Facts::default()
        };
        facts.shared_hardlinks = meta.nlink() > 1;
        facts.unsafe_entries = link;
        facts.writable_entries = force_data && meta.mode() & 0o222 != 0;
        if meta.nlink() <= 1 || links.insert((meta.dev(), meta.ino())) {
            facts.allocated = meta.blocks().saturating_mul(512);
            if meta.nlink() > 1 {
                facts.shared_hardlink_bytes = facts.allocated;
                if force_data { facts.shared_hardlink_inodes.insert((meta.dev(),meta.ino()),facts.allocated); }
            }
        }
        if admin {
            newest(&mut facts.newest_git, meta.mtime());
        } else {
            newest(&mut facts.newest_data, meta.mtime());
            newest(&mut facts.newest_data_ns, meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec()));
        }
        if emit_rows {
            if link { emit(row("symlink", path, &meta, &facts))?; }
            else if explicit_file || all_files || meta.len() >= LARGE_FILE {
                emit(row("file", path, &meta, &facts))?;
            }
        }
        return Ok(facts);
    }
    if !meta.is_dir() {
        if emit_rows { emit(row("other", path, &meta, &Facts::default()))?; }
        return Ok(Facts { incomplete: force_data, unsafe_entries: true, ..Facts::default() });
    }

    let mut facts = Facts {
        apparent: meta.len(),
        allocated: meta.blocks().saturating_mul(512),
        writable_entries: force_data && meta.mode() & 0o222 != 0,
        ..Facts::default()
    };
    if !force_data && path.components().any(|part| part.as_os_str() == ".git") {
        facts.newest_git = Some(meta.mtime());
    } else {
        facts.newest_directory = Some(meta.mtime());
        facts.newest_directory_ns = Some(meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec()));
    }
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => {
            if emit_rows { error_row(path, &error)?; }
            facts.incomplete = true;
            if emit_rows { emit(row("directory", path, &meta, &facts))?; }
            return Ok(facts);
        }
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => children.push(entry.path()),
            Err(error) => {
                if emit_rows { error_row(path, &error)?; }
                facts.incomplete = true;
            }
        }
    }
    children.sort();
    for child in children {
        let child_facts = walk(&child, device, all_files, false, links, emit_rows, force_data)?;
        facts.apparent = facts.apparent.saturating_add(child_facts.apparent);
        facts.allocated = facts.allocated.saturating_add(child_facts.allocated);
        facts.shared_hardlink_bytes = facts.shared_hardlink_bytes.saturating_add(child_facts.shared_hardlink_bytes);
        facts.shared_hardlinks |= child_facts.shared_hardlinks;
        facts.shared_hardlink_inodes.extend(child_facts.shared_hardlink_inodes);
        facts.writable_entries |= child_facts.writable_entries;
        facts.unsafe_entries |= child_facts.unsafe_entries;
        facts.incomplete |= child_facts.incomplete;
        facts.newest_directory = facts.newest_directory.max(child_facts.newest_directory);
        facts.newest_data_ns=facts.newest_data_ns.max(child_facts.newest_data_ns);
        facts.newest_directory_ns=facts.newest_directory_ns.max(child_facts.newest_directory_ns);
        if let Some(value) = child_facts.newest_data {
            newest(&mut facts.newest_data, value);
        }
        if let Some(value) = child_facts.newest_git {
            newest(&mut facts.newest_git, value);
        }
    }
    let mut value = row("directory", path, &meta, &facts);
    let marker = match fs::symlink_metadata(path.join(".git")) {
        Ok(git) if git.is_file() => "worktree_file",
        Ok(git) if git.is_dir() => "repository_directory",
        _ => "none",
    };
    value["git_marker"] = json!(marker);
    if emit_rows { emit(value)?; }
    Ok(facts)
}

/// Measure one cache version using the same filesystem walker, treating its
/// immutable payloads as content even when stored below the repository's .git.
pub(crate) fn measure(path: &Path) -> io::Result<Facts> {
    let meta = fs::symlink_metadata(path)?;
    walk(path, meta.dev(), true, false, &mut HashSet::new(), false, true)
}

/// Emit a complete read-only JSONL inventory for each supplied root.
/// Args are paths, optionally preceded by `--files` to emit every regular file.
pub fn run(args: Vec<OsString>) -> Result<(), String> {
    let mut all_files = false;
    let paths: Vec<PathBuf> = args
        .into_iter()
        .filter_map(|arg| {
            if arg == "--files" {
                all_files = true;
                None
            } else {
                Some(PathBuf::from(arg))
            }
        })
        .collect();
    if paths.is_empty() {
        return Err("inventory requires at least one root".into());
    }
    let mut links = HashSet::new();
    let mut incomplete = false;
    for path in paths {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                error_row(&path, &error).map_err(|e| e.to_string())?;
                incomplete = true;
                continue;
            }
        };
        let explicit_file = meta.is_file();
        incomplete |= walk(&path, meta.dev(), all_files, explicit_file, &mut links, true, false)
            .map_err(|error| error.to_string())?
            .incomplete;
    }
    if incomplete {
        Err("inventory incomplete; see error and mount_boundary rows".into())
    } else {
        Ok(())
    }
}
