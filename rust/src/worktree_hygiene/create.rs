//! Managed worktree creation (AGENTS.md:111, .agents/skills/scratch-space/SKILL.md:64).
use super::{bad, load_cfg, sparse_args};
use crate::{job_receipt, scratch_lease, status};
use serde_json::json;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    String::from_utf8(out.stdout).map_err(io::Error::other)
}

fn component(name: &str) -> io::Result<&str> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\n', '\r', '\0']) {
        return Err(bad("invalid worktree path component"));
    }
    Ok(name)
}

fn parent(home: &Path, repo: &str) -> io::Result<PathBuf> {
    if !home.is_absolute() {
        return Err(bad("HOME must be absolute"));
    }
    let mut dir = home.canonicalize()?;
    for part in [".worktrees", component(repo)?] {
        dir.push(part);
        fs::create_dir_all(&dir)?;
        if !dir.symlink_metadata()?.is_dir() {
            return Err(bad("worktree parent must be a real directory"));
        }
    }
    Ok(dir)
}

// A shell can fork a subshell for $(diskm …). Protect the continuing shell too.
fn shell_parent(owner: &scratch_lease::ProcessOwner) -> Option<scratch_lease::ProcessOwner> {
    if !matches!(
        Path::new(&owner.command).file_name()?.to_str()?,
        "bash" | "zsh" | "sh" | "dash" | "ksh" | "fish"
    ) {
        return None;
    }
    let out = Command::new("ps")
        .args(["-o", "ppid=", "-p", &owner.pid.to_string()])
        .output()
        .ok()?;
    let pid = std::str::from_utf8(&out.stdout).ok()?.trim().parse().ok()?;
    let parent = scratch_lease::process_owner(pid).ok()?;
    (parent.uid == owner.uid && parent.command == owner.command).then_some(parent)
}

fn lease(path: &Path, repo: &Path, branch: &str, meta: &fs::Metadata) -> io::Result<()> {
    let dir = job_receipt::state_dir(None)?.join("worktree_leases");
    fs::create_dir_all(&dir)?;
    let owner = scratch_lease::caller_owner()?;
    let mut owners = vec![owner.clone()];
    owners.extend(shell_parent(&owner));
    let record = json!({"path":path,"repo":repo,"branch":branch,"kind":"worktree",
        "creator":"worktree-new","pending":false,"owner":owner,"owners":owners,
        "checkout_dev":meta.dev(),"checkout_ino":meta.ino()});
    let file = dir.join(format!(
        "native-{}-{}-{}.json",
        meta.dev(),
        meta.ino(),
        std::process::id()
    ));
    job_receipt::create_once(&file, &serde_json::to_vec(&record)?)
}

pub(super) fn run(args: &[OsString]) -> io::Result<ExitCode> {
    let (mut base, mut name) = (None, None);
    let mut positional = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let s = arg.to_str().ok_or_else(|| bad("non-UTF-8 argument"))?;
        if !s.starts_with('-') {
            positional.push(s);
            continue;
        }
        let (key, value) = match s.split_once('=') {
            Some(pair) => pair,
            None => (
                s,
                it.next()
                    .and_then(|x| x.to_str())
                    .ok_or_else(|| bad("missing option value"))?,
            ),
        };
        match key {
            "--name" if name.is_none() => name = Some(value),
            "--base" if base.is_none() && !value.starts_with('-') && !value.is_empty() => {
                base = Some(value)
            }
            _ => return Err(bad("invalid worktree option")),
        }
    }
    let [input, branch] = positional[..] else {
        return Err(bad("expected REPO BRANCH [--name NAME] [--base REF]"));
    };
    let input = Path::new(input);
    if git(input, &["check-ref-format", "--branch", branch])?.trim_end() != branch {
        return Err(bad("expected a literal branch name"));
    }
    let list = git(input, &["worktree", "list", "--porcelain", "-z"])?;
    let repo = Path::new(
        list.split('\0')
            .next()
            .and_then(|line| line.strip_prefix("worktree "))
            .ok_or_else(|| bad("missing main worktree"))?,
    );
    let key = repo
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| bad("invalid repo name"))?;
    let key = key.strip_suffix(".git").unwrap_or(key);
    let default = branch.replace('/', "-");
    let leaf = component(name.unwrap_or(&default))?;
    let home = env::var_os("HOME").ok_or_else(|| bad("missing HOME"))?;
    let root = parent(Path::new(&home), key)?;
    let target = root.join(leaf);
    let path = target.to_str().ok_or_else(|| bad("non-UTF-8 path"))?;
    let local = format!("refs/heads/{branch}");
    let remote = format!("refs/remotes/origin/{branch}");
    let exists = |r: &str| git(repo, &["show-ref", "--verify", "--quiet", r]).is_ok();
    let mut add = vec!["worktree", "add"];

    let excludes =
        if env::var_os("DISK_MAGICIAN_SPARSE_EXCLUDE_OFF").as_deref() == Some("1".as_ref()) {
            Vec::new()
        } else {
            load_cfg(None)?.remove(key).unwrap_or_default()
        };
    if !excludes.is_empty() {
        add.push("--no-checkout");
    }
    if exists(&local) {
        if base.is_some() {
            return Err(bad("--base cannot reset an existing branch"));
        }
        add.extend([path, branch]);
    } else if exists(&remote) {
        add.extend(["--track", "-b", branch, path, &remote]);
    } else {
        let origin = "refs/remotes/origin/HEAD";
        let start = base.unwrap_or_else(|| if exists(origin) { origin } else { "HEAD" });
        add.extend(["--no-track", "-b", branch, path, start]);
    }
    // Preserve the legacy disk admission thresholds (scripts/worktree_new.sh at 30057f8e3^).
    let threshold = |var, default| {
        env::var(var)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(default)
    };
    let free = status::read_capacity(&root)?.available_bytes >> 30;
    if free < threshold("WORKTREE_ADMIT_MIN_GB", 10) {
        eprintln!("diskm worktree-new: disk low ({free} GiB free)");
        return Ok(ExitCode::from(75));
    }
    if free < threshold("WORKTREE_ADMIT_WARN_GB", 25) {
        eprintln!("diskm worktree-new: low disk ({free} GiB free)");
    }
    // Git accepts existing empty directories. Claim only a new leaf, never reuse a checkout.
    fs::create_dir(&target)?;
    let claim = target.symlink_metadata()?;
    // AGENTS.md:55-57 protects live owners. Publish before the checkout is visible to archive.
    if let Err(err) = lease(&target, repo, branch, &claim).and_then(|_| git(repo, &add)) {
        if target
            .symlink_metadata()
            .is_ok_and(|m| m.dev() == claim.dev() && m.ino() == claim.ino())
        {
            let _ = fs::remove_dir(&target); // only succeeds for an empty claim
        }
        return Err(io::Error::other(format!("could not create {path}: {err}")));
    }
    if !excludes.is_empty() {
        let args = sparse_args(&excludes);
        git(
            &target,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .and_then(|_| git(&target, &["checkout", "--quiet"]))
        .map_err(|err| {
            io::Error::other(format!("incomplete checkout retained at {path}: {err}"))
        })?;
    }
    println!("{path}");
    Ok(ExitCode::SUCCESS)
}
