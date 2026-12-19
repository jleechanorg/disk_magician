//! Read-only placement and temporary Git pack observations.
use crate::{
    frontier,
    scratch_lease::{self, BundleKind, OwnerProcessState},
};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    ffi::{CString, OsString},
    fs, io,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    process::ExitCode,
};

const LIMIT: usize = 4096;

struct DirStream(*mut libc::DIR);
impl Drop for DirStream {
    fn drop(&mut self) {
        unsafe {
            libc::closedir(self.0);
        }
    }
}

fn entry_stat(fd: i32, name: &std::ffi::CStr) -> io::Result<(u64, u64, u64, u64, i64, i64)> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            fd,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let s = unsafe { stat.assume_init() };
    if s.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not regular"));
    }
    #[cfg(target_os = "macos")]
    let dev = u64::try_from(s.st_dev).map_err(io::Error::other)?;
    #[cfg(target_os = "linux")]
    let dev = s.st_dev;
    Ok((
        dev,
        s.st_ino,
        s.st_size as u64,
        crate::scan::allocation_from_blocks(u64::try_from(s.st_blocks).map_err(io::Error::other)?),
        s.st_mtime,
        s.st_mtime_nsec,
    ))
}

#[cfg(target_os = "macos")]
fn clear_errno() {
    unsafe {
        *libc::__error() = 0;
    }
}
#[cfg(target_os = "linux")]
fn clear_errno() {
    unsafe {
        *libc::__errno_location() = 0;
    }
}

fn normalized(p: &Path) -> bool {
    p.is_absolute() && p.components().all(|c| !matches!(c, Component::ParentDir))
}
fn open_dir(p: &Path) -> io::Result<fs::File> {
    if !normalized(p) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid path"));
    }
    let mut fd = fs::File::open("/")?;
    for c in p.components().filter(|c| matches!(c, Component::Normal(_))) {
        let name = CString::new(c.as_os_str().as_bytes()).map_err(io::Error::other)?;
        let raw = unsafe {
            libc::openat(
                fd.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        fd = unsafe { fs::File::from_raw_fd(raw) };
    }
    Ok(fd)
}
fn dir(p: &Path) -> io::Result<fs::Metadata> {
    open_dir(p)?.metadata()
}

// Linux bind mounts can share a device with the enclosing run.
#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> io::Result<u64> {
    let fd = open_dir(path)?;
    fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| io::Error::other("mount identity unavailable"))
}

fn same_mount(run: &Path, out: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    return Ok(mount_id(run)? == mount_id(out)?);
    #[cfg(target_os = "macos")]
    {
        fn mount(path: &Path) -> io::Result<[libc::c_char; 1024]> {
            let fd = open_dir(path)?;
            let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
            if unsafe { libc::fstatfs(fd.as_raw_fd(), info.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { info.assume_init() }.f_mntonname)
        }
        Ok(mount(run)? == mount(out)?)
    }
}
fn under(child: &Path, parent: &Path) -> bool {
    child.ancestors().any(|p| {
        p == parent
            || fs::metadata(p)
                .ok()
                .zip(fs::metadata(parent).ok())
                .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
    })
}
fn protected(p: &Path) -> bool {
    std::env::var_os("HOME").is_some_and(|h| {
        PathBuf::from(h)
            .join(".gemini/antigravity-cli/conversations")
            .canonicalize()
            .ok()
            .is_some_and(|root| under(p, &root))
    })
}
fn scan_pack(p: &Path) -> io::Result<(u64, u64, [u64; 2])> {
    if p.file_name().and_then(|n| n.to_str()) != Some("pack")
        || p.parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            != Some("objects")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected objects/pack",
        ));
    }
    let alternates = p.parent().unwrap().join("info/alternates");
    if fs::symlink_metadata(&alternates).is_ok() {
        return Err(io::Error::other("alternate object store"));
    }
    let dirfd = open_dir(p)?;
    let before = dirfd.metadata()?;
    if protected(p) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "protected store",
        ));
    }
    let mut seen = HashSet::new();
    let mut sampled = Vec::new();
    let (mut count, mut bytes) = (0u64, 0u64);
    let duplicate = unsafe { libc::dup(dirfd.as_raw_fd()) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    let raw_stream = unsafe { libc::fdopendir(duplicate) };
    if raw_stream.is_null() {
        unsafe {
            libc::close(duplicate);
        }
        return Err(io::Error::last_os_error());
    }
    let stream = DirStream(raw_stream);
    let mut entries = 0usize;
    loop {
        clear_errno();
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(err);
            }
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        entries += 1;
        if entries > LIMIT {
            return Err(io::Error::other("entry limit"));
        }
        if name.to_str().is_err() {
            return Err(io::Error::other("non-UTF8 entry"));
        }
        if !frontier::temp_pack_name(std::ffi::OsStr::from_bytes(name.to_bytes())) {
            continue;
        }
        let stat = match entry_stat(dirfd.as_raw_fd(), name) {
            Ok(x) => x,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => continue,
            Err(e) => return Err(e),
        };
        if seen.insert((stat.0, stat.1)) {
            count += 1;
            bytes = bytes
                .checked_add(stat.3)
                .ok_or_else(|| io::Error::other("overflow"))?;
            sampled.push((name.to_owned(), stat));
        }
    }
    let after = dir(p)?;
    if before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
    {
        return Err(io::Error::other("directory changed"));
    }
    for (name, stat) in sampled {
        if entry_stat(dirfd.as_raw_fd(), &name)? != stat {
            return Err(io::Error::other("file changed"));
        }
    }
    Ok((count, bytes, [after.dev(), after.ino()]))
}
fn gap(gap: &str, run: Option<[u64; 2]>, place: Option<&str>) -> Value {
    json!({"v":1,"run":run,"placement":place,"pack":null,"temp_files":null,"allocated_bytes":null,"gap":gap})
}
fn observe(run: &Path, out: &Path, pack: &Path) -> (Value, bool) {
    let rm = match dir(run) {
        Ok(x) => x,
        Err(_) => return (gap("run", None, None), false),
    };
    let lease = match scratch_lease::lookup_bundle(run) {
        Ok(x) => x,
        Err(_) => return (gap("run", None, None), false),
    };
    let runs = lease.lease.root.join("runs");
    let bundle_id = lease.lease.bundle_id.clone();
    if lease.finish.is_some()
        || !matches!(lease.owner_process_state, OwnerProcessState::Live)
        || !matches!(lease.lease.kind, BundleKind::Build)
        || lease.lease.filepath != run
        || !under(run, &runs)
        || scratch_lease::temp_roots().is_ok_and(|v| v.iter().any(|x| x == &lease.lease.root))
    {
        return (gap("run", None, None), false);
    }
    sample(run, out, pack, [rm.dev(), rm.ino()], || {
        scratch_lease::lookup_bundle(run).is_ok_and(|l| {
            l.finish.is_none()
                && matches!(l.owner_process_state, OwnerProcessState::Live)
                && l.lease.bundle_id == bundle_id
        })
    })
}

#[cfg(test)]
#[path = "../tests/unit/growth.rs"]
mod tests;

fn sample(
    run: &Path,
    out: &Path,
    pack: &Path,
    id: [u64; 2],
    still_live: impl FnOnce() -> bool,
) -> (Value, bool) {
    let om = match dir(out) {
        Ok(x) => x,
        Err(_) => return (gap("output", Some(id), None), false),
    };
    let place = if under(out, run) {
        "in_run"
    } else {
        "outside_run"
    };
    if place == "in_run" && !same_mount(run, out).unwrap_or(false) {
        return (gap("output", Some(id), None), false);
    }
    let observation = scan_pack(pack);
    if !still_live() || !dir(run).is_ok_and(|m| [m.dev(), m.ino()] == id) {
        return (gap("run", None, None), false);
    }
    if !dir(out).is_ok_and(|m| (m.dev(), m.ino()) == (om.dev(), om.ino())) {
        return (gap("output", Some(id), None), false);
    }
    match observation {
        Ok((n, b, pid)) => (
            json!({"v":1,"run":id,"placement":place,"pack":pid,"temp_files":n,"allocated_bytes":b,"gap":null}),
            true,
        ),
        Err(_) => (gap("pack", Some(id), Some(place)), false),
    }
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "growth" {
        return None;
    }
    let usage = "usage: diskm growth --run PATH --output PATH --pack PATH";
    if args.len() != 7 {
        eprintln!("{usage}");
        return Some(ExitCode::from(2));
    }
    let (mut r, mut o, mut p) = (None, None, None);
    for pair in args[1..].chunks_exact(2) {
        let dst = match pair[0].to_str() {
            Some("--run") if r.is_none() => &mut r,
            Some("--output") if o.is_none() => &mut o,
            Some("--pack") if p.is_none() => &mut p,
            _ => {
                eprintln!("{usage}");
                return Some(ExitCode::from(2));
            }
        };
        *dst = Some(PathBuf::from(&pair[1]));
    }
    let (Some(r), Some(o), Some(p)) = (r, o, p) else {
        eprintln!("{usage}");
        return Some(ExitCode::from(2));
    };
    if [&r, &o, &p].iter().any(|x| !normalized(x)) {
        eprintln!("{usage}");
        return Some(ExitCode::from(2));
    }
    let (v, ok) = observe(&r, &o, &p);
    println!("{v}");
    Some(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(75)
    })
}
