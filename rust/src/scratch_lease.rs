//! Lock-free metadata for managed Scratch bundles.
//! Immutable bundle and finish records let producers operate independently.

use crate::job_receipt::create_once;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

const RUNS_DIR: &str = "runs";
const RECORDS_DIR: &str = "scratch-runs";
const CREATOR_RECORDS_DIR: &str = "scratch-creators";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleKind {
    Scratch,
    Build,
    Evidence,
    TempFile,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessOwner {
    pub pid: u32,
    pub uid: u32,
    /// Linux boot ID, which prevents a PID/start-tick pair surviving reboot.
    /// macOS uses the absolute process start string as its available identity.
    pub host_boot_id: Option<String>,
    pub started: String,
    pub command: String,
    /// Process group id observed at lease creation. Children keep the group
    /// alive after the wrapper shell exits, so a missing owner pid alone does
    /// not prove the run is idle.
    #[serde(default)]
    pub pgid: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Creator {
    pub label: String,
    pub cwd: Option<PathBuf>,
    pub hints: BTreeMap<String, String>,
}

fn creator(command: Option<&str>) -> Creator {
    let label = std::env::var("DISKM_CREATOR")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            command.and_then(|value| Path::new(value).file_name()?.to_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "unknown".into());
    let hints = [
        "DISKM_SESSION_ID",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CLAUDE_CODE_SESSION_ID",
        "CMUX_WORKSPACE_ID",
        "CMUX_SURFACE_ID",
    ]
    .into_iter()
    .filter_map(|key| std::env::var(key).ok().map(|value| (key.into(), value)))
    .collect();
    Creator {
        label,
        cwd: std::env::current_dir()
            .ok()
            .filter(|p| p.to_str().is_some()),
        hints,
    }
}

pub(crate) fn current_creator() -> Creator {
    let owner = caller_owner().ok();
    creator(owner.as_ref().map(|owner| owner.command.as_str()))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BundleLease {
    pub schema_version: u8,
    pub bundle_id: String,
    pub kind: BundleKind,
    pub filepath: PathBuf,
    pub root: PathBuf,
    pub repository: PathBuf,
    pub owner: ProcessOwner,
    pub created_epoch_nanos: i64,
    pub device: u64,
    pub inode: u64,
    pub filesystem_created_epoch_nanos: Option<i64>,
    pub filesystem_modified_epoch_nanos: Option<i64>,
    pub filesystem_times_observed_epoch_nanos: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator: Option<Creator>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FinishOutcome {
    Completed,
    Abandoned,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FinishEvent {
    pub bundle_id: String,
    pub filepath: PathBuf,
    /// Always the lease's allocating owner, so readers can verify the record.
    pub owner: ProcessOwner,
    pub outcome: FinishOutcome,
    pub finished_epoch_nanos: i64,
    /// The process that recorded the finish; any process of the owning user
    /// may finish, because `$(diskm scratch-new ...)` makes the allocating
    /// owner a subshell that exits at once.
    #[serde(default)]
    pub finished_by: Option<ProcessOwner>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerProcessState {
    Live,
    Exited,
    IdentityChanged,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VerifiedBundle {
    pub lease: BundleLease,
    pub finish: Option<FinishEvent>,
    pub owner_process_state: OwnerProcessState,
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let command = args.first()?.to_str()?;
    let result = match command {
        "scratch-new" => create_bundle(&args[1..], false),
        "scratch-temp-file" => create_bundle(&args[1..], true),
        "scratch-finish" => finish_bundle(&args[1..]),
        "scratch-lease" => inspect_bundle(&args[1..]),
        _ => return None,
    };
    Some(match result {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("diskm {command}: {error}");
            if error.kind() == io::ErrorKind::InvalidInput {
                ExitCode::from(2)
            } else {
                ExitCode::from(75)
            }
        }
    })
}

fn now_ns() -> io::Result<i64> {
    to_ns(SystemTime::now()).ok_or_else(|| io::Error::other("invalid system time"))
}

fn to_ns(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn valid_slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && value != "."
        && value != ".."
}

fn scratch_root() -> io::Result<PathBuf> {
    crate::verified_scratch_volume(None, false)?
        .map_or_else(|| fs::canonicalize("/tmp"), |root| root.canonicalize())
}

pub(crate) fn temp_path() -> io::Result<PathBuf> {
    fs::canonicalize("/tmp")
}

/// `/tmp` plus the per-user temp directory on macOS.
pub fn temp_roots() -> io::Result<Vec<PathBuf>> {
    let mut roots = vec![temp_path()?];
    roots.extend(crate::preview_scopes::user_temp_root()?);
    roots.extend(crate::preview_scopes::home_scratch_root());
    Ok(roots)
}

pub(crate) fn is_temp_root(root: &Path) -> bool {
    temp_roots().is_ok_and(|roots| roots.iter().any(|r| r == root))
}

fn records(name: &str) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let state = crate::job_receipt::state_dir(None)?;
    let dir = state.join(name);
    for path in [&state, &dir] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let m = fs::symlink_metadata(path)?;
        if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
            return Err(io::Error::other("lease directory must be private and real"));
        }
    }
    Ok(dir)
}

/// Sidecar recorded by a supervisor that launches the writer in its own
/// process group (diskm run). It lets liveness follow the writer group after
/// the supervisor pid exits.
fn owner_group_record(bundle: &Path) -> io::Result<PathBuf> {
    let digest = Sha256::digest(bundle.as_os_str().as_bytes());
    Ok(records(RECORDS_DIR)?.join(format!("{digest:x}.group")))
}

/// A process group id must be positive and fit the kernel pid type; anything
/// else is a malformed record (treated as unknown, never as an empty group).
fn valid_pgid(pgid: u32) -> bool {
    pgid > 1 && pgid <= i32::MAX as u32
}

/// Async-signal-safe writer used from a forked child before exec: only raw
/// syscalls, no allocation, no Rust I/O or locking. The path must already be
/// resolved by the parent.
pub(crate) fn record_group_file_signal_safe(path: &std::ffi::CStr, pgid: u32) -> io::Result<()> {
    if !valid_pgid(pgid) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut buffer = [0u8; 12];
    let mut len = 0usize;
    let mut value = pgid;
    let mut digits = [0u8; 10];
    let mut n = 0usize;
    while value > 0 {
        digits[n] = b'0' + (value % 10) as u8;
        value /= 10;
        n += 1;
    }
    while n > 0 {
        n -= 1;
        buffer[len] = digits[n];
        len += 1;
    }
    buffer[len] = b'\n';
    len += 1;
    unsafe {
        let fd = libc::open(
            path.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        );
        if fd < 0 {
            // raw_os_error keeps this allocation-free and portable across
            // the macOS/Linux errno locations.
            let raw = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            // An existing record is already the persisted group.
            if raw == libc::EEXIST {
                return Ok(());
            }
            return Err(io::Error::from_raw_os_error(raw));
        }
        let mut written = 0usize;
        while written < len {
            let got = libc::write(
                fd,
                buffer[written..].as_ptr() as *const libc::c_void,
                len - written,
            );
            if got <= 0 {
                break;
            }
            written += got as usize;
        }
        let synced = libc::fsync(fd);
        libc::close(fd);
        if written != len || synced != 0 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
    }
    Ok(())
}

/// Sidecar path for the managed writer process group (parent-resolved).
pub(crate) fn owner_group_record_path(bundle: &Path) -> io::Result<PathBuf> {
    owner_group_record(bundle)
}

/// Recorded writer process group for a bundle. A missing sidecar (older lease
/// or run that never recorded one) is `None`; an unreadable or corrupt record
/// is `Unknown`, which liveness treats as still live.
enum RecordedGroup {
    None,
    Group(u32),
    Unknown,
}

fn recorded_owner_group(bundle: &Path) -> RecordedGroup {
    let Ok(path) = owner_group_record(bundle) else {
        return RecordedGroup::Unknown;
    };
    match fs::read_to_string(&path) {
        Ok(text) => match text.trim().parse::<u32>() {
            Ok(value) if valid_pgid(value) => RecordedGroup::Group(value),
            _ => RecordedGroup::Unknown,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => RecordedGroup::None,
        Err(_) => RecordedGroup::Unknown,
    }
}

fn creator_record_path(path: &Path, m: &fs::Metadata) -> io::Result<PathBuf> {
    let birth = m
        .created()?
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let digest = Sha256::new()
        .chain_update(path.as_os_str().as_bytes())
        .chain_update(m.dev().to_le_bytes())
        .chain_update(m.ino().to_le_bytes())
        .chain_update(birth.as_nanos().to_le_bytes())
        .finalize();
    Ok(records(CREATOR_RECORDS_DIR)?.join(format!("{digest:x}.json")))
}

pub(crate) fn record_shared_creator(
    directory: crate::scratch_dir::CreatedDirectory,
    creator: &Creator,
) -> io::Result<()> {
    let path = creator_record_path(&directory.path, &directory.metadata)?;
    create_once(&path, &serde_json::to_vec(creator)?)
}

fn shared_creator(path: &Path, root: Option<PathBuf>, missing: io::Error) -> io::Result<String> {
    let Some(root) = root else {
        return Err(missing);
    };
    let absolute = path.canonicalize()?;
    let metadata = fs::symlink_metadata(path)?;
    let digest = Sha256::digest(absolute.as_os_str().as_bytes());
    let lease = records(RECORDS_DIR)?.join(format!("{digest:x}.json"));
    if !metadata.is_dir()
        || !absolute.starts_with(root.canonicalize()?)
        || metadata.dev() != fs::metadata(root)?.dev()
        || !matches!(fs::symlink_metadata(lease), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return Err(missing);
    }
    let record = creator_record_path(&absolute, &metadata)?;
    let creator: Creator = serde_json::from_slice(&fs::read(record)?)?;
    Ok(
        serde_json::json!({"lease": null, "creator": creator, "attribution": "unverified"})
            .to_string(),
    )
}

#[cfg(target_os = "linux")]
fn owner_details(pid: u32) -> io::Result<(u32, Option<String>, String, String)> {
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned();
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let end = stat
        .rfind(')')
        .ok_or_else(|| io::Error::other("malformed process stat"))?;
    let fields: Vec<_> = stat[end + 1..].split_whitespace().collect();
    let start = fields
        .get(19)
        .ok_or_else(|| io::Error::other("process start time is unavailable"))?;
    let command = fs::read_to_string(format!("/proc/{pid}/comm"))?
        .trim()
        .to_owned();
    let uid = fs::metadata(format!("/proc/{pid}"))?.uid();
    Ok((
        uid,
        Some(format!("linux:{boot_id}")),
        format!("linux:{start}"),
        command,
    ))
}

#[cfg(target_os = "macos")]
fn owner_details(pid: u32) -> io::Result<(u32, Option<String>, String, String)> {
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "uid=,lstart=,comm="])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("producer process identity is unavailable"));
    }
    let value = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let mut fields = value.split_whitespace();
    let uid = fields
        .next()
        .ok_or_else(|| io::Error::other("producer user identity is unavailable"))?
        .parse::<u32>()
        .map_err(io::Error::other)?;
    let start = fields.by_ref().take(5).collect::<Vec<_>>().join(" ");
    let command = fields.collect::<Vec<_>>().join(" ");
    if start.is_empty() || command.is_empty() {
        return Err(io::Error::other("producer process identity is unavailable"));
    }
    Ok((uid, None, format!("macos:{start}"), command))
}

#[cfg(target_os = "linux")]
pub(crate) fn live_cwd_in(bundle: &Path) -> io::Result<bool> {
    Ok(fs::read_dir("/proc")?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
        })
        .filter_map(|entry| fs::read_link(entry.path().join("cwd")).ok())
        .any(|cwd| cwd.starts_with(bundle)))
}

#[cfg(target_os = "macos")]
pub(crate) fn live_cwd_in(bundle: &Path) -> io::Result<bool> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::other("process table unavailable"));
    }
    let mut pids = vec![0; count as usize * 2];
    let bytes = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if count <= 0 || count as usize >= pids.len() {
        return Err(io::Error::other("incomplete process table"));
    }
    Ok(pids.into_iter().take(count as usize).any(|pid| {
        let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        if unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        } != size
        {
            return false;
        }
        let path = unsafe { info.assume_init() }.pvi_cdir.vip_path;
        let bytes = unsafe {
            std::slice::from_raw_parts(path.as_ptr().cast(), std::mem::size_of_val(&path))
        };
        std::ffi::CStr::from_bytes_until_nul(bytes)
            .is_ok_and(|cwd| Path::new(OsStr::from_bytes(cwd.to_bytes())).starts_with(bundle))
    }))
}

pub(crate) fn caller_owner() -> io::Result<ProcessOwner> {
    process_owner(unsafe { libc::getppid() } as u32)
}

pub(crate) fn process_owner(pid: u32) -> io::Result<ProcessOwner> {
    if pid <= 1 {
        return Err(io::Error::other("producer process is unavailable"));
    }
    let (uid, host_boot_id, started, command) = owner_details(pid)?;
    let raw = unsafe { libc::getpgid(pid as libc::pid_t) };
    // Only a process that leads its own group owns that group's descendants.
    // A process that inherited a shared harness group cannot be attributed
    // ownership of it (unrelated siblings would make every lease look live).
    let pgid = (raw > 0 && raw as u32 == pid).then_some(raw as u32);
    Ok(ProcessOwner {
        pid,
        uid,
        host_boot_id,
        started,
        command,
        pgid,
    })
}

/// `staged` names where a bundle's directory now lives while `bundle` is the
/// path its lease was recorded under: identity is read from `staged`.
pub(crate) fn bundle_data(
    bundle: &Path,
    root: &Path,
    staged: Option<&Path>,
) -> io::Result<(BundleLease, Option<FinishEvent>)> {
    let (absolute, metadata) = if let Some(staged) = staged {
        (bundle.to_path_buf(), fs::symlink_metadata(staged)?)
    } else {
        if fs::symlink_metadata(bundle)?.file_type().is_symlink() {
            return Err(invalid("lease path cannot be a symlink"));
        }
        let absolute = bundle.canonicalize()?;
        let metadata = fs::symlink_metadata(&absolute)?;
        (absolute, metadata)
    };
    let digest = Sha256::digest(absolute.as_os_str().as_bytes());
    let record = records(RECORDS_DIR)?.join(format!("{digest:x}.json"));
    let lease: BundleLease =
        serde_json::from_slice(&fs::read(&record)?).map_err(io::Error::other)?;
    let root_dev = fs::symlink_metadata(root)?.dev();
    let valid_kind = if matches!(lease.kind, BundleKind::TempFile) {
        absolute.parent() == Some(root)
            && is_temp_root(root)
            && metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
    } else {
        absolute.starts_with(root.join(RUNS_DIR)) && metadata.is_dir()
    };
    if !valid_kind
        || lease.schema_version != 1
        || lease.root != root
        || lease.filepath != absolute
        || metadata.dev() != root_dev
        || lease.inode != metadata.ino()
    {
        return Err(io::Error::other(
            "lease does not match the current bundle identity",
        ));
    }
    let finish_path = record.with_extension("finished.json");
    let finish = match fs::read(finish_path) {
        Ok(bytes) => {
            let event: FinishEvent = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
            if event.bundle_id != lease.bundle_id
                || event.filepath != lease.filepath
                || event.owner != lease.owner
                || event.finished_epoch_nanos < lease.created_epoch_nanos
            {
                return Err(io::Error::other(
                    "finish event does not match the verified bundle lease",
                ));
            }
            Some(event)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok((lease, finish))
}

/// Read and validate a lease against the current Scratch root, bundle path and
/// filesystem identity. A finish event is accepted only for this lease's exact
/// identity and original producer incarnation.
pub fn lookup_bundle(bundle: &Path) -> io::Result<VerifiedBundle> {
    if let Some(temporary) = bundle.parent().filter(|parent| is_temp_root(parent)) {
        return lookup_bundle_under_root(bundle, temporary);
    }
    lookup_bundle_under_root(bundle, &scratch_root()?)
}

pub(crate) fn lookup_bundle_under_root(bundle: &Path, root: &Path) -> io::Result<VerifiedBundle> {
    lookup_bundle_at(bundle, root, None)
}

pub(crate) fn lookup_bundle_at(
    bundle: &Path,
    root: &Path,
    staged: Option<&Path>,
) -> io::Result<VerifiedBundle> {
    let (lease, finish) = bundle_data(bundle, root, staged)?;
    Ok(VerifiedBundle {
        owner_process_state: owner_process_state_for(&lease.owner, &lease.filepath),
        lease,
        finish,
    })
}

fn owner_process_state_for(expected: &ProcessOwner, bundle: &Path) -> OwnerProcessState {
    owner_process_state(expected, recorded_owner_group(bundle))
}

fn owner_process_state(expected: &ProcessOwner, recorded: RecordedGroup) -> OwnerProcessState {
    let recorded_group = match &recorded {
        RecordedGroup::Group(value) => Some(*value),
        _ => None,
    };
    let group_live = || {
        matches!(recorded, RecordedGroup::Unknown)
            || expected
                .pgid
                .into_iter()
                .chain(recorded_group)
                .any(group_has_members)
    };
    match owner_details(expected.pid) {
        Ok((uid, boot_id, started, _))
            if uid == expected.uid
                && boot_id == expected.host_boot_id
                && started == expected.started =>
        {
            OwnerProcessState::Live
        }
        // The pid was reused, but a recorded writer group can still be live.
        Ok(_) => {
            if group_live() {
                OwnerProcessState::Live
            } else {
                OwnerProcessState::IdentityChanged
            }
        }
        // Missing identity metadata (including Linux boot_id) is not proof
        // of exit. Signal zero sends no signal and ESRCH confirms absence.
        Err(_)
            if unsafe { libc::kill(expected.pid as libc::pid_t, 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) =>
        {
            if group_live() {
                OwnerProcessState::Live
            } else {
                OwnerProcessState::Exited
            }
        }
        Err(_) => OwnerProcessState::Unavailable,
    }
}

/// True when the bundle's recorded writer process group (the `.group`
/// sidecar written by a managed run) still has a live member, or its record
/// is unreadable. Missing sidecar means not a managed writer group.
#[cfg(target_os = "macos")]
pub(crate) fn recorded_writer_group_live(
    bundle: &Path,
    owner_pid: u32,
    owner_pgid: Option<u32>,
) -> bool {
    // The owner itself is in its own group; only *other* live members are
    // writer descendants. Counting the owner would make owner_clear
    // unreachable for every live owner.
    if owner_pgid.is_some_and(|pgid| group_has_members_except(pgid, owner_pid)) {
        return true;
    }
    match recorded_owner_group(bundle) {
        RecordedGroup::Unknown => true,
        RecordedGroup::Group(pgid) => group_has_members_except(pgid, owner_pid),
        RecordedGroup::None => false,
    }
}

/// True when the recorded lease owner pid is still the exact original process
/// (matching uid, boot id and start string). A reused pid returns false.
#[cfg(target_os = "macos")]
pub(crate) fn owner_identity_matches(expected: &ProcessOwner) -> bool {
    matches!(
        owner_details(expected.pid),
        Ok((uid, boot_id, started, _))
            if uid == expected.uid
                && boot_id == expected.host_boot_id
                && started == expected.started
    )
}

/// True when any live (non-zombie) process other than `exclude` is still in
/// process group `pgid`. Only the macOS completed-build clearance calls it.
#[cfg(target_os = "macos")]
fn group_has_members_except(pgid: u32, exclude: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = fs::read_dir("/proc") else {
            return true;
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => return true,
            };
            let name = entry.file_name();
            let Some(text) = name.to_str() else { continue };
            let Ok(pid) = text.parse::<u32>() else {
                continue;
            };
            if pid == exclude {
                continue;
            }
            let stat = match fs::read_to_string(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return true,
            };
            let Some(end) = stat.rfind(')') else {
                return true;
            };
            let fields: Vec<&str> = stat[end + 1..].split_whitespace().collect();
            if fields.first() == Some(&"Z") {
                continue;
            }
            match fields.get(2).and_then(|v| v.parse::<u32>().ok()) {
                Some(group) if group == pgid => return true,
                None => return true,
                _ => {}
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = Command::new("/bin/ps")
            .args(["-axo", "pid=,pgid=,stat="])
            .env("LC_ALL", "C")
            .output()
        else {
            return true;
        };
        if !output.status.success() {
            return true;
        }
        let mut parsed = 0usize;
        let mut found = false;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut fields = line.split_whitespace();
            let (Some(pid), Some(group)) = (
                fields.next().and_then(|v| v.parse::<u32>().ok()),
                fields.next().and_then(|v| v.parse::<u32>().ok()),
            ) else {
                // A malformed row could be the writer: uncertainty is live.
                return true;
            };
            let Some(state) = fields.next() else {
                // A truncated row cannot prove the writer absent.
                return true;
            };
            parsed += 1;
            if pid != exclude && group == pgid && !state.starts_with('Z') {
                found = true;
            }
        }
        // An empty or unparseable listing is not proof of absence.
        parsed == 0 || found
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (pgid, exclude);
        false
    }
}

/// True when any live (non-zombie) process is still in process group `pgid`.
fn group_has_members(pgid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = fs::read_dir("/proc") else {
            return true;
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                // An incomplete /proc scan must not read as "no members".
                Err(_) => return true,
            };
            let name = entry.file_name();
            let Some(text) = name.to_str() else { continue };
            if text.parse::<u32>().is_err() {
                continue;
            }
            let stat = match fs::read_to_string(entry.path().join("stat")) {
                Ok(stat) => stat,
                // A process that exited between readdir and open is genuinely
                // gone; any other read failure (permissions, I/O) must not be
                // mistaken for absence.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return true,
            };
            let Some(end) = stat.rfind(')') else {
                return true;
            };
            let fields: Vec<&str> = stat[end + 1..].split_whitespace().collect();
            // After comm: 0=state, 1=ppid, 2=pgrp.
            if fields.first() == Some(&"Z") {
                continue;
            }
            match fields.get(2).and_then(|v| v.parse::<u32>().ok()) {
                Some(group) if group == pgid => return true,
                None => return true,
                _ => {}
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = Command::new("/bin/ps")
            .args(["-axo", "pgid=,stat="])
            .env("LC_ALL", "C")
            .output()
        else {
            return true;
        };
        if !output.status.success() {
            return true;
        }
        let mut parsed = 0usize;
        let mut found = false;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut fields = line.split_whitespace();
            let Some(group) = fields.next().and_then(|v| v.parse::<u32>().ok()) else {
                // A malformed row could be the writer: uncertainty is live.
                return true;
            };
            let Some(state) = fields.next() else {
                // A truncated row cannot prove the writer absent.
                return true;
            };
            parsed += 1;
            if group == pgid && !state.starts_with('Z') {
                found = true;
            }
        }
        // Empty or unparseable output is not proof that the group is empty.
        parsed == 0 || found
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pgid;
        false
    }
}

fn create_bundle(args: &[OsString], system_tmp: bool) -> io::Result<String> {
    allocate(args, system_tmp, None)
}

pub(crate) fn allocate(
    args: &[OsString],
    system_tmp: bool,
    registered: Option<&Path>,
) -> io::Result<String> {
    if args.len() < 2 || (system_tmp && args.len() != 2) {
        return Err(invalid("usage: diskm scratch-new <repo> <purpose> [--kind scratch|build|evidence] [--owner-pid PID]"));
    }
    let repository = PathBuf::from(&args[0]).canonicalize()?;
    if !repository.is_dir() {
        return Err(invalid("repository must be a directory"));
    }
    let repo = repository
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|value| valid_slug(value))
        .ok_or_else(|| invalid("repository name must be a filesystem slug"))?;
    let purpose = args[1]
        .to_str()
        .filter(|value| valid_slug(value))
        .ok_or_else(|| invalid("purpose must be a filesystem slug"))?;
    let (kind_args, owner_pid) = match &args[2..] {
        [rest @ .., flag, value] if flag == "--owner-pid" && !system_tmp => {
            let pid = value
                .to_str()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|pid| *pid > 1)
                .ok_or_else(|| invalid("--owner-pid requires a process id"))?;
            (rest, Some(pid))
        }
        rest => (rest, None),
    };
    let kind_value = match kind_args {
        [] if system_tmp => "temp_file",
        [] => "scratch",
        [flag, value] if flag == "--kind" => value
            .to_str()
            .ok_or_else(|| invalid("kind must be UTF-8"))?,
        [value] if !value.to_string_lossy().starts_with('-') => value
            .to_str()
            .ok_or_else(|| invalid("kind must be UTF-8"))?,
        _ => {
            return Err(invalid("usage: diskm scratch-new <repo> <purpose> [--kind scratch|build|evidence] [--owner-pid PID]"))
        }
    };
    let kind = match kind_value {
        "temp_file" if system_tmp => BundleKind::TempFile,
        "scratch" => BundleKind::Scratch,
        "build" => BundleKind::Build,
        "evidence" => BundleKind::Evidence,
        _ => return Err(invalid("kind must be scratch, build, or evidence")),
    };
    let root = if let Some(expected) = registered {
        crate::verified_scratch_volume(Some(expected), false)?
            .ok_or_else(|| invalid("Scratch unavailable"))?
    } else if system_tmp {
        temp_path()?
    } else {
        scratch_root()?
    };
    let root_metadata = fs::metadata(&root)?;
    let caller = caller_owner();
    let creator = creator(caller.as_ref().ok().map(|p| p.command.as_str()));
    let owner = match owner_pid {
        Some(pid) => {
            let owner = process_owner(pid)?;
            if owner.uid != unsafe { libc::getuid() } {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "--owner-pid must name a process of the current user",
                ));
            }
            owner
        }
        None => caller?,
    };
    let created = now_ns()?;
    let date = crate::job_receipt::timestamp(SystemTime::now())?[..10].replace('-', "");
    let records = records(RECORDS_DIR)?;
    let mut id = format!("{purpose}-{}-{}", owner.pid, created);
    let path = if system_tmp {
        id = format!("diskm-temp-{id}");
        let path = root.join(&id);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        path
    } else {
        let repo_dir = root.join(RUNS_DIR).join(date).join(repo);
        fs::create_dir_all(&repo_dir)?;
        let path = repo_dir.join(&id);
        fs::create_dir(&path)?;
        path
    };
    let metadata = fs::symlink_metadata(&path)?;
    if (system_tmp && !metadata.is_file())
        || (!system_tmp && !metadata.is_dir())
        || metadata.dev() != root_metadata.dev()
    {
        return Err(io::Error::other(
            "new bundle is not on the registered Scratch filesystem",
        ));
    }
    let lease = BundleLease {
        schema_version: 1,
        bundle_id: id.clone(),
        kind,
        filepath: path.clone(),
        root: root.clone(),
        repository,
        owner,
        created_epoch_nanos: created,
        device: metadata.dev(),
        inode: metadata.ino(),
        filesystem_created_epoch_nanos: metadata.created().ok().and_then(to_ns),
        filesystem_modified_epoch_nanos: metadata.modified().ok().and_then(to_ns),
        filesystem_times_observed_epoch_nanos: now_ns()?,
        creator: Some(creator),
    };
    let digest = Sha256::digest(path.as_os_str().as_bytes());
    let record = records.join(format!("{digest:x}.json"));
    publish_lease(
        &record,
        &serde_json::to_vec(&lease).map_err(io::Error::other)?,
        None,
    )?;
    Ok(path.to_string_lossy().into_owned())
}

pub(crate) fn finish_bundle(args: &[OsString]) -> io::Result<String> {
    if !(1..=2).contains(&args.len()) {
        return Err(invalid(
            "usage: diskm scratch-finish <bundle-path> [completed|abandoned]",
        ));
    }
    let outcome = match args
        .get(1)
        .and_then(|value| value.to_str())
        .unwrap_or("completed")
    {
        "completed" => FinishOutcome::Completed,
        "abandoned" => FinishOutcome::Abandoned,
        _ => return Err(invalid("outcome must be completed or abandoned")),
    };
    let verified = lookup_bundle(Path::new(&args[0]))?;
    let lease = verified.lease;
    let caller = caller_owner()?;
    if caller.uid != lease.owner.uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "only the owning user may finish this run",
        ));
    }
    let event = FinishEvent {
        bundle_id: lease.bundle_id.clone(),
        filepath: lease.filepath.clone(),
        owner: lease.owner.clone(),
        outcome,
        finished_epoch_nanos: now_ns()?,
        finished_by: Some(caller),
    };
    let name = Path::new(&lease.filepath).as_os_str().as_bytes();
    let event_name = format!("{:x}.finished.json", Sha256::digest(name));
    let event_path = records(RECORDS_DIR)?.join(event_name);
    let data = serde_json::to_vec(&event).map_err(io::Error::other)?;
    match create_once(&event_path, &data) {
        Ok(()) => Ok(event_path.to_string_lossy().into_owned()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let saved: FinishEvent =
                serde_json::from_slice(&fs::read(event_path)?).map_err(io::Error::other)?;
            if saved.owner == event.owner && saved.outcome == event.outcome {
                Ok("already-finished".into())
            } else {
                Err(io::Error::other(
                    "bundle already has a different finish event",
                ))
            }
        }
        Err(error) => Err(error),
    }
}

fn inspect_bundle(args: &[OsString]) -> io::Result<String> {
    if args.len() != 1 {
        return Err(invalid("usage: diskm scratch-lease <bundle-path>"));
    }
    let path = Path::new(&args[0]);
    let verified = match lookup_bundle(path) {
        Ok(verified) => verified,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return shared_creator(path, crate::verified_scratch_volume(None, false)?, error);
        }
        Err(error) => return Err(error),
    };
    let mut lease = verified.lease;
    // This is a live observation of the directory's own mtime. Recursive content
    // freshness comes from the age scanner and has its own scan timestamp.
    let observed = fs::symlink_metadata(&lease.filepath)?;
    let root_dev = fs::symlink_metadata(&lease.root)?.dev();
    if observed.file_type().is_symlink()
        || observed.dev() != root_dev
        || observed.ino() != lease.inode
    {
        return Err(io::Error::other("bundle directory identity changed"));
    }
    lease.filesystem_modified_epoch_nanos = observed.modified().ok().and_then(to_ns);
    lease.filesystem_created_epoch_nanos = observed.created().ok().and_then(to_ns);
    lease.filesystem_times_observed_epoch_nanos = now_ns()?;
    serde_json::to_string(&serde_json::json!({
        "lease": lease,
        "finish": verified.finish,
        "owner_process_state": verified.owner_process_state,
    }))
    .map_err(io::Error::other)
}

/// What a lease written by the retired Python allocator says about a run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LegacyLease {
    Build { owner_live: bool },
    Worktree { owner_live: bool },
    OtherKind,
}

/// Publish producer ownership under the same lock held from final media
/// qualification through removal. A producer may only start after publication.
pub(crate) fn publish_lease(
    record: &Path,
    bytes: &[u8],
    deadline: Option<std::time::Instant>,
) -> io::Result<()> {
    let state = crate::job_receipt::state_dir(None)?;
    let _guard = crate::evidence_holds::UpdateLock::acquire_before(&state, deadline)?;
    create_once(record, bytes)
}

/// Reads native and legacy records in `worktree_leases/*.json`.
/// A record counts only when both its path and its recorded directory identity
/// match the run, so a replaced directory never inherits an old lease. Any
/// process holding a recorded owner PID keeps the run; a PID reused by an
/// unrelated process therefore errs toward keeping.
/// With `strict`, a record that cannot be read or parsed is an error rather
/// than skipped, so the caller cannot mistake it for "no lease".
pub(crate) fn legacy_lease(
    bundle: &Path,
    staged: Option<&Path>,
    strict: bool,
) -> io::Result<Option<LegacyLease>> {
    lease_at(bundle, staged.unwrap_or(bundle), strict, None)
}

fn any_native_lease(
    check_budget: impl Fn() -> io::Result<()>,
    mut matches: impl FnMut(&BundleLease) -> io::Result<bool>,
) -> io::Result<bool> {
    for entry in fs::read_dir(records(RECORDS_DIR)?)? {
        check_budget()?;
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().as_encoded_bytes();
        let hidden = name.starts_with(b".");
        if hidden || !name.ends_with(b".json") || name.ends_with(b".finished.json") {
            continue;
        }
        let bytes = crate::job_receipt::read_bounded(&path, 1 << 20)?;
        let lease: BundleLease = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if matches(&lease)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A worktree creator can release one exact checkout while its agent stays
/// alive. The acknowledgement pins the complete immutable lease record.
fn explicitly_released_worktree(
    record_path: &Path,
    bytes: &[u8],
    record: &serde_json::Value,
    original: &Path,
    metadata: &fs::Metadata,
) -> bool {
    if record["creator"] != "worktree-new"
        || record["kind"] != "worktree"
        || record["pending"] != false
        || record["path"].as_str() != original.to_str()
        || record["checkout_dev"].as_u64() != Some(metadata.dev())
        || record["checkout_ino"].as_u64() != Some(metadata.ino())
    {
        return false;
    }
    let Some(owners) = record["owners"]
        .as_array()
        .filter(|owners| !owners.is_empty())
    else {
        return false;
    };
    let unknown = |owner: &serde_json::Value| {
        owner["pid"].as_u64().is_none_or(|pid| pid <= 1)
            || owner["uid"].as_u64() != Some(u64::from(unsafe { libc::geteuid() }))
            || owner["command"].as_str().is_none_or(str::is_empty)
    };
    if unknown(&record["owner"]) || !owners.contains(&record["owner"]) || owners.iter().any(unknown)
    {
        return false;
    }
    let Some(stem) = record_path.file_stem() else {
        return false;
    };
    let Ok(state) = crate::job_receipt::state_dir(None) else {
        return false;
    };
    crate::owner_handoff::approved_digest(
        &state,
        &stem.to_string_lossy(),
        &format!("{:x}", Sha256::digest(bytes)),
    )
}

// The recorded device number can change on remount; `root` is the current volume.
pub(crate) fn moved_bundle(root: &Path, dirs: &std::collections::HashSet<u64>) -> io::Result<bool> {
    any_native_lease(
        || Ok(()),
        |lease| Ok(lease.root == root && dirs.contains(&lease.inode)),
    )
}

/// A trashed directory has lost its original pathname. Check every recorded
/// identity, including older matching leases, before considering it disposable.
pub(crate) fn lease_at(
    original: &Path,
    actual: &Path,
    strict: bool,
    moved: Option<(&std::collections::HashSet<u64>, std::time::Instant)>,
) -> io::Result<Option<LegacyLease>> {
    let metadata = fs::symlink_metadata(actual)?;
    let expired = || moved.is_some_and(|(_, end)| std::time::Instant::now() >= end);
    let timeout = || io::Error::other("lease scan deadline");
    let within_budget = || (!expired()).then_some(()).ok_or_else(timeout);
    if let Some((dirs, _)) = moved {
        if any_native_lease(within_budget, |lease| {
            if !dirs.contains(&lease.inode) {
                return Ok(false);
            }
            let state = owner_process_state_for(&lease.owner, &lease.filepath);
            Ok(crate::scratch_expired::lease_protects(&lease.kind, &state).is_some())
        })? {
            return Ok(Some(LegacyLease::Build { owner_live: true }));
        }
    }
    let directory = crate::job_receipt::state_dir(None)?.join("worktree_leases");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };

    // AGENTS.md:55-57. A stale lease must never mask a live owner of the same checkout.
    let mut inactive = None;
    for entry in entries {
        within_budget()?;
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().as_encoded_bytes();
        if path.extension() != Some(OsStr::new("json")) || name.starts_with(b".") {
            continue;
        }
        let bytes = match crate::job_receipt::read_bounded(&path, 1 << 20) {
            Ok(bytes) => bytes,
            Err(e) if strict && e.kind() != io::ErrorKind::NotFound => return Err(e),
            Err(_) => continue,
        };
        let record = match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(record) => record,
            Err(error) if strict => return Err(io::Error::other(error)),
            Err(_) => continue,
        };
        // Path and inode are independent ownership signals. A malformed
        // path must never suppress an otherwise matching identity.
        let dev = record["checkout_dev"].as_u64();
        let ino = record["checkout_ino"].as_u64();
        let same_inode = ino == Some(metadata.ino()) && dev.is_none_or(|d| d == metadata.dev());
        let Some(recorded) = record["path"].as_str().filter(|s| !s.is_empty()) else {
            if strict || same_inode {
                return Err(io::Error::other("legacy lease record has no usable path"));
            }
            continue;
        };
        if moved.is_none()
            && !same_inode
            && Path::new(recorded) != original
            && !fs::canonicalize(recorded).is_ok_and(|p| p == original)
        {
            continue;
        }
        let record_strict = strict || moved.is_none();
        if let Some((dirs, _)) = moved {
            // A replacement at the old name is not proof of identity. A
            // legacy Scratch record without an inode must retain its owner vote.
            let local = Path::new(recorded).starts_with(original);
            if !ino.map_or(local, |i| dirs.contains(&i)) {
                continue;
            }
        } else if record_strict && (dev.is_none() || ino.is_none()) {
            return Err(io::Error::other("invalid legacy lease identity"));
        } else if ino != Some(metadata.ino()) || dev.is_some_and(|dev| dev != metadata.dev()) {
            continue;
        }
        if record_strict && !record["owners"].is_array() {
            return Err(io::Error::other("legacy lease record has no owners list"));
        }
        let kind = record["kind"].as_str();
        use LegacyLease::{Build, OtherKind, Worktree};
        match (kind, &inactive) {
            (Some("worktree"), None | Some(Worktree { .. }))
            | (Some("build"), None | Some(Build { .. })) => {}
            _ => return Ok(Some(OtherKind)),
        }
        if kind == Some("worktree")
            && record["pending"].as_bool() == Some(false)
            && record.get("owner").is_some_and(serde_json::Value::is_null)
            && record["owners"].as_array().is_some_and(Vec::is_empty)
            && matches!(record["creator"].as_str(), Some("adopt" | "birth-audit"))
        {
            inactive = Some(LegacyLease::Worktree { owner_live: false });
            continue;
        }
        // An owner entry without a usable PID is an unknown owner; keep the run.
        // Only an absent top-level `owner` key is skipped; a null entry counts
        // as an owner without a PID.
        let listed = record["owners"].as_array().into_iter().flatten();
        let mut owners = listed.chain(record.get("owner")).peekable();
        let acknowledged_release = !strict
            && moved.is_none()
            && explicitly_released_worktree(&path, &bytes, &record, original, &metadata);
        let owner_live = !acknowledged_release
            && (owners.peek().is_none()
                || owners.any(|owner| {
                    let pid = owner["pid"].as_u64().unwrap_or(0);
                    let pid = libc::pid_t::try_from(pid).unwrap_or(0);
                    pid <= 1
                        || unsafe { libc::kill(pid, 0) } == 0
                        || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                }));
        let current = if kind == Some("worktree") {
            LegacyLease::Worktree { owner_live }
        } else {
            LegacyLease::Build { owner_live }
        };
        if owner_live {
            return Ok(Some(current));
        }
        inactive = Some(current);
    }
    Ok(inactive)
}

#[cfg(test)]
#[path = "../tests/unit/scratch_creator.rs"]
mod creator_tests;
