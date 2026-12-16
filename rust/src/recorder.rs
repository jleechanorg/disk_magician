//! Read-only hints for detached asciinema recordings. Never grants deletion authority.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::{fs, process::Command, time::Instant};

const PROC_LIMIT: u64 = 64 * 1024;

/// Return likely abandoned cast files and their still-open recorder PIDs.
/// Results are diagnostic only; the canonical open-file check still holds.
pub fn orphaned(units: &[serde_json::Value]) -> Vec<(PathBuf, u32)> {
    let paths: Vec<_> = units
        .iter()
        .filter_map(|u| u["path"].as_str().map(PathBuf::from))
        .collect();
    if paths.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + crate::time_windows::RECORDER_PROBE_TIMEOUT;
    let mut cache = BTreeMap::new();
    scan(Path::new("/proc"), &paths, |uid, socket, server, pane| {
        let result = cache
            .entry((socket.to_owned(), server))
            .or_insert_with(|| pane_list(uid, socket, server, deadline));
        result.as_ref().map(|panes| !panes.contains(pane))
    })
}

fn value<'a>(env: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    env.split(|b| *b == 0)
        .find_map(|v| v.strip_prefix(key)?.strip_prefix(b"="))
}

fn tmux(env: &[u8]) -> Option<(PathBuf, u32, String)> {
    let pane = std::str::from_utf8(value(env, b"TMUX_PANE")?).ok()?;
    if !valid_pane(pane) {
        return None;
    }
    let mut parts = std::str::from_utf8(value(env, b"TMUX")?)
        .ok()?
        .rsplitn(3, ',');
    parts.next()?;
    let server = parts.next()?.parse().ok()?;
    Some((parts.next()?.into(), server, pane.to_owned()))
}

fn candidate_file(proc: &Path, roots: &[PathBuf], uid: u32) -> Option<PathBuf> {
    for fd in fs::read_dir(proc.join("fd")).ok()?.flatten() {
        let path = fs::read_link(fd.path()).ok()?;
        if path.extension().is_none_or(|e| e != "cast")
            || !roots.iter().any(|root| path.starts_with(root))
        {
            continue;
        }
        let opened = fs::metadata(fd.path()).ok()?;
        let current = fs::symlink_metadata(&path).ok()?;
        if current.is_file() && current.uid() == uid && same_inode(&opened, &current) {
            return Some(path);
        }
    }
    None
}

fn same_inode(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn valid_pane(s: &str) -> bool {
    s.strip_prefix('%')
        .is_some_and(|n| n.parse::<u32>().is_ok())
}

fn parse_panes(output: &str, server: u32) -> Option<BTreeSet<String>> {
    let mut panes = BTreeSet::new();
    for line in output.lines() {
        let (pid, pane) = line.split_once(' ')?;
        if pid.parse::<u32>().ok()? != server || !valid_pane(pane) {
            return None;
        }
        panes.insert(pane.to_owned());
    }
    (!panes.is_empty()).then_some(panes)
}

fn pane_list(uid: u32, socket: &Path, server: u32, deadline: Instant) -> Option<BTreeSet<String>> {
    let dir = PathBuf::from(format!("/tmp/tmux-{uid}"));
    let dm = fs::symlink_metadata(&dir).ok()?;
    let sm = fs::symlink_metadata(socket).ok()?;
    if socket.parent()? != dir
        || fs::canonicalize(&dir).ok()? != dir
        || dm.uid() != uid
        || dm.mode() & 0o777 != 0o700
        || sm.uid() != uid
        || !sm.file_type().is_socket()
    {
        return None;
    }
    let sp = Path::new("/proc").join(server.to_string());
    if fs::metadata(&sp).ok()?.uid() != uid
        || fs::read_to_string(sp.join("comm")).ok()?.trim() != "tmux: server"
    {
        return None;
    }
    let binary = Path::new("/usr/bin/tmux");
    let bm = fs::metadata(binary).ok()?;
    if bm.uid() != 0 || !bm.is_file() || bm.mode() & 0o111 == 0 {
        return None;
    }
    let mut cmd = Command::new(binary);
    cmd.arg("-S")
        .arg(socket)
        .args(["list-panes", "-a", "-F", "#{pid} #{pane_id}"]);
    let left = deadline.checked_duration_since(Instant::now())?;
    let (status, output, _) =
        crate::scratch_file_transaction::run_capture(&mut cmd, None, left).ok()?;
    if !status.success() {
        return None;
    }
    let result = parse_panes(std::str::from_utf8(&output).ok()?, server)?;
    let dm2 = fs::symlink_metadata(dir).ok()?;
    let sm2 = fs::symlink_metadata(socket).ok()?;
    (same_inode(&dm, &dm2) && same_inode(&sm, &sm2)).then_some(result)
}

fn one(
    proc_root: &Path,
    pid: u32,
    roots: &[PathBuf],
    check: &mut impl FnMut(u32, &Path, u32, &str) -> Option<bool>,
) -> Option<PathBuf> {
    let proc = proc_root.join(pid.to_string());
    let uid = fs::metadata(&proc).ok()?.uid();
    if uid != unsafe { libc::geteuid() } {
        return None;
    }
    let tty = fs::read_link(proc.join("fd/0")).ok()?;
    if !tty.as_os_str().as_bytes().starts_with(b"/dev/pts/")
        || !tty.as_os_str().as_bytes().ends_with(b" (deleted)")
    {
        return None;
    }
    let cast = candidate_file(&proc, roots, uid)?;
    let read = |name: &str| crate::job_receipt::read_bounded(&proc.join(name), PROC_LIMIT).ok();
    let argv = read("cmdline")?;
    let argv: Vec<_> = argv.split(|b| *b == 0).filter(|v| !v.is_empty()).collect();
    if argv.len() < 3
        || Path::new(std::ffi::OsStr::from_bytes(argv[0])).file_name()? != "asciinema"
        || argv[1] != b"rec"
        || !argv[2..].contains(&cast.as_os_str().as_bytes())
    {
        return None;
    }
    let stat = read("stat")?;
    let fields = std::str::from_utf8(&stat).ok()?.rsplit_once(')')?.1;
    let parent: u32 = fields.split_whitespace().nth(1)?.parse().ok()?;
    let env = read("environ")?;
    let (socket, server, pane) = tmux(&env)?;
    if server != parent {
        return None;
    }
    check(uid, &socket, server, &pane).filter(|absent| *absent)?;
    Some(cast)
}

fn scan(
    proc_root: &Path,
    roots: &[PathBuf],
    mut check: impl FnMut(u32, &Path, u32, &str) -> Option<bool>,
) -> Vec<(PathBuf, u32)> {
    let mut found: Vec<_> = fs::read_dir(proc_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            Some((one(proc_root, pid, roots, &mut check)?, pid))
        })
        .collect();
    found.sort();
    found
}

#[cfg(test)]
#[path = "../tests/unit/recorder.rs"]
mod tests;
