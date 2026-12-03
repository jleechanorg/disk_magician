//! Exact, owner-reviewed Godot cache candidates outside registered Scratch.

use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Deserialize)]
pub struct Candidate {
    pub path: PathBuf,
    pub source_head: String,
}

pub fn root(home: &Path) -> io::Result<(PathBuf, u64)> {
    let root = home.join("scratch");
    let meta = fs::symlink_metadata(&root)?;
    if !meta.is_dir()
        || meta.file_type().is_symlink()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.dev() != fs::symlink_metadata(home)?.dev()
        || fs::canonicalize(&root)? != root
    {
        return Err(io::Error::other(
            "Wyrm scratch root identity is not verified",
        ));
    }
    Ok((root, meta.dev()))
}

pub fn candidates(home: &Path, root: &Path) -> io::Result<Vec<Candidate>> {
    let config = crate::volume_config::configuration(home)?;
    let Some(entries) = config.get("home_godot_cache_candidates") else {
        return Ok(Vec::new());
    };
    let candidates: Vec<Candidate> =
        serde_json::from_value(entries.clone()).map_err(io::Error::other)?;
    let mut seen = BTreeSet::new();
    for candidate in &candidates {
        let relative = candidate
            .path
            .strip_prefix(root)
            .map_err(|_| io::Error::other("Godot cache is outside ~/scratch"))?;
        if candidate.source_head.len() != 40
            || !candidate.source_head.bytes().all(|b| b.is_ascii_hexdigit())
            || !matches!(relative.components().next(), Some(std::path::Component::Normal(n)) if n.as_bytes().starts_with(b"wyrm-"))
            || !candidate.path.ends_with(".godot/imported")
            || !seen.insert(candidate.path.clone())
        {
            return Err(io::Error::other("invalid Wyrm Godot cache entry"));
        }
    }
    Ok(candidates)
}

pub fn present(candidate: &Candidate, root: &Path) -> bool {
    let Ok(relative) = candidate.path.strip_prefix(root) else {
        return false;
    };
    let mut path = root.to_path_buf();
    for component in relative.components() {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
        }
    }
    true
}

fn git(repo: &Path, args: &[&str], deadline: Instant) -> io::Result<String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Godot cache deadline",
        ));
    }
    let mut command = Command::new("git");
    command.arg("-C").arg(repo).args(args);
    let (status, stdout, _) = crate::scratch_file_transaction::run_capture(
        &mut command,
        None,
        crate::time_windows::GIT_REMOTE_PROBE_TIMEOUT.min(remaining),
    )?;
    if !status.success() {
        return Err(io::Error::other("Godot cache Git check failed"));
    }
    String::from_utf8(stdout).map_err(io::Error::other)
}

fn destinations(lines: &str, project: &Path, repo: &Path, deadline: Instant) -> BTreeSet<String> {
    let mut imports =
        std::collections::BTreeMap::<String, (Option<String>, BTreeSet<String>)>::new();
    for line in lines.lines() {
        let Some((file, rest)) = line.strip_prefix("HEAD:").unwrap_or(line).split_once(':') else {
            continue;
        };
        let Some((_, field)) = rest.split_once(':') else {
            continue;
        };
        let record = imports.entry(file.to_owned()).or_default();
        if let Some(source) = field
            .strip_prefix("source_file=\"res://")
            .and_then(|s| s.split_once('"').map(|(p, _)| p))
        {
            record.0 = Some(source.to_owned());
        }
        if let Some(mut tail) = field.strip_prefix("dest_files=") {
            while let Some(pos) = tail.find("\"res://.godot/imported/") {
                tail = &tail[pos + 1..];
                let Some(end) = tail.find('"') else { break };
                record
                    .1
                    .insert(tail[..end].trim_start_matches("res://").to_owned());
                tail = &tail[end + 1..];
            }
        }
    }
    imports
        .into_iter()
        .filter_map(|(_, (source, outputs))| {
            let source = source?;
            let relative = Path::new(&source);
            if relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return None;
            }
            let path = project.join(relative);
            let meta = fs::symlink_metadata(&path).ok()?;
            if !meta.is_file()
                || meta.file_type().is_symlink()
                || !fs::canonicalize(&path).ok()?.starts_with(project)
            {
                return None;
            }
            let rel = path.strip_prefix(repo).ok()?.to_str()?;
            if git(repo, &["ls-files", "--error-unmatch", "--", rel], deadline).is_err() {
                return None;
            }
            let mut file = fs::File::open(path).ok()?;
            let mut header = [0u8; 44];
            let count = file.read(&mut header).ok()?;
            if header[..count].starts_with(b"version https://git-lfs.github.com/spec/v1") {
                return None;
            }
            Some(outputs)
        })
        .flatten()
        .collect()
}

/// The configured path and source revision are the owner-reviewed cache manifest.
pub fn validate(
    candidate: &Candidate,
    root: &Path,
    device: u64,
    observed: &Path,
    deadline: Instant,
) -> Result<PathBuf, &'static str> {
    let cache = &candidate.path;
    let relative = cache
        .strip_prefix(root)
        .map_err(|_| "kept:outside-wyrm-root")?;
    if !matches!(relative.components().next(), Some(std::path::Component::Normal(name)) if name.as_bytes().starts_with(b"wyrm-"))
        || !cache.ends_with(".godot/imported")
    {
        return Err("kept:wrong-godot-cache-shape");
    }
    let mut ancestor = root.to_path_buf();
    for component in relative
        .components()
        .take(relative.components().count().saturating_sub(1))
    {
        ancestor.push(component);
        let item = fs::symlink_metadata(&ancestor).map_err(|_| "deferred:cache-unavailable")?;
        if item.file_type().is_symlink()
            || item.dev() != device
            || item.uid() != unsafe { libc::geteuid() }
        {
            return Err("kept:cache-ancestor-identity");
        }
    }
    let project = cache
        .parent()
        .and_then(Path::parent)
        .ok_or("kept:wrong-godot-cache-shape")?;
    let content = observed;
    let meta = fs::symlink_metadata(content).map_err(|_| "deferred:cache-unavailable")?;
    let marker = fs::symlink_metadata(project.join("project.godot"))
        .map_err(|_| "kept:source-project-missing")?;
    if !meta.is_dir()
        || meta.file_type().is_symlink()
        || meta.dev() != device
        || !marker.is_file()
        || marker.file_type().is_symlink()
        || marker.dev() != device
        || (content == cache && fs::canonicalize(cache).ok().as_deref() != Some(cache.as_path()))
        || fs::canonicalize(project).ok().as_deref() != Some(project)
    {
        return Err("kept:cache-source-identity");
    }
    let repo = PathBuf::from(
        git(project, &["rev-parse", "--show-toplevel"], deadline)
            .map_err(|_| "deferred:git-source-check")?
            .trim(),
    );
    let wyrm = root.join(
        relative
            .components()
            .next()
            .ok_or("kept:outside-wyrm-root")?,
    );
    if !repo.starts_with(&wyrm) || fs::canonicalize(&repo).ok().as_deref() != Some(repo.as_path()) {
        return Err("kept:source-outside-wyrm-root");
    }
    if git(&repo, &["rev-parse", "HEAD"], deadline)
        .map_err(|_| "deferred:git-source-check")?
        .trim()
        != candidate.source_head
        || !git(
            &repo,
            &["status", "--porcelain", "--untracked-files=normal"],
            deadline,
        )
        .is_ok_and(|status| status.trim().is_empty())
    {
        return Err("kept:source-changed");
    }
    let cache_rel = cache
        .strip_prefix(&repo)
        .map_err(|_| "kept:cache-outside-source")?;
    let cache_rel = cache_rel.to_str().ok_or("kept:non-utf8-source")?;
    let ignore_probe = format!("{cache_rel}/.diskm-cache-probe");
    if git(
        &repo,
        &["check-ignore", "--no-index", "--quiet", "--", &ignore_probe],
        deadline,
    )
    .is_err()
        || !git(&repo, &["ls-files", "--", cache_rel], deadline)
            .is_ok_and(|files| files.trim().is_empty())
    {
        return Err("kept:cache-tracked-or-not-ignored");
    }
    let sidecars = git(
        &repo,
        &[
            "grep",
            "-I",
            "-n",
            "-E",
            "^(source_file|dest_files)=",
            "HEAD",
            "--",
            "*.import",
        ],
        deadline,
    )
    .map_err(|_| "kept:source-import-map-unavailable")?;
    let outputs = destinations(&sidecars, project, &repo, deadline);
    if outputs.is_empty() {
        return Err("kept:source-import-map-empty");
    }
    if crate::scratch_lease::live_cwd_in(&repo).map_err(|_| "deferred:source-use-unavailable")? {
        return Err("deferred:source-in-use");
    }
    if Instant::now() >= deadline {
        return Err("deferred:deadline");
    }
    if crate::scratch_file_transaction::open_paths_any(&[&repo, observed])
        .map_err(|_| "deferred:open-probe")?
    {
        return Err("deferred:source-or-cache-in-use");
    }
    let mut files = 0usize;
    for entry in fs::read_dir(content).map_err(|_| "deferred:cache-unreadable")? {
        let entry = entry.map_err(|_| "deferred:cache-unreadable")?;
        let meta = fs::symlink_metadata(entry.path()).map_err(|_| "deferred:cache-unreadable")?;
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.dev() != device
            || meta.uid() != unsafe { libc::geteuid() }
        {
            return Err("kept:unexpected-cache-entry");
        }
        let name = entry.file_name();
        let name = name.to_str().ok_or("kept:non-utf8-cache")?;
        let matched = name.strip_suffix(".md5").map_or_else(
            || outputs.contains(&format!(".godot/imported/{name}")),
            |stem| outputs.contains(&format!(".godot/imported/{stem}")),
        );
        if !matched {
            return Err("kept:unmatched-import");
        }
        files += 1;
    }
    if files == 0 {
        return Err("kept:empty-cache");
    }
    Ok(repo)
}
