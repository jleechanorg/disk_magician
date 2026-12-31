//! Hold Scratch and temp paths that open pull requests link to.

use crate::job_receipt::{self, Completion};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Values written by a refresh; any other value is a manual hold and is kept.
pub const AUTO: &str = "auto:";
pub const DEFAULT_QUERY: &str = "is:pr is:open author:@me";
const HOLDS_FILE: &str = "evidence-holds.json";
const MAX_HOLDS_BYTES: u64 = 16 * 1024 * 1024;
const CEILING: usize = 2000;
/// GitHub search never returns more than this many results.
const SEARCH_LIMIT: u64 = 1000;

pub type Holds = BTreeMap<PathBuf, String>;

/// Serializes hold updates and producer lease publication with final cleanup.
pub struct UpdateLock(fs::File);

// One blocking flock for launchd maintenance. It is released on process exit.
// Pressure sampling stays outside so warnings never wait on a long snapshot.
pub fn maintenance_slot() -> io::Result<UpdateLock> {
    let state = job_receipt::state_dir(None)?;
    UpdateLock::named(&state, "launchd-maintenance.lock", None)
}

impl UpdateLock {
    pub(crate) fn acquire(state: &Path) -> io::Result<Self> {
        Self::acquire_before(state, None)
    }

    pub(crate) fn acquire_before(
        state: &Path,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<Self> {
        Self::named(state, "evidence-holds.lock", deadline)
    }

    pub(crate) fn try_named(state: &Path, name: &str) -> io::Result<Option<Self>> {
        match Self::named(state, name, Some(std::time::Instant::now())) {
            Ok(lock) => Ok(Some(lock)),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn acquire_named_before(
        state: &Path,
        name: &str,
        deadline: std::time::Instant,
    ) -> io::Result<Self> {
        Self::named(state, name, Some(deadline))
    }

    #[cfg(test)]
    pub(crate) fn try_clone(&self) -> io::Result<fs::File> {
        self.0.try_clone()
    }

    fn named(state: &Path, name: &str, deadline: Option<std::time::Instant>) -> io::Result<Self> {
        fs::create_dir_all(state)?;
        let file = fs::OpenOptions::new()
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(state.join(name))?;
        let flags = libc::LOCK_EX | if deadline.is_some() { libc::LOCK_NB } else { 0 };
        while unsafe { libc::flock(file.as_raw_fd(), flags) } != 0 {
            let err = io::Error::last_os_error();
            let Some(end) = deadline.filter(|_| err.kind() == io::ErrorKind::WouldBlock) else {
                return Err(err);
            };
            let remaining = end.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
        }
        Ok(Self(file))
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/scheduled_lock.rs"]
mod scheduled_lock_tests;

/// One open pull request and every text in it that may name a path.
pub struct PullRequest {
    pub url: String,
    pub texts: Vec<String>,
    pub updated_at: Option<String>,
}

/// Pull requests plus one record per verified search partition.
pub struct Fetched {
    pub requests: Vec<PullRequest>,
    pub partitions: Vec<Value>,
}

/// Fetches every open pull request for a query; an error holds the refresh.
pub type Fetcher = fn(&str) -> io::Result<Fetched>;

/// (spelling found in text, canonical spelling the cleaner compares against)
pub type Root = (String, String);

fn filename_char(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '-' | '.')
}

/// Absolute paths under any root, in canonical spelling.
pub fn extract(text: &str, roots: &[Root]) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut text = text.to_owned();
    while text.contains("//") || text.contains("/./") {
        text = text.replace("//", "/").replace("/./", "/");
    }
    // Preserve byte offsets in the normalized PR text when folding Mac roots.
    let folded = cfg!(target_os = "macos").then(|| text.to_ascii_lowercase());
    let search = folded.as_deref().unwrap_or(&text);
    for (spelling, canonical) in roots {
        let mut prefix = format!("{}/", spelling.trim_end_matches('/'));
        if cfg!(target_os = "macos") {
            prefix.make_ascii_lowercase();
        }
        let mut offset = 0;
        while let Some(position) = search[offset..].find(&prefix) {
            let start = offset + position;
            offset = start + prefix.len();
            let before = text[..start].chars().next_back();
            if before.is_some_and(filename_char) {
                continue;
            }
            let tail = &text[start..];
            let closer = match before {
                Some('`') => Some('`'),
                Some('(') => Some(')'),
                Some('<') => Some('>'),
                Some(quote @ ('"' | '\'')) => Some(quote),
                _ => None,
            };
            // A path never spans lines, even inside an unterminated delimiter.
            let line_end = tail.find(['\n', '\r']).unwrap_or(tail.len());
            let tail = &tail[..line_end];
            let end = match closer {
                Some(closer) => tail.find(closer),
                None => tail.find(|character: char| {
                    character.is_whitespace()
                        || matches!(character, '`' | '"' | '\'' | ')' | ']' | '>' | '<' | '|')
                }),
            }
            .unwrap_or(tail.len());
            let mut path = &tail[..end];
            if closer.is_none() {
                path = path.trim_end_matches(['.', ',', ';', ':', '!', '?']);
            }
            let relative = path
                .get(prefix.len()..)
                .unwrap_or_default()
                .trim_end_matches('/');
            if relative.is_empty() || relative.split('/').any(|part| part == "..") {
                continue;
            }
            found.insert(Path::new(canonical).join(relative));
        }
    }
    found
}

/// Keeps manual holds and automatic holds outside the scanned roots, and
/// replaces automatic holds under those roots with the fresh set. A root that
/// was unavailable during the refresh therefore keeps its previous holds.
pub fn merge(existing: &Holds, fresh: &BTreeMap<PathBuf, String>, roots: &[Root]) -> Holds {
    let scanned = |path: &Path| {
        roots
            .iter()
            .any(|(_, canonical)| path.starts_with(canonical))
    };
    let mut merged: Holds = existing
        .iter()
        .filter(|(path, value)| !value.starts_with(AUTO) || !scanned(path))
        .map(|(path, value)| (path.clone(), value.clone()))
        .collect();
    for (path, url) in fresh {
        merged
            .entry(path.clone())
            .or_insert_with(|| format!("{AUTO}{url}"));
    }
    merged
}

fn graphql(query: &str, variables: &[(&str, &str)]) -> io::Result<Value> {
    let mut command = Command::new("gh");
    command.args(["api", "graphql", "-f", &format!("query={query}")]);
    for (name, value) in variables {
        command.arg("-f").arg(format!("{name}={value}"));
    }
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("gh api graphql failed"));
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;
    if value.get("errors").is_some_and(|errors| !errors.is_null()) {
        return Err(io::Error::other("GraphQL returned errors"));
    }
    Ok(value)
}

const SEARCH: &str = "query($q: String!, $after: String) { search(query: $q, type: ISSUE, first: 50, after: $after) { issueCount pageInfo { hasNextPage endCursor } nodes { ... on PullRequest { id url updatedAt body comments(first: 100) { pageInfo { hasNextPage endCursor } nodes { body } } } } } }";
const COMMENTS: &str = "query($id: ID!, $after: String) { node(id: $id) { ... on PullRequest { comments(first: 100, after: $after) { pageInfo { hasNextPage endCursor } nodes { body } } } } }";

fn page(connection: &Value) -> io::Result<(Vec<Value>, Option<String>)> {
    let nodes = connection["nodes"]
        .as_array()
        .ok_or_else(|| io::Error::other("missing nodes"))?
        .clone();
    let next = connection["pageInfo"]["hasNextPage"]
        .as_bool()
        .ok_or_else(|| io::Error::other("missing pageInfo"))?;
    let cursor = next
        .then(|| {
            connection["pageInfo"]["endCursor"]
                .as_str()
                .map(str::to_owned)
        })
        .flatten();
    if next && cursor.is_none() {
        return Err(io::Error::other("missing endCursor"));
    }
    Ok((nodes, cursor))
}

fn bodies(nodes: &[Value]) -> Vec<String> {
    nodes
        .iter()
        .filter_map(|node| node["body"].as_str().map(str::to_owned))
        .collect()
}

/// Civil date for days since the Unix epoch (Howard Hinnant's algorithm).
fn civil(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Every open pull request whose creation date falls in `from..=to` (days
/// since the epoch). GitHub search returns at most 1,000 results, so a larger
/// range is split in half until each part fits; a single day over the limit
/// holds the refresh.
fn fetch_range(
    query: &str,
    from: i64,
    to: i64,
    requests: &mut Vec<PullRequest>,
    partitions: &mut Vec<Value>,
) -> io::Result<()> {
    let scoped = format!("{query} created:{}..{}", civil(from), civil(to));
    let mut after: Option<String> = None;
    let mut fetched = 0u64;
    loop {
        let mut variables = vec![("q", scoped.as_str())];
        if let Some(cursor) = after.as_deref() {
            variables.push(("after", cursor));
        }
        let search = graphql(SEARCH, &variables)?;
        let search = &search["data"]["search"];
        let total = search["issueCount"]
            .as_u64()
            .ok_or_else(|| io::Error::other("missing issueCount"))?;
        if total > SEARCH_LIMIT {
            if from >= to {
                return Err(io::Error::other("one day exceeds GitHub's search limit"));
            }
            let middle = from + (to - from) / 2;
            fetch_range(query, from, middle, requests, partitions)?;
            return fetch_range(query, middle + 1, to, requests, partitions);
        }
        let (nodes, next) = page(search)?;
        for node in nodes.iter().filter(|node| node["url"].is_string()) {
            fetched += 1;
            let updated_at = node["updatedAt"]
                .as_str()
                .ok_or_else(|| io::Error::other("missing updatedAt"))?;
            let mut texts = vec![node["body"].as_str().unwrap_or_default().to_owned()];
            let (comments, mut cursor) = page(&node["comments"])?;
            texts.extend(bodies(&comments));
            while let Some(position) = cursor.take() {
                let id = node["id"]
                    .as_str()
                    .ok_or_else(|| io::Error::other("missing id"))?;
                let (more, next) = page(
                    &graphql(COMMENTS, &[("id", id), ("after", &position)])?["data"]["node"]
                        ["comments"],
                )?;
                texts.extend(bodies(&more));
                if texts.len() > CEILING {
                    return Err(io::Error::other("comment ceiling reached"));
                }
                cursor = next;
            }
            requests.push(PullRequest {
                url: node["url"].as_str().unwrap_or_default().to_owned(),
                texts,
                updated_at: Some(updated_at.to_owned()),
            });
        }
        match next {
            Some(cursor) => after = Some(cursor),
            // Replace automatic holds only from a verified complete result.
            None if fetched == total => {
                partitions.push(json!({"query": scoped, "reported": total, "fetched": fetched}));
                return Ok(());
            }
            None => {
                return Err(io::Error::other(
                    "fetched fewer pull requests than the search reported",
                ))
            }
        }
    }
}

/// Every open pull request for `query`, partitioned by creation date.
pub fn fetch_github(query: &str) -> io::Result<Fetched> {
    // Open review holds have no content-age expiry. Search every open PR so an
    // unchanged review cannot silently lose its path references.
    let now = std::time::SystemTime::now();
    let today = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs() as i64
        / 86_400;
    // GitHub launched in 2008; nothing can be older than 2008-01-01.
    let mut requests = Vec::new();
    let mut partitions = Vec::new();
    fetch_range(query, 13_879, today + 1, &mut requests, &mut partitions)?;
    Ok(Fetched {
        requests,
        partitions,
    })
}

/// Registered Scratch and system temp roots under every spelling.
pub fn default_roots() -> Vec<Root> {
    let mut roots = Vec::new();
    let mut add = |spelling: &Path| {
        if let Ok(canonical) = fs::canonicalize(spelling) {
            let canonical = canonical.to_string_lossy().into_owned();
            roots.push((spelling.to_string_lossy().into_owned(), canonical.clone()));
            roots.push((canonical.clone(), canonical));
        }
    };
    if let Ok(Some(scratch)) = crate::verified_scratch_volume(None, false) {
        add(&scratch);
    }
    add(Path::new("/tmp"));
    if let Some(home) = crate::preview_scopes::home_scratch_root() {
        add(&home);
        // PR text usually writes this root with a tilde.
        roots.push(("~/scratch".into(), home.to_string_lossy().into_owned()));
    }
    roots.sort();
    roots.dedup();
    roots
}

pub(crate) fn write_atomic(path: &Path, holds: &Holds) -> io::Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(holds).map_err(io::Error::other)?)?;
    file.sync_all()?;
    fs::rename(&temporary, path)
}

/// Refreshes automatic holds; a failure keeps the existing file unchanged.
pub fn refresh(
    state_dir: Option<&Path>,
    query: &str,
    roots: &[Root],
    fetch: Fetcher,
) -> io::Result<(Value, u8)> {
    let started = std::time::SystemTime::now();
    let state = job_receipt::state_dir(state_dir)?;
    let path = state.join(HOLDS_FILE);
    let precondition = json!({"query": query, "roots": roots});
    let hold = |reason: &str| -> io::Result<(Value, u8)> {
        let result = json!({"status": "held", "reason": reason});
        let receipt = job_receipt::publish_terminal(
            &state,
            "evidence-holds",
            started,
            Completion::Partial(reason),
            precondition.clone(),
            result.clone(),
            json!({}),
        )?;
        Ok((json!({"result": result, "receipt": receipt}), 75))
    };
    let Ok(before) = job_receipt::read_json_if_exists::<Holds>(&path, MAX_HOLDS_BYTES) else {
        return hold("existing_holds_unreadable");
    };
    let Ok(Fetched {
        requests,
        partitions,
    }) = fetch(query)
    else {
        return hold("fetch_failed");
    };
    if partitions.is_empty()
        || partitions
            .iter()
            .any(|partition| partition["reported"].as_u64() != partition["fetched"].as_u64())
    {
        return hold("fetch_incomplete");
    }
    let mut fresh = BTreeMap::new();
    let mut active_prs = 0usize;
    for request in &requests {
        active_prs += 1;
        for text in &request.texts {
            for found in extract(text, roots) {
                fresh.entry(found).or_insert_with(|| request.url.clone());
            }
        }
    }
    let mut released = Holds::new();
    if query == DEFAULT_QUERY && job_receipt::state_dir(None).ok().as_ref() == Some(&state) {
        let (_, backup_hours) = crate::time_windows::cleanup_hours()?;
        let cutoff = crate::preview::current_cutoff(backup_hours)? * 1_000_000_000;
        let deadline = std::time::Instant::now() + crate::time_windows::SCAN_DEADLINE;
        for (unit, reason) in before.unwrap_or_default() {
            if !reason.starts_with("diskm-run:")
                || fresh.keys().any(|other| {
                    crate::scratch_expired::held_under(&unit, other)
                        || crate::scratch_expired::held_under(other, &unit)
                })
            {
                continue;
            }
            let Some(root) = unit.ancestors().nth(4) else {
                continue;
            };
            if roots
                .iter()
                .any(|(_, canonical)| Path::new(canonical) == root)
                && crate::run_hold::expired(&state, root, &unit, &reason, cutoff, deadline)
                    .is_some()
            {
                released.insert(unit, reason);
            }
        }
    }
    // Re-read after the slow fetch while holding the writer lock so a managed
    // run cannot race this refresh and lose its manual hold.
    let _lock = UpdateLock::acquire(&state)?;
    let Ok(existing) = job_receipt::read_json_if_exists::<Holds>(&path, MAX_HOLDS_BYTES) else {
        return hold("existing_holds_unreadable");
    };
    let mut existing = existing.unwrap_or_default();
    released.retain(|unit, reason| existing.get(unit) == Some(reason));
    existing.retain(|unit, _| !released.contains_key(unit));
    let merged = merge(&existing, &fresh, roots);
    write_atomic(&path, &merged)?;
    let manual = merged
        .values()
        .filter(|value| !value.starts_with(AUTO))
        .count();
    let result = json!({"status": "refreshed", "released_run_holds": released, "pull_requests": active_prs, "automatic": merged.len() - manual, "manual": manual, "path": path, "partitions": partitions});
    let receipt = job_receipt::publish_terminal(
        &state,
        "evidence-holds",
        started,
        Completion::Success,
        precondition,
        result.clone(),
        json!({}),
    )?;
    Ok((json!({"result": result, "receipt": receipt}), 0))
}
