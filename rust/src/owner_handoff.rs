//! Exact owner-cleared recovery manifest for one finished evidence run.
use serde::Deserialize;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::Instant,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Archive {
    pub(crate) uri: String,
    pub(crate) sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) sha256: String,
    pub(crate) recovery: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    run: PathBuf,
    run_key: String,
    #[serde(default)]
    owner_clearance: String,
    #[serde(default)]
    archives: BTreeMap<String, Archive>,
    #[serde(default)]
    symlinks: BTreeMap<PathBuf, String>,
    #[serde(default)]
    fifos: BTreeSet<PathBuf>,
    #[serde(default)]
    approved_repos: BTreeSet<PathBuf>,
    #[serde(default)]
    allow_discard_only: bool,
    files: BTreeMap<PathBuf, Entry>,
}

#[derive(Serialize)]
struct GeneratedDocument<'a> {
    run: &'a Path,
    run_key: &'a str,
    owner_clearance: &'a str,
    files: BTreeMap<PathBuf, Entry>,
}

pub(crate) struct Handoff {
    pub(crate) run: PathBuf,
    pub(crate) run_key: String,
    pub(crate) owner_clearance: String,
    pub(crate) archives: BTreeMap<String, Archive>,
    pub(crate) symlinks: BTreeMap<PathBuf, String>,
    pub(crate) fifos: BTreeSet<PathBuf>,
    pub(crate) approved_repos: BTreeSet<PathBuf>,
    pub(crate) allow_discard_only: bool,
    pub(crate) files: BTreeMap<PathBuf, Entry>,
    root: PathBuf,
    manifest: PathBuf,
    pub(crate) digest: String,
}

#[derive(serde::Serialize, Deserialize)]
struct ArchiveReceipt {
    manifest_digest: String,
    run_key: String,
    files: BTreeMap<PathBuf, Archive>,
}

pub(crate) fn archive_private(h: &Handoff, state: &Path, end: Instant) -> io::Result<PathBuf> {
    if !h.approved(state) {
        return Err(bad("owner approval missing"));
    }
    h.verify(&h.run, end, false)?;
    let path = archive_record_path(h, state);
    if path.exists() {
        verify_archive_record(&path, &h.digest, h, &h.run, end)?;
        return Ok(path);
    }
    let files = crate::run_handoff::with_private_archive(end, |policy| {
        let mut files = BTreeMap::new();
        for (rel, entry) in &h.files {
            if entry.recovery == "private" {
                let uri = crate::run_handoff::archive_reviewed(
                    &h.run,
                    &h.run_key,
                    rel,
                    &entry.sha256,
                    &h.digest,
                    end,
                    (policy, Path::new("gcloud")),
                )?;
                files.insert(
                    rel.clone(),
                    Archive {
                        uri,
                        sha256: entry.sha256.clone(),
                    },
                );
            }
        }
        Ok(files)
    })?;
    let receipt = ArchiveReceipt {
        manifest_digest: h.digest.clone(),
        run_key: h.run_key.clone(),
        files,
    };
    let bytes = serde_json::to_vec(&receipt).map_err(bad_json)?;
    // Each upload has already verified its pinned generation.
    crate::job_receipt::create_once(&path, &bytes)?;
    Ok(path)
}

fn archive_record_path(h: &Handoff, state: &Path) -> PathBuf {
    state
        .join("owner-clearances")
        .join(format!("archive-{}.json", h.run_key))
}

fn verify_archive_record(
    path: &Path,
    digest: &str,
    h: &Handoff,
    actual: &Path,
    end: Instant,
) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || path.canonicalize()? != path
    {
        return Err(bad("invalid private archive receipt"));
    }
    let r: ArchiveReceipt = serde_json::from_slice(&crate::job_receipt::read_bounded(
        path,
        MAX_HANDOFF_MANIFEST_BYTES,
    )?)
    .map_err(bad_json)?;
    if r.manifest_digest != digest || r.run_key != h.run_key {
        return Err(bad("archive receipt identity mismatch"));
    }
    let expected: BTreeMap<_, _> = h
        .files
        .iter()
        .filter(|(_, e)| e.recovery == "private")
        .map(|(p, e)| (p, &e.sha256))
        .collect();
    if expected.len() != r.files.len() {
        return Err(bad("archive receipt coverage mismatch"));
    }
    crate::run_handoff::with_private_archive(end, |policy| {
        for (rel, sha) in expected {
            let a = r
                .files
                .get(rel)
                .ok_or_else(|| bad("archive receipt missing file"))?;
            if &a.sha256 != sha {
                return Err(bad("archive receipt digest mismatch"));
            }
            let (_, size) = hash_file(&actual.join(rel), end)?;
            crate::run_handoff::verify_private_recovery(policy, &a.uri, sha, size, end)?;
        }
        Ok(())
    })
}

const MAX_HANDOFF_MANIFEST_BYTES: u64 = 128 << 20;

fn bad(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, s)
}

/// Create an exact inventory for producer-declared sanitized files and bind
/// owner consent to its bytes. Files not explicitly listed are never included.
pub(crate) fn create_sanitized_inventory(
    run: &Path,
    root: &Path,
    run_key: &str,
    files: &[PathBuf],
    manifest: &Path,
    state: &Path,
) -> io::Result<String> {
    if files.is_empty()
        || !run.is_absolute()
        || !manifest.is_absolute()
        || !state.is_absolute()
        || !run
            .canonicalize()?
            .starts_with(root.canonicalize()?.join("runs"))
        || manifest.exists()
        || !manifest.parent().is_some_and(|p| p.is_dir())
    {
        return Err(bad("invalid sanitized inventory target"));
    }
    let mut entries = BTreeMap::new();
    let end = Instant::now() + crate::time_windows::EXPIRED_SWEEP_DEADLINE;
    for rel in files {
        validate_rel_path(rel, false, false, false, false)?;
        let p = run.join(rel);
        let meta = fs::symlink_metadata(&p)?;
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.nlink() != 1
            || meta.uid() != unsafe { libc::geteuid() }
            || p.canonicalize()? != p
        {
            return Err(bad("sanitized inventory requires regular files"));
        }
        let (sha, size) = hash_file(&p, end)?;
        if size != meta.len() {
            return Err(bad("sanitized file changed"));
        }
        entries.insert(
            rel.clone(),
            Entry {
                sha256: sha,
                recovery: "private".into(),
            },
        );
    }
    if entries.len() != files.len() {
        return Err(bad("duplicate sanitized file"));
    }
    let listed: BTreeSet<_> = entries.keys().cloned().collect();
    let mut found = BTreeSet::new();
    let mut stack = vec![run.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for item in fs::read_dir(dir)? {
            let p = item?.path();
            let rel = p.strip_prefix(run).map_err(io::Error::other)?.to_path_buf();
            let m = fs::symlink_metadata(&p)?;
            if m.file_type().is_symlink() || (!m.is_dir() && !m.is_file()) {
                return Err(bad("unsupported producer inventory entry"));
            }
            if m.is_dir() {
                stack.push(p);
            } else {
                found.insert(rel);
            }
        }
    }
    if found != listed {
        return Err(bad("producer inventory does not cover every run file"));
    }
    let doc = GeneratedDocument {
        run,
        run_key,
        owner_clearance: "producer:archive-and-release-sanitized",
        files: entries,
    };
    let bytes = serde_json::to_vec(&doc).map_err(bad_json)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    crate::job_receipt::create_once(manifest, &bytes)?;
    let approvals = state.join("owner-clearances");
    fs::create_dir_all(&approvals)?;
    let ack = approvals.join(format!("{run_key}.sha256"));
    crate::job_receipt::create_once(&ack, format!("APPROVED {digest}\n").as_bytes())?;
    Ok(digest)
}

pub(crate) fn approved_digest(state: &Path, key: &str, digest: &str) -> bool {
    let ack = state
        .join("owner-clearances")
        .join(format!("{}.sha256", key));
    fs::symlink_metadata(&ack).is_ok_and(|m| {
        m.is_file()
            && m.nlink() == 1
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0
    }) && ack.canonicalize().is_ok_and(|p| p == ack)
        && crate::job_receipt::read_bounded(&ack, 128)
            .is_ok_and(|b| b == format!("APPROVED {}\n", digest).as_bytes())
}

// Jeffrey, Dec 31: one verified whole cache outside Scratch, never a home-wide sweep.
pub(crate) fn cache_parent(path: &Path) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let cache = home.join(".cache");
    (home.is_absolute()
        && home.parent().is_some()
        && path.parent()? == cache
        && !path.file_name()?.to_str()?.starts_with('.'))
    .then_some(cache)
}

impl Handoff {
    pub(crate) fn load(manifest: &Path, run: &Path, root: &Path) -> io::Result<Self> {
        let m = fs::symlink_metadata(manifest)?;
        let rr = root.canonicalize()?;
        if !manifest.is_absolute()
            || !m.is_file()
            || m.file_type().is_symlink()
            || m.nlink() != 1
            || m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o077 != 0
            || manifest.canonicalize()? != manifest
            || crate::scratch_expired::held_under(manifest, &rr)
        {
            return Err(bad("manifest must be a private file outside Scratch"));
        }
        let cache = cache_parent(run).as_deref() == Some(rr.as_path());
        // An interrupted cache handoff may have already staged the exact name.
        let rp = match run.canonicalize() {
            Err(e) if cache && e.kind() == io::ErrorKind::NotFound => run.to_owned(),
            result => result?,
        };
        if run != rp || (!cache && !rp.starts_with(rr.join("runs"))) || rp == rr {
            return Err(bad("run must be inside registered Scratch runs"));
        }
        let bytes = crate::job_receipt::read_bounded(manifest, MAX_HANDOFF_MANIFEST_BYTES)?;
        let doc: Document = serde_json::from_slice(&bytes).map_err(bad_json)?;
        if cache
            && (!doc.approved_repos.is_empty()
                || !doc.symlinks.is_empty()
                || !doc.fifos.is_empty()
                || doc.allow_discard_only
                || doc.files.values().any(|f| {
                    !f.recovery.starts_with("archive:") && !f.recovery.starts_with("gs://")
                }))
        {
            return Err(bad("whole cache requires complete private remote recovery"));
        }
        if doc.run != rp
            || doc.run_key.is_empty()
            || !doc
                .run_key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            || doc.files.is_empty()
        {
            return Err(bad("invalid run identity or empty inventory"));
        }
        for (name, arch) in &doc.archives {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
                || !arch.uri.starts_with("gs://")
            {
                return Err(bad("invalid archive specification"));
            }
            validate_sha(&arch.sha256)?;
        }
        for repo in &doc.approved_repos {
            validate_rel_path(repo, true, true, false, false)?;
        }
        for (p, target) in &doc.symlinks {
            validate_rel_path(p, true, true, false, false)?;
            if target.is_empty() {
                return Err(bad("empty symlink target"));
            }
        }
        for p in &doc.fifos {
            validate_rel_path(p, true, true, false, false)?;
        }
        for (p, e) in &doc.files {
            let allow_repo_or_jsonl = e.recovery != "private" && !e.recovery.starts_with("gs://");
            let allow_discard_tokens = e.recovery == "discard";
            validate_rel_path(
                p,
                allow_repo_or_jsonl,
                allow_discard_tokens,
                allow_discard_tokens,
                allow_discard_tokens,
            )?;
            validate_sha(&e.sha256)?;
            validate_recovery(&e.recovery, &doc.archives, &rr)?;
        }
        Ok(Self {
            run: rp,
            run_key: doc.run_key,
            owner_clearance: doc.owner_clearance,
            archives: doc.archives,
            symlinks: doc.symlinks,
            fifos: doc.fifos,
            approved_repos: doc.approved_repos,
            allow_discard_only: doc.allow_discard_only,
            files: doc.files,
            root: rr,
            manifest: manifest.to_path_buf(),
            digest: format!("{:x}", Sha256::digest(bytes)),
        })
    }

    pub(crate) fn repos_approved(&self, actual: &Path, repos: &[PathBuf]) -> bool {
        repos.iter().all(|repo| {
            repo.strip_prefix(actual)
                .ok()
                .is_some_and(|rel| self.approved_repos.contains(rel))
        })
    }

    // A local copy alone cannot satisfy the configured GCS recovery window.
    // Verification binds each member and rejects missing or additional files.
    pub(crate) fn covers_backup_window(&self) -> bool {
        !self.allow_discard_only
            && self.files.values().any(|e| e.recovery != "discard")
            && self
                .files
                .values()
                .all(|e| !e.recovery.starts_with("local:"))
    }

    // A complete, non-discard remote recovery is self-authenticating: every
    // file is pinned by digest and remote verification runs before retirement.
    // An explicit acknowledgement, when present, must still match exactly.
    pub(crate) fn approved(&self, state: &Path) -> bool {
        let ack = state
            .join("owner-clearances")
            .join(format!("{}.sha256", self.run_key));
        match fs::symlink_metadata(&ack) {
            Ok(_) => approved_digest(state, &self.run_key, &self.digest),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                !self.allow_discard_only
                    && !self.files.is_empty()
                    && self.files.values().all(|entry| {
                        entry.recovery.starts_with("gs://")
                            || entry.recovery.starts_with("archive:")
                    })
            }
            Err(_) => false,
        }
    }

    pub(crate) fn verify(&self, actual: &Path, end: Instant, remote: bool) -> io::Result<()> {
        if Instant::now() >= end
            || format!(
                "{:x}",
                Sha256::digest(crate::job_receipt::read_bounded(
                    &self.manifest,
                    MAX_HANDOFF_MANIFEST_BYTES,
                )?)
            ) != self.digest
            || actual.canonicalize()? != actual
        {
            return Err(bad("handoff identity or deadline changed"));
        }
        let mut seen = 0;
        let mut seen_symlinks = 0;
        let mut seen_fifos = 0;
        let mut recoverable = false;
        let mut archive_reqs: BTreeMap<String, BTreeMap<String, (String, u64)>> = BTreeMap::new();
        let device = fs::symlink_metadata(actual)?.dev();
        let mut stack = vec![actual.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for item in fs::read_dir(dir)? {
                if Instant::now() >= end {
                    return Err(bad("handoff verification deadline"));
                }
                let item = item?;
                let p = item.path();
                let rel = p.strip_prefix(actual).map_err(io::Error::other)?;
                let m = fs::symlink_metadata(&p)?;
                if m.uid() != unsafe { libc::geteuid() } || m.dev() != device {
                    return Err(bad("foreign handoff content"));
                }
                if m.file_type().is_symlink() {
                    validate_rel_path(rel, true, true, false, false)?;
                    let expected_target = self
                        .symlinks
                        .get(rel)
                        .ok_or_else(|| bad("undeclared symlink in handoff run"))?;
                    let actual_target = fs::read_link(&p)?;
                    if actual_target.as_os_str().to_str() != Some(expected_target.as_str()) {
                        return Err(bad("symlink target changed in handoff run"));
                    }
                    seen_symlinks += 1;
                } else if m.is_dir() {
                    validate_rel_path(rel, true, true, false, true)?;
                    stack.push(p)
                } else if m.is_file() {
                    let expected = self
                        .files
                        .get(rel)
                        .ok_or_else(|| bad("extra file in handoff run"))?;
                    let allow_repo_or_jsonl =
                        expected.recovery != "private" && !expected.recovery.starts_with("gs://");
                    let allow_discard_tokens = expected.recovery == "discard";
                    validate_rel_path(
                        rel,
                        allow_repo_or_jsonl,
                        allow_discard_tokens,
                        allow_discard_tokens,
                        allow_discard_tokens,
                    )?;
                    let (sha, size) = hash_file(&p, end)?;
                    if sha != expected.sha256 {
                        return Err(bad("handoff content changed"));
                    }
                    if let Some(local_str) = expected.recovery.strip_prefix("local:") {
                        verify_local_recovery(Path::new(local_str), &self.root, &sha, size, end)?;
                    } else if let Some(rest) = expected.recovery.strip_prefix("archive:") {
                        let (aname, raw_member) = rest
                            .split_once(':')
                            .ok_or_else(|| bad("invalid archive recovery entry"))?;
                        let member = crate::run_handoff::normalize_tar_member(raw_member)?;
                        if let Some(prev) = archive_reqs
                            .entry(aname.to_string())
                            .or_default()
                            .insert(member, (sha, size))
                        {
                            if prev != (expected.sha256.clone(), size) {
                                return Err(bad("conflicting archive member requirement"));
                            }
                        }
                    } else if remote && !matches!(expected.recovery.as_str(), "discard" | "private")
                    {
                        crate::run_handoff::verify_recovery(&expected.recovery, &sha, size, end)?;
                    }
                    seen += 1;
                    recoverable |= expected.recovery == "private"
                        || (expected.recovery != "discard" && size > 0);
                } else if m.file_type().is_fifo() {
                    validate_rel_path(rel, true, true, false, false)?;
                    if !self.fifos.contains(rel) {
                        return Err(bad("undeclared fifo in handoff run"));
                    }
                    seen_fifos += 1;
                } else {
                    return Err(bad("unsupported handoff entry"));
                }
            }
        }
        if (!recoverable && !self.allow_discard_only)
            || seen != self.files.len()
            || seen_symlinks != self.symlinks.len()
            || seen_fifos != self.fifos.len()
        {
            return Err(bad("handoff manifest does not cover the complete run"));
        }
        if remote {
            if self.files.values().any(|e| e.recovery == "private") {
                let state = self
                    .manifest
                    .parent()
                    .and_then(Path::parent)
                    .ok_or_else(|| bad("manifest parent missing"))?;
                verify_archive_record(
                    &archive_record_path(self, state),
                    &self.digest,
                    self,
                    actual,
                    end,
                )?;
            }
            for (aname, reqs) in &archive_reqs {
                let arch = self
                    .archives
                    .get(aname)
                    .ok_or_else(|| bad("missing archive spec"))?;
                crate::run_handoff::verify_archive_members(&arch.uri, &arch.sha256, reqs, end)?;
            }
        }
        Ok(())
    }
}

fn bad_json(e: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}
fn validate_sha(s: &str) -> io::Result<()> {
    if s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(bad("invalid SHA-256"))
    }
}
fn collision_base(name: &str) -> &str {
    name.trim_end_matches(|c: char| c.is_ascii_digit() || ". ()".contains(c))
}
/// True for Xcode's disposable llbuild dependency database under
/// `Build/Intermediates.noindex/XCBuildData/build.db{,-journal,-wal,-shm}`.
pub(crate) fn is_xcode_build_db(p: &Path) -> bool {
    let parts: Vec<String> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    if parts.len() < 4 {
        return false;
    }
    let tail = &parts[parts.len() - 4..];
    tail[0] == "build"
        && tail[1] == "intermediates.noindex"
        && tail[2] == "xcbuilddata"
        && matches!(
            tail[3].as_str(),
            "build.db" | "build.db-journal" | "build.db-wal" | "build.db-shm"
        )
}

/// True for a vendored test-fixture `.env` strictly inside `node_modules/.../fixtures/.../.env`.
fn is_node_modules_fixture_env(p: &Path) -> bool {
    let parts: Vec<String> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let Some((last, ancestors)) = parts.split_last() else {
        return false;
    };
    if last != ".env" {
        return false;
    }
    let Some(nm_idx) = ancestors.iter().position(|c| c == "node_modules") else {
        return false;
    };
    ancestors[nm_idx + 1..]
        .iter()
        .any(|c| c == "fixtures" || c == "__fixtures__")
}

/// True when `p` ends in a directory component named `memory` (case-insensitive)
/// strictly beneath a `node_modules` ancestor (e.g. React Native's `.../ios/Memory`).
pub(crate) fn is_node_modules_memory_dir(p: &Path) -> bool {
    let parts: Vec<String> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let Some((last, ancestors)) = parts.split_last() else {
        return false;
    };
    last == "memory" && ancestors.iter().any(|c| c == "node_modules")
}

pub(crate) fn validate_rel_path(
    p: &Path,
    allow_repo_or_jsonl: bool,
    allow_discard_tokens: bool,
    allow_discard_artifact: bool,
    allow_nm_memory_dir: bool,
) -> io::Result<()> {
    if p.as_os_str().is_empty() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(bad("protected or invalid handoff path"));
    }
    let lowered = PathBuf::from(p.as_os_str().to_string_lossy().to_ascii_lowercase());
    if crate::session_prune::STORES
        .iter()
        .any(|s| lowered.ends_with(s) || lowered.to_string_lossy().contains(&format!("{s}/")))
        || lowered.ends_with(".codex/log")
        || lowered.to_string_lossy().contains(".codex/log/")
        || lowered.ends_with(".gemini/antigravity-cli/conversations")
        || lowered
            .to_string_lossy()
            .contains(".gemini/antigravity-cli/conversations/")
    {
        return Err(bad("protected or invalid handoff path"));
    }
    let comps: Vec<String> = p
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    let len = comps.len();
    let nm_idx = comps.iter().position(|c| c == "node_modules");
    if comps.iter().enumerate().any(|(idx, s)| {
        let is_last = idx + 1 == len;
        let base = collision_base(s);
        let under_nm_dir = s == "memory"
            && allow_nm_memory_dir
            && nm_idx.is_some_and(|nm| idx > nm)
            && (!is_last || !allow_discard_artifact);
        (base == "memory" && !under_nm_dir)
            || s == "sessions"
            || s == "conversations"
            || (s == ".env"
                && !(is_last && allow_discard_artifact && is_node_modules_fixture_env(p)))
            || (s.starts_with(".env.")
                && !(allow_discard_tokens && crate::worktree_hygiene::is_env_template(s)))
            || (!allow_discard_tokens
                && (s.contains("credential") || s.contains("secret") || s.contains("token")))
            || (!allow_repo_or_jsonl && (s == ".git" || base.ends_with(".jsonl")))
            || (crate::session_prune::protected_data(base)
                && !(is_last && allow_discard_artifact && is_xcode_build_db(p)))
    }) {
        Err(bad("protected or invalid handoff path"))
    } else {
        Ok(())
    }
}
fn validate_recovery(
    recovery: &str,
    archives: &BTreeMap<String, Archive>,
    scratch_root: &Path,
) -> io::Result<()> {
    if recovery == "discard" || recovery.starts_with("gs://") {
        return Ok(());
    }
    if let Some(rest) = recovery.strip_prefix("archive:") {
        let Some((aname, raw_member)) = rest.split_once(':') else {
            return Err(bad("archive recovery must be archive:<name>:<member>"));
        };
        let member = crate::run_handoff::normalize_tar_member(raw_member)?;
        if !archives.contains_key(aname) || member.is_empty() {
            return Err(bad("unknown archive name or empty member path"));
        }
        return validate_rel_path(Path::new(&member), true, false, false, false);
    }
    if let Some(local_str) = recovery.strip_prefix("local:") {
        let lp = Path::new(local_str);
        if !lp.is_absolute()
            || lp
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
            || crate::scratch_expired::held_under(lp, scratch_root)
        {
            return Err(bad(
                "local recovery must be an absolute path outside Scratch",
            ));
        }
        return Ok(());
    }
    if recovery == "private" {
        return Ok(());
    }
    Err(bad(
        "recovery must be discard, private, gs://, archive:<name>:<member>, or local:<path>",
    ))
}
fn verify_local_recovery(
    path: &Path,
    scratch_root: &Path,
    expected_sha: &str,
    expected_size: u64,
    end: Instant,
) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    if !path.is_absolute()
        || !m.is_file()
        || m.file_type().is_symlink()
        || m.nlink() != 1
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || path.canonicalize()? != path
        || crate::scratch_expired::held_under(path, scratch_root)
    {
        return Err(bad("local recovery must be a private file outside Scratch"));
    }
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let fm = f.metadata()?;
    if !fm.is_file()
        || fm.nlink() != 1
        || fm.uid() != unsafe { libc::geteuid() }
        || fm.mode() & 0o077 != 0
        || (fm.dev(), fm.ino()) != (m.dev(), m.ino())
    {
        return Err(bad("local recovery file identity changed"));
    }
    let (sha, size) = hash_reader(&mut f, end)?;
    if sha != expected_sha || size != expected_size {
        return Err(bad("local recovery digest or size mismatch"));
    }
    Ok(())
}
fn hash_reader<R: Read>(f: &mut R, end: Instant) -> io::Result<(String, u64)> {
    let mut h = Sha256::new();
    let mut total = 0u64;
    let mut b = [0u8; 65536];
    loop {
        if Instant::now() >= end {
            return Err(bad("handoff hashing deadline"));
        }
        let n = f.read(&mut b)?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| bad("file too large"))?;
        h.update(&b[..n]);
    }
    Ok((format!("{:x}", h.finalize()), total))
}
fn hash_file(p: &Path, end: Instant) -> io::Result<(String, u64)> {
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    if !f.metadata()?.is_file() {
        return Err(bad("expected a regular file"));
    }
    let mut h = Sha256::new();
    let mut total = 0u64;
    let mut b = [0u8; 65536];
    loop {
        if Instant::now() >= end {
            return Err(bad("handoff hashing deadline"));
        }
        let n = f.read(&mut b)?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| bad("file too large"))?;
        h.update(&b[..n]);
    }
    Ok((format!("{:x}", h.finalize()), total))
}

#[cfg(test)]
#[path = "../tests/unit/owner_handoff.rs"]
mod tests;
