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

impl Candidate {
    fn wyrm_root(&self, root: &Path) -> Option<PathBuf> {
        let rel = self.path.strip_prefix(root).ok()?;
        let mut components = rel.components();
        let first = components.next()?;
        if !matches!(first, std::path::Component::Normal(n) if n.as_bytes().starts_with(b"wyrm-"))
            || !components.all(|c| matches!(c, std::path::Component::Normal(_)))
            || !rel.ends_with(".godot/imported")
        {
            return None;
        }
        Some(root.join(first))
    }
}

pub fn root(home: &Path) -> io::Result<(PathBuf, u64)> {
    let root = home.join("scratch");
    let meta = fs::symlink_metadata(&root)?;
    if !meta.is_dir()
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

pub fn candidates(root: &Path) -> io::Result<Vec<Candidate>> {
    let home = root
        .parent()
        .ok_or_else(|| io::Error::other("missing home directory"))?;
    let config = crate::volume_config::configuration(home)?;
    let Some(entries) = config.get("home_godot_cache_candidates") else {
        return Ok(Vec::new());
    };
    let candidates: Vec<Candidate> =
        serde_json::from_value(entries.clone()).map_err(io::Error::other)?;
    let mut seen = BTreeSet::new();
    for candidate in &candidates {
        if candidate.source_head.len() != 40
            || !candidate.source_head.bytes().all(|b| b.is_ascii_hexdigit())
            || candidate.wyrm_root(root).is_none()
            || !seen.insert(candidate.path.clone())
        {
            return Err(io::Error::other("invalid Wyrm Godot cache entry"));
        }
    }
    Ok(candidates)
}

pub fn present(candidate: &Candidate, root: &Path) -> bool {
    // A missing leaf is normal after cleanup. Keep broken symlink ancestors visible for inspection.
    match fs::symlink_metadata(&candidate.path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => candidate
            .path
            .ancestors()
            .skip(1)
            .take_while(|p| *p != root)
            .any(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink())),
        _ => true,
    }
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

/// Each block is one tracked .import file from git grep --heading --break.
fn destinations(
    lines: &str,
    project: &Path,
    repo: &Path,
    tracked: &BTreeSet<&str>,
) -> BTreeSet<String> {
    let mut outputs = BTreeSet::new();
    for block in lines.trim_end().split("\n\n") {
        let mut fields = block.lines();
        let Some(sidecar) = fields.next().and_then(|s| s.strip_prefix("HEAD:")) else {
            continue;
        };
        let sidecar = repo.join(sidecar);
        if !sidecar.starts_with(project)
            || sidecar
                .ancestors()
                .skip(1)
                .take_while(|p| *p != project)
                .any(|p| p.join("project.godot").is_file())
        {
            continue;
        }
        let Some(source) = fields.clone().find_map(|l| {
            l.strip_prefix("source_file=\"res://")
                .and_then(|s| s.strip_suffix('"'))
        }) else {
            continue;
        };
        let path = project.join(source);
        if !path.starts_with(project)
            || !path
                .strip_prefix(repo)
                .ok()
                .and_then(Path::to_str)
                .is_some_and(|s| tracked.contains(s))
            || fs::canonicalize(&path).ok().as_deref() != Some(path.as_path())
            || !path.is_file()
        {
            continue;
        }
        let mut header = Vec::new();
        if fs::File::open(&path)
            .and_then(|f| f.take(44).read_to_end(&mut header))
            .is_err()
            || header.starts_with(b"version https://git-lfs.github.com/spec/v1")
        {
            continue;
        }
        if let Some(dest) = fields.find_map(|l| l.strip_prefix("dest_files=")) {
            if let Ok(paths) = serde_json::from_str::<Vec<String>>(dest) {
                for output in paths
                    .iter()
                    .filter_map(|p| p.strip_prefix("res://.godot/imported/"))
                {
                    if let Some((stem, _)) = output.rsplit_once('.') {
                        outputs.insert(format!("{stem}.md5"));
                    }
                    outputs.insert(output.to_owned());
                }
            }
        }
    }
    outputs
}

/// The configured path and source revision are the owner-reviewed cache manifest.
pub fn validate(
    candidate: &Candidate,
    root: &Path,
    device: u64,
    observed: &Path,
    deadline: Instant,
) -> Result<(), &'static str> {
    let cache = &candidate.path;
    let wyrm = candidate
        .wyrm_root(root)
        .ok_or("kept:wrong-godot-cache-shape")?;
    for ancestor in cache.ancestors().skip(1).take_while(|p| *p != root) {
        let item = fs::symlink_metadata(ancestor).map_err(|_| "deferred:cache-unavailable")?;
        if !item.is_dir() || item.dev() != device || item.uid() != unsafe { libc::geteuid() } {
            return Err("kept:cache-ancestor-identity");
        }
    }
    let project = cache
        .parent()
        .and_then(Path::parent)
        .ok_or("kept:wrong-godot-cache-shape")?;
    let meta = fs::symlink_metadata(observed).map_err(|_| "deferred:cache-unavailable")?;
    let marker = fs::symlink_metadata(project.join("project.godot"))
        .map_err(|_| "kept:source-project-missing")?;
    if !meta.is_dir()
        || meta.dev() != device
        || !marker.is_file()
        || marker.dev() != device
        || (observed == cache && fs::canonicalize(cache).ok().as_deref() != Some(cache.as_path()))
        || fs::canonicalize(project).ok().as_deref() != Some(project)
    {
        return Err("kept:cache-source-identity");
    }
    let repo = PathBuf::from(
        git(project, &["rev-parse", "--show-toplevel"], deadline)
            .map_err(|_| "deferred:git-source-check")?
            .trim(),
    );
    if !repo.starts_with(&wyrm) || fs::canonicalize(&repo).ok().as_deref() != Some(repo.as_path()) {
        return Err("kept:source-outside-wyrm-root");
    }
    let repo_git = |args: &[&str]| git(&repo, args, deadline);
    if repo_git(&["rev-parse", "HEAD"])
        .map_err(|_| "deferred:git-source-check")?
        .trim()
        != candidate.source_head
        || !repo_git(&["status", "--porcelain", "--untracked-files=normal"])
            .is_ok_and(|status| status.trim().is_empty())
    {
        return Err("kept:source-changed");
    }
    let cache_rel = cache
        .strip_prefix(&repo)
        .map_err(|_| "kept:cache-outside-source")?;
    let cache_rel = cache_rel.to_str().ok_or("kept:non-utf8-source")?;
    let ignore_probe = format!("{cache_rel}/.diskm-cache-probe");
    if repo_git(&["check-ignore", "--no-index", "--quiet", "--", &ignore_probe]).is_err()
        || !repo_git(&["ls-files", "--", cache_rel]).is_ok_and(|files| files.trim().is_empty())
    {
        return Err("kept:cache-tracked-or-not-ignored");
    }
    let grep = [
        "grep",
        "--no-color",
        "--heading",
        "--break",
        "-I",
        "-E",
        "^(source_file|dest_files)=",
        "HEAD",
        "--",
        "*.import",
    ];
    let sidecars = repo_git(&grep).map_err(|_| "kept:source-import-map-unavailable")?;
    let index =
        repo_git(&["ls-files", "-z"]).map_err(|_| "kept:source-tracked-files-unavailable")?;
    let tracked = index.split('\0').collect();
    let outputs = destinations(&sidecars, project, &repo, &tracked);
    if outputs.is_empty() {
        return Err("kept:source-import-map-empty");
    }
    if crate::scratch_lease::live_cwd_in(&repo).map_err(|_| "deferred:source-use-unavailable")? {
        return Err("deferred:source-in-use");
    }
    let open_probe_timeout = crate::time_windows::OPEN_FILE_PROBE_TIMEOUT
        .min(deadline.saturating_duration_since(Instant::now()));
    if open_probe_timeout.is_zero() {
        return Err("deferred:deadline");
    }
    if crate::scratch_file_transaction::open_paths_any_with_timeout(
        &[&repo, observed],
        open_probe_timeout,
    )
    .map_err(|_| "deferred:open-probe")?
    {
        return Err("deferred:source-or-cache-in-use");
    }
    let mut files = 0usize;
    for entry in fs::read_dir(observed).map_err(|_| "deferred:cache-unreadable")? {
        if Instant::now() >= deadline {
            return Err("deferred:deadline");
        }
        let entry = entry.map_err(|_| "deferred:cache-unreadable")?;
        let meta = fs::symlink_metadata(entry.path()).map_err(|_| "deferred:cache-unreadable")?;
        if !meta.is_file() || meta.dev() != device || meta.uid() != unsafe { libc::geteuid() } {
            return Err("kept:unexpected-cache-entry");
        }
        let name = entry.file_name();
        let name = name.to_str().ok_or("kept:non-utf8-cache")?;
        if !outputs.contains(name) {
            return Err("kept:unmatched-import");
        }
        files += 1;
    }
    if files == 0 {
        return Err("kept:empty-cache");
    }
    Ok(())
}
