//! Log rotation over anchored, verified log files.

use serde_json::{json, Value};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_LOG_MAX_BYTES: u64 = 64 * 1024 * 1024;
const DELETION_LOG_NAME: &[u8] = b"disk-magician-deletions.log";

fn is_rotatable_log(raw: &[u8]) -> bool {
    raw.starts_with(b"disk-magician-") && raw.ends_with(b".log") && raw != DELETION_LOG_NAME
}

pub struct AnchoredDir {
    pub file: fs::File,
    pub dir_fd: libc::c_int,
}

fn open_anchored_dir(dir: &Path) -> io::Result<AnchoredDir> {
    use std::ffi::CString;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    if !dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory must be absolute",
        ));
    }
    let raw_path = dir
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "directory must be UTF-8"))?;
    if raw_path.split('/').any(|part| part == "." || part == "..") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory must not contain . or ..",
        ));
    }
    let root_c = CString::new("/").unwrap();
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut current = unsafe { fs::File::from_raw_fd(root_fd) };
    for component in dir.components() {
        let std::path::Component::Normal(part) = component else {
            if matches!(component, std::path::Component::RootDir) {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory must not contain . or ..",
            ));
        };
        let name = part.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "directory must be UTF-8")
        })?;
        let name = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in directory"))?;
        let next = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "directory path contains a symlink or non-directory",
                ));
            }
            return Err(error);
        }
        current = unsafe { fs::File::from_raw_fd(next) };
    }
    let dir_fd = current.as_raw_fd();
    Ok(AnchoredDir {
        file: current,
        dir_fd,
    })
}

unsafe fn errno_location() -> *mut libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    {
        libc::__error()
    }
}

fn anchored_names(dir: &AnchoredDir) -> Result<Vec<Vec<u8>>, String> {
    use std::ffi::CStr;
    let dup = unsafe { libc::dup(dir.dir_fd) };
    if dup < 0 {
        return Err(format!("dup: {}", io::Error::last_os_error()));
    }
    let stream = unsafe { libc::fdopendir(dup) };
    if stream.is_null() {
        let e = io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(format!("fdopendir: {e}"));
    }
    let mut names = Vec::new();
    let mut error = None;
    loop {
        unsafe { *errno_location() = 0 };
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let errno = unsafe { *errno_location() };
            if errno != 0 {
                error = Some(format!("readdir: {}", io::Error::from_raw_os_error(errno)));
            }
            break;
        }
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        names.push(bytes.to_vec());
    }
    unsafe { libc::closedir(stream) };
    if let Some(error) = error {
        return Err(error);
    }
    names.sort();
    Ok(names)
}

pub struct RotateOptions {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub clean: bool,
}

pub fn rotate_logs(options: &RotateOptions) -> io::Result<(Value, u8)> {
    use std::ffi::CString;
    use std::os::unix::io::FromRawFd;
    if options.max_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "max-bytes must be positive",
        ));
    }
    let anchored = match open_anchored_dir(&options.dir) {
        Ok(a) => a,
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => return Err(error),
        Err(error) => {
            return Ok((
                json!({"logs": [], "truncated_bytes": 0,
                "errors": [{"path": options.dir.to_string_lossy(), "stage": "dir_walk", "error": error.to_string()}]}),
                75,
            ));
        }
    };
    let names = match anchored_names(&anchored) {
        Ok(n) => n,
        Err(error) => {
            return Ok((
                json!({"logs": [], "truncated_bytes": 0,
                "errors": [{"path": options.dir.to_string_lossy(), "stage": "read_dir", "error": error}]}),
                75,
            ));
        }
    };
    let mut logs = Vec::new();
    let mut errors = Vec::new();
    let mut truncated_bytes: u64 = 0;
    for raw in names {
        if !is_rotatable_log(&raw) {
            continue;
        }
        let name = match std::str::from_utf8(&raw) {
            Ok(name) => name.to_owned(),
            Err(_) => {
                let display = String::from_utf8_lossy(&raw).into_owned();
                let path = options.dir.join(&display).to_string_lossy().into_owned();
                errors.push(
                    json!({"path": path, "stage": "name", "error": "non-UTF-8 log filename"}),
                );
                logs.push(json!({"path": path, "verdict": "error"}));
                continue;
            }
        };
        let path_string = options.dir.join(&name).to_string_lossy().into_owned();
        let Ok(name_c) = CString::new(name.as_bytes()) else {
            errors.push(json!({"path": path_string, "stage": "name", "error": "NUL in name"}));
            logs.push(json!({"path": path_string, "verdict": "error"}));
            continue;
        };
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                anchored.dir_fd,
                name_c.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            errors.push(json!({"path": path_string, "stage": "fstatat", "error": io::Error::last_os_error().to_string()}));
            logs.push(json!({"path": path_string, "verdict": "error"}));
            continue;
        }
        let is_reg = (stat.st_mode & libc::S_IFMT) == libc::S_IFREG;
        if !is_reg || stat.st_uid != unsafe { libc::geteuid() } {
            continue;
        }
        let Ok(size) = u64::try_from(stat.st_size) else {
            errors.push(json!({"path": path_string, "stage": "size", "error": "negative size"}));
            logs.push(json!({"path": path_string, "verdict": "error"}));
            continue;
        };
        if stat.st_nlink != 1 {
            logs.push(
                json!({"path": path_string, "size_bytes": size, "verdict": "skipped:hardlink"}),
            );
            continue;
        }
        if size <= options.max_bytes {
            continue;
        }
        let mut row = json!({"path": path_string, "size_bytes": size, "before_bytes": size, "verdict": "would_truncate"});
        if options.clean {
            let Some((dev, ino)) = stat_dev_ino(&stat) else {
                errors.push(json!({"path": path_string, "stage": "identity", "error": "identity conversion"}));
                row["verdict"] = json!("error");
                logs.push(row);
                continue;
            };
            let fd = unsafe {
                libc::openat(
                    anchored.dir_fd,
                    name_c.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                errors.push(json!({"path": path_string, "stage": "openat", "error": io::Error::last_os_error().to_string()}));
                row["verdict"] = json!("error");
                logs.push(row);
                continue;
            }
            let file = unsafe { fs::File::from_raw_fd(fd) };
            let check = match file.metadata() {
                Ok(m) => m,
                Err(error) => {
                    errors.push(
                        json!({"path": path_string, "stage": "fstat", "error": error.to_string()}),
                    );
                    row["verdict"] = json!("error");
                    logs.push(row);
                    continue;
                }
            };
            if !check.is_file()
                || check.uid() != unsafe { libc::geteuid() }
                || check.dev() != dev
                || check.ino() != ino
                || check.nlink() != 1
            {
                errors.push(json!({"path": path_string, "stage": "identity", "error": "candidate identity changed before open"}));
                row["verdict"] = json!("skipped:changed");
                logs.push(row);
                continue;
            }
            if check.len() <= options.max_bytes {
                row["size_bytes"] = json!(check.len());
                row["before_bytes"] = json!(check.len());
                row["verdict"] = json!("skipped:changed");
                logs.push(row);
                continue;
            }
            let before = check.len();
            row["before_bytes"] = json!(before);
            if let Err(error) = file.set_len(0) {
                errors.push(
                    json!({"path": path_string, "stage": "truncate", "error": error.to_string()}),
                );
                row["verdict"] = json!("error");
            } else {
                truncated_bytes = truncated_bytes.saturating_add(before);
                row["truncated"] = json!(true);
                let sync_error = file.sync_all().err().map(|e| e.to_string());
                if let Some(error) = &sync_error {
                    errors.push(json!({"path": path_string, "stage": "sync", "error": error}));
                }
                let after = match file.metadata() {
                    Ok(m) => Some(m.len()),
                    Err(error) => {
                        row["after_error"] = json!(error.to_string());
                        errors.push(json!({"path": path_string, "stage": "post_sync_fstat", "error": error.to_string()}));
                        None
                    }
                };
                row["after_bytes"] = json!(after);
                row["verdict"] = json!(if sync_error.is_some() {
                    "truncated_sync_error"
                } else if after.is_none() {
                    "truncated_after_unavailable"
                } else {
                    "truncated"
                });
            }
        }
        logs.push(row);
    }
    let code = if errors.is_empty() { 0 } else { 75 };
    Ok((
        json!({"logs": logs, "truncated_bytes": truncated_bytes, "errors": errors}),
        code,
    ))
}

pub fn dispatch(args: &[std::ffi::OsString]) -> Option<std::process::ExitCode> {
    if args.first()?.to_str()? != "rotate-logs" {
        return None;
    }
    let mut dir = None;
    let mut max_bytes = DEFAULT_LOG_MAX_BYTES;
    let mut clean = false;
    let mut seen = std::collections::BTreeSet::new();
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].to_str().unwrap_or("");
        if flag == "--help" || flag == "-h" {
            println!("diskm rotate-logs --dir DIR [--max-bytes N] [--clean] [--json]");
            return Some(std::process::ExitCode::SUCCESS);
        }
        if !matches!(flag, "--dir" | "--max-bytes" | "--clean" | "--json") {
            eprintln!("diskm rotate-logs: unknown option {flag}");
            return Some(std::process::ExitCode::from(2));
        }
        if !seen.insert(flag.to_owned()) {
            eprintln!("diskm rotate-logs: repeated option {flag}");
            return Some(std::process::ExitCode::from(2));
        }
        if flag == "--clean" || flag == "--json" {
            clean |= flag == "--clean";
            i += 1;
            continue;
        }
        let Some(value) = args.get(i + 1).and_then(|s| s.to_str()) else {
            eprintln!("diskm rotate-logs: missing value for {flag}");
            return Some(std::process::ExitCode::from(2));
        };
        match flag {
            "--dir" => dir = Some(PathBuf::from(value)),
            "--max-bytes" => match value.parse::<u64>() {
                Ok(n) if n > 0 => max_bytes = n,
                _ => {
                    eprintln!("diskm rotate-logs: max-bytes must be positive");
                    return Some(std::process::ExitCode::from(2));
                }
            },
            _ => unreachable!(),
        }
        i += 2;
    }
    let result = dir
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--dir is required"))
        .and_then(|dir| {
            rotate_logs(&RotateOptions {
                dir,
                max_bytes,
                clean,
            })
        });
    Some(match result {
        Ok((value, code)) => {
            println!("{}", value);
            std::process::ExitCode::from(code)
        }
        Err(error) => {
            eprintln!("diskm rotate-logs: {error}");
            std::process::ExitCode::from(if error.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                75
            })
        }
    })
}

#[cfg(target_os = "macos")]
fn stat_dev_ino(stat: &libc::stat) -> Option<(u64, u64)> {
    Some((u64::try_from(stat.st_dev).ok()?, stat.st_ino))
}
#[cfg(target_os = "linux")]
fn stat_dev_ino(stat: &libc::stat) -> Option<(u64, u64)> {
    Some((stat.st_dev, stat.st_ino))
}
