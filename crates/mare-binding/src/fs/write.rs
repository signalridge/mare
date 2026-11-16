//! Atomic, sandbox-anchored, and directory-synced file writes for `mare.fs`.

use std::path::{Path, PathBuf};

/// Writable roots of the calling tool's sandbox (SPEC §3.6 part 2.6): a policy-checked write is
/// re-anchored to the root it was checked against when it actually happens.
pub type Beneath = Option<Vec<PathBuf>>;

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteSeamPoint {
    BeforeAnchor,
    AfterOpenDirBeforeResolve,
    AfterPostOpenCheckBeforeWrite,
}

#[cfg(test)]
type WriteSeamHook = Box<dyn FnMut() -> std::io::Result<()>>;

#[cfg(test)]
thread_local! {
    static WRITE_SEAM: std::cell::RefCell<Option<(WriteSeamPoint, WriteSeamHook)>> =
        std::cell::RefCell::new(None);
}

/// Test seam (unit tests only): register a one-shot deterministic barrier at `point`.
#[cfg(test)]
pub(super) fn set_write_seam(point: WriteSeamPoint, f: impl FnMut() -> std::io::Result<()> + 'static) {
    WRITE_SEAM.with(|cell| {
        *cell.borrow_mut() = Some((point, Box::new(f)));
    });
}

#[cfg(test)]
fn fire_write_seam(point: WriteSeamPoint) -> std::io::Result<()> {
    let hook = WRITE_SEAM.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.as_ref().is_some_and(|(p, _)| *p == point) { guard.take().map(|(_, f)| f) } else { None }
    });
    if let Some(mut f) = hook { f() } else { Ok(()) }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(comp),
            },
            _ => out.push(comp),
        }
    }
    out
}

/// The canonical writable root containing the already-resolved `physical` path and the path
/// relative to it. Never re-resolves symlinks after the policy check.
fn anchor(roots: &[PathBuf], physical: &Path) -> Option<(PathBuf, PathBuf)> {
    roots
        .iter()
        .filter(|r| physical.starts_with(r))
        .max_by_key(|r| r.components().count())
        .map(|r| (r.clone(), physical.strip_prefix(r).unwrap_or(Path::new("")).to_path_buf()))
}

#[cfg(target_os = "linux")]
pub(crate) fn open_beneath_fd(dir: i32, p: &Path, flags: i32, mode: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = flags as u64;
    how.mode = mode as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let fd = unsafe {
        libc::syscall(libc::SYS_openat2, dir, c.as_ptr(), &how as *const libc::open_how, size_of::<libc::open_how>())
    };
    if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) }) }
}

#[cfg(target_os = "linux")]
fn write_dir_fd_beneath(
    dir: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
) -> Option<std::io::Result<()>> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let cs = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);

    let perm = mode.unwrap_or(0o666);
    let run = || -> std::io::Result<()> {
        let name_p = Path::new(name);
        if atomic && !append {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let tmp = format!(
                ".{}.tmp-{}-{}",
                name.to_string_lossy(),
                std::process::id(),
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let tmp_p = Path::new(&tmp);
            // private (0600) while being written; the final mode is applied before publishing
            // (dsh fs-local fsio.ts)
            let fd = match open_beneath_fd(
                dir.as_raw_fd(),
                tmp_p,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                0o600,
            ) {
                Ok(fd) => fd,
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOSYS));
                }
                Err(e) => return Err(e),
            };
            let mut f = std::fs::File::from(fd);
            let res = (|| {
                f.write_all(data)?;
                if let Some(m) = mode {
                    unsafe { libc::fchmod(f.as_raw_fd(), m as libc::mode_t) };
                } else if open_beneath_fd(dir.as_raw_fd(), name_p, libc::O_PATH | libc::O_CLOEXEC, 0).is_err() {
                    // a new file: the usual default mode, not 0600
                    let umask = unsafe { libc::umask(0o022) };
                    unsafe { libc::umask(umask) };
                    unsafe { libc::fchmod(f.as_raw_fd(), 0o666 & !umask) };
                }
                // replacing an existing file keeps its permissions (unless a mode was asked for)
                if mode.is_none()
                    && let Ok(existing) = open_beneath_fd(dir.as_raw_fd(), name_p, libc::O_PATH | libc::O_CLOEXEC, 0)
                {
                    let mut st: libc::stat = unsafe { std::mem::zeroed() };
                    if unsafe { libc::fstat(existing.as_raw_fd(), &mut st) } == 0 {
                        unsafe { libc::fchmod(f.as_raw_fd(), st.st_mode & 0o7777) };
                    }
                }
                f.sync_all()
            })();
            drop(f);
            let (tc, nc) = (cs(tmp_p)?, cs(name_p)?);
            let res = res.and_then(|()| {
                let rc = if create_new {
                    unsafe { libc::linkat(dir.as_raw_fd(), tc.as_ptr(), dir.as_raw_fd(), nc.as_ptr(), 0) }
                } else {
                    unsafe { libc::renameat(dir.as_raw_fd(), tc.as_ptr(), dir.as_raw_fd(), nc.as_ptr()) }
                };
                if rc != 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            });
            if create_new || res.is_err() {
                unsafe { libc::unlinkat(dir.as_raw_fd(), tc.as_ptr(), 0) };
            }
            return res;
        }
        let mut flags = libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC;
        flags |= if create_new {
            libc::O_EXCL
        } else if append {
            libc::O_APPEND
        } else {
            libc::O_TRUNC
        };
        let fd = open_beneath_fd(dir.as_raw_fd(), name_p, flags, perm)?;
        let mut f = std::fs::File::from(fd);
        if let Some(m) = mode {
            unsafe { libc::fchmod(f.as_raw_fd(), m as libc::mode_t) };
        }
        f.write_all(data)
    };
    match run() {
        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => None,
        other => Some(other),
    }
}

#[cfg(target_os = "linux")]
fn write_beneath_fd(
    root_fd: std::os::fd::BorrowedFd<'_>,
    rel: &Path,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
) -> Option<std::io::Result<()>> {
    use std::ffi::CString;
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let cs = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);

    let name = rel.file_name()?.to_owned();
    let parent = rel.parent().unwrap_or(Path::new(""));
    let dir_mode: libc::mode_t = if mode.is_some_and(|m| m & 0o077 == 0) { 0o700 } else { 0o777 };
    // the parent directory, beneath the root, creating missing components one by one
    let dir = {
        let mut held: Option<OwnedFd> = None;
        for comp in parent.components() {
            let cur_fd = held.as_ref().map_or(root_fd.as_raw_fd(), |f| f.as_raw_fd());
            let c = Path::new(comp.as_os_str());
            let next = match open_beneath_fd(cur_fd, c, libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC, 0) {
                Ok(fd) => fd,
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let cc = match cs(c) {
                        Ok(cc) => cc,
                        Err(e) => return Some(Err(e)),
                    };
                    if unsafe { libc::mkdirat(cur_fd, cc.as_ptr(), dir_mode) } != 0 {
                        let e = std::io::Error::last_os_error();
                        if e.kind() != std::io::ErrorKind::AlreadyExists {
                            return Some(Err(e));
                        }
                    }
                    match open_beneath_fd(cur_fd, c, libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC, 0) {
                        Ok(fd) => fd,
                        Err(e) => return Some(Err(e)),
                    }
                }
                Err(e) => return Some(Err(e)),
            };
            held = Some(next);
        }
        let cur_fd = held.as_ref().map_or(root_fd.as_raw_fd(), |f| f.as_raw_fd());
        // O_PATH can't be used as an *at() base for creation everywhere: reopen as a directory
        match open_beneath_fd(cur_fd, Path::new("."), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => return None,
            Err(e) => return Some(Err(e)),
        }
    };
    write_dir_fd_beneath(dir.as_fd(), &name, data, append, atomic, create_new, mode)
}

#[cfg(unix)]
fn verify_dir_identity(dir_fd: &std::os::fd::OwnedFd, expected: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let meta = std::fs::symlink_metadata(expected)?;
    if !meta.is_dir() || (st.st_dev as u64, st.st_ino as u64) != (meta.dev(), meta.ino()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("directory identity changed while opening {}", expected.display()),
        ));
    }
    Ok(())
}

/// Safely open the target parent directory beneath `root` without following symlinks in `rel`,
/// returning the open directory handle, its physical path, and the target file name.
#[cfg(unix)]
fn open_parent_dir_from_root(
    root: &Path,
    rel: &Path,
    mode: Option<u32>,
    policy: Option<&crate::ossandbox::Policy>,
) -> std::io::Result<(std::os::fd::OwnedFd, PathBuf, std::ffi::OsString)> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let cs = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
    let openat_dir_nofollow = |dir_fd: i32, name: &Path| -> std::io::Result<OwnedFd> {
        let c = cs(name)?;
        let fd = unsafe {
            libc::openat(dir_fd, c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0)
        };
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(fd) }) }
    };

    let name = rel
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name"))?
        .to_owned();
    let parent = rel.parent().unwrap_or(Path::new(""));
    let dir_mode: libc::mode_t = if mode.is_some_and(|m| m & 0o077 == 0) { 0o700 } else { 0o777 };
    let root_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)?;
    let mut cur: OwnedFd = root_file.into();
    let mut cur_path = root.to_path_buf();
    #[cfg(target_os = "linux")]
    let mut use_openat2 = true;

    for comp in parent.components() {
        let c = Path::new(comp.as_os_str());
        cur_path.push(c);
        #[cfg(target_os = "linux")]
        if use_openat2 {
            match open_beneath_fd(cur.as_raw_fd(), c, libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC, 0) {
                Ok(fd) => {
                    cur = fd;
                    continue;
                }
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                    use_openat2 = false;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Some(pol) = policy
                        && !pol.can_write(&cur_path)
                    {
                        return Err(deny_write(&cur_path, pol));
                    }
                    let cc = cs(c)?;
                    if unsafe { libc::mkdirat(cur.as_raw_fd(), cc.as_ptr(), dir_mode) } != 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() != std::io::ErrorKind::AlreadyExists {
                            return Err(err);
                        }
                    }
                    cur = open_beneath_fd(cur.as_raw_fd(), c, libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)?;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        cur = match openat_dir_nofollow(cur.as_raw_fd(), c) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(pol) = policy
                    && !pol.can_write(&cur_path)
                {
                    return Err(deny_write(&cur_path, pol));
                }
                let cc = cs(c)?;
                if unsafe { libc::mkdirat(cur.as_raw_fd(), cc.as_ptr(), dir_mode) } != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                }
                openat_dir_nofollow(cur.as_raw_fd(), c)?
            }
            Err(e) => return Err(e),
        };
    }

    #[cfg(target_os = "linux")]
    if use_openat2 && !parent.as_os_str().is_empty() {
        match open_beneath_fd(cur.as_raw_fd(), Path::new("."), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)
        {
            Ok(fd) => cur = fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                cur = openat_dir_nofollow(cur.as_raw_fd(), Path::new("."))?;
            }
            Err(e) => return Err(e),
        }
    }

    #[cfg(test)]
    fire_write_seam(WriteSeamPoint::AfterOpenDirBeforeResolve)?;

    let expected_parent = if parent.as_os_str().is_empty() { root.to_path_buf() } else { root.join(parent) };
    #[cfg(target_os = "linux")]
    let final_parent = match std::fs::read_link(format!("/proc/self/fd/{}", cur.as_raw_fd())) {
        Ok(p) if !p.to_string_lossy().ends_with(" (deleted)") => p,
        _ => {
            verify_dir_identity(&cur, &expected_parent)?;
            dunce::canonicalize(&expected_parent).unwrap_or(expected_parent)
        }
    };
    #[cfg(not(target_os = "linux"))]
    let final_parent = {
        verify_dir_identity(&cur, &expected_parent)?;
        dunce::canonicalize(&expected_parent).unwrap_or(expected_parent)
    };
    Ok((cur, final_parent, name))
}

#[cfg(unix)]
fn write_dir_fd_nofollow(
    dir: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let cs = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
    let openat_nofollow = |dir_fd: i32, name: &Path, flags: i32, mode: u32| -> std::io::Result<OwnedFd> {
        let c = cs(name)?;
        let fd = unsafe { libc::openat(dir_fd, c.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode) };
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(fd) }) }
    };

    let dir_fd = dir.as_raw_fd();
    let perm = mode.unwrap_or(0o666);
    let name_p = Path::new(name);
    if atomic && !append {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = format!(
            ".{}.tmp-{}-{}",
            name.to_string_lossy(),
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let tmp_p = Path::new(&tmp);
        let fd = openat_nofollow(dir_fd, tmp_p, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        let mut f = std::fs::File::from(fd);
        let nc = cs(name_p)?;
        let res = (|| {
            f.write_all(data)?;
            if let Some(m) = mode {
                unsafe { libc::fchmod(f.as_raw_fd(), m as libc::mode_t) };
            } else {
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstatat(dir_fd, nc.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0
                    && (st.st_mode & libc::S_IFMT) != libc::S_IFLNK
                {
                    unsafe { libc::fchmod(f.as_raw_fd(), st.st_mode & 0o7777) };
                } else {
                    let umask = unsafe { libc::umask(0o022) };
                    unsafe { libc::umask(umask) };
                    unsafe { libc::fchmod(f.as_raw_fd(), 0o666 & !umask) };
                }
            }
            f.sync_all()
        })();
        drop(f);
        let tc = cs(tmp_p)?;
        let res = res.and_then(|()| {
            let rc = if create_new {
                unsafe { libc::linkat(dir_fd, tc.as_ptr(), dir_fd, nc.as_ptr(), 0) }
            } else {
                unsafe { libc::renameat(dir_fd, tc.as_ptr(), dir_fd, nc.as_ptr()) }
            };
            if rc != 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        });
        if create_new || res.is_err() {
            unsafe { libc::unlinkat(dir_fd, tc.as_ptr(), 0) };
        }
        return res;
    }
    let mut flags = libc::O_WRONLY | libc::O_CREAT;
    flags |= if create_new {
        libc::O_EXCL
    } else if append {
        libc::O_APPEND
    } else {
        libc::O_TRUNC
    };
    let fd = openat_nofollow(dir_fd, name_p, flags, perm)?;
    let mut f = std::fs::File::from(fd);
    if let Some(m) = mode {
        unsafe { libc::fchmod(f.as_raw_fd(), m as libc::mode_t) };
    }
    f.write_all(data)
}

#[cfg(unix)]
fn write_dir_fd(
    dir: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(res) = write_dir_fd_beneath(dir, name, data, append, atomic, create_new, mode) {
        return res;
    }
    write_dir_fd_nofollow(dir, name, data, append, atomic, create_new, mode)
}

#[cfg(unix)]
fn write_anchored_nofollow(
    root_fd: std::os::fd::BorrowedFd<'_>,
    rel: &Path,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let cs = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
    let openat_nofollow = |dir_fd: i32, name: &Path, flags: i32, mode: u32| -> std::io::Result<OwnedFd> {
        let c = cs(name)?;
        let fd = unsafe { libc::openat(dir_fd, c.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode) };
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(fd) }) }
    };

    let name = rel
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name"))?
        .to_owned();
    let parent = rel.parent().unwrap_or(Path::new(""));
    let dir_mode: u32 = if mode.is_some_and(|m| m & 0o077 == 0) { 0o700 } else { 0o777 };
    let mut held: Option<OwnedFd> = None;
    for comp in parent.components() {
        let cur_fd = held.as_ref().map_or(root_fd.as_raw_fd(), |f| f.as_raw_fd());
        let c = Path::new(comp.as_os_str());
        let next = match openat_nofollow(cur_fd, c, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cc = cs(c)?;
                if unsafe { libc::mkdirat(cur_fd, cc.as_ptr(), dir_mode as libc::mode_t) } != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                }
                openat_nofollow(cur_fd, c, libc::O_RDONLY | libc::O_DIRECTORY, 0)?
            }
            Err(e) => return Err(e),
        };
        held = Some(next);
    }
    let dir = held.as_ref().map_or(root_fd, |f| f.as_fd());
    write_dir_fd_nofollow(dir, &name, data, append, atomic, create_new, mode)
}

fn write_anchored(
    root: &Path,
    path: &Path,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
) -> std::io::Result<()> {
    use std::path::Component;
    let norm_root = normalize_lexical(root);
    let norm_path = normalize_lexical(path);
    let rel = norm_path.strip_prefix(&norm_root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("anchored write path {} is outside root {}", path.display(), root.display()),
        )
    })?;
    if rel.as_os_str().is_empty()
        || rel.file_name().is_none()
        || !rel.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid anchored write relative path: {}", rel.display()),
        ));
    }
    let private = mode.is_some_and(|m| m & 0o077 == 0);
    if !norm_root.exists() {
        if private {
            mare_shared::private::create_dir_all(&norm_root)?;
        } else {
            std::fs::create_dir_all(&norm_root)?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        use std::os::unix::fs::OpenOptionsExt;
        let root_file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&norm_root)?;
        #[cfg(target_os = "linux")]
        if let Some(res) = write_beneath_fd(root_file.as_fd(), rel, data, append, atomic, create_new, mode) {
            return res;
        }
        write_anchored_nofollow(root_file.as_fd(), rel, data, append, atomic, create_new, mode)
    }
    #[cfg(windows)]
    {
        write_anchored_windows(&norm_root, rel, data, append, atomic, create_new, mode, private)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (data, append, atomic, create_new, mode, private);
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "anchored root writes are unsupported"))
    }
}

#[cfg(windows)]
fn is_windows_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn write_anchored_windows(
    norm_root: &Path,
    rel: &Path,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
    private: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let root_meta = std::fs::symlink_metadata(norm_root)?;
    if is_windows_reparse_or_symlink(&root_meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing reparse point as anchored root: {}", norm_root.display()),
        ));
    }
    let name =
        rel.file_name().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name"))?;
    let parent = rel.parent().unwrap_or(Path::new(""));
    let mut cur = norm_root.to_path_buf();
    for comp in parent.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_windows_reparse_or_symlink(&meta) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("refusing reparse point in anchored root write: {}", cur.display()),
                    ));
                }
                if !meta.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("not a directory: {}", cur.display()),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let res = if private { mare_shared::private::create_dir_new(&cur) } else { std::fs::create_dir(&cur) };
                match res {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let meta = std::fs::symlink_metadata(&cur)?;
                        if is_windows_reparse_or_symlink(&meta) || !meta.is_dir() {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                format!("refusing reparse point in anchored root write: {}", cur.display()),
                            ));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(e) => return Err(e),
        }
    }
    let target = cur.join(name);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if is_windows_reparse_or_symlink(&meta) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing reparse point target in anchored root write: {}", target.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if atomic && !append {
        return write_atomic_unanchored(&target, data, create_new, mode, private);
    }
    if create_new {
        if private {
            return mare_shared::private::create_new(&target)?.write_all(data);
        }
        return std::fs::OpenOptions::new().write(true).create_new(true).open(&target)?.write_all(data);
    }
    if private && target.exists() {
        mare_shared::private::restrict(&target)?;
    }
    let mut oo = std::fs::OpenOptions::new();
    oo.write(true).create(true);
    if append {
        oo.append(true);
    } else {
        oo.truncate(true);
    }
    if private {
        return mare_shared::private::open(&mut oo, &target)?.write_all(data);
    }
    oo.open(&target)?.write_all(data)
}

/// Write `data` to `path`. `atomic`: temp file + fsync + rename (readers never see a partial
/// file; an existing file keeps its permissions). `create_new`: fail with `AlreadyExists` if the
/// path exists — with `atomic`, the temp file is hard-linked into place so a file someone else
/// created meanwhile is never clobbered.
#[cfg(unix)]
pub(crate) fn open_sync_directory(path: &Path, root: Option<&Path>) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    #[cfg(not(target_os = "linux"))]
    use std::os::fd::FromRawFd;
    #[cfg(not(target_os = "linux"))]
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(root) = root else {
        return std::fs::File::open(path);
    };
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)?;
    let relative = path.strip_prefix(root).map_err(std::io::Error::other)?;
    #[cfg(target_os = "linux")]
    {
        let relative = if relative.as_os_str().is_empty() { Path::new(".") } else { relative };
        open_beneath_fd(directory.as_raw_fd(), relative, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)
            .map(std::fs::File::from)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut directory = directory;
        for component in relative.components() {
            let name = std::ffi::CString::new(component.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            directory = unsafe { std::fs::File::from_raw_fd(fd) };
        }
        Ok(directory)
    }
}

/// Directory handles captured once and synced without reopening a replacement path.
/// Callers may use the held leaf/parent handles for their own relative publication.
pub(crate) struct DirectorySyncPlan {
    #[cfg(unix)]
    pub(crate) directories: Vec<(PathBuf, std::fs::File)>,
}

impl DirectorySyncPlan {
    pub(crate) fn verify(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for (path, handle) in &self.directories {
                let held = handle.metadata()?;
                let named = std::fs::symlink_metadata(path)?;
                if !named.is_dir() || (held.dev(), held.ino()) != (named.dev(), named.ino()) {
                    return Err(std::io::Error::other("directory identity changed before durable publication"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn sync(&self) -> std::io::Result<()> {
        self.verify()?;
        #[cfg(unix)]
        for (_, handle) in &self.directories {
            handle.sync_all()?;
        }
        self.verify()
    }
}

/// Capture physical checked parents leaf-first through the caller's durable boundary.
pub(crate) fn capture_directory_sync_plan(
    path: &Path,
    boundary: &Path,
    beneath: &Beneath,
) -> std::io::Result<DirectorySyncPlan> {
    if !path.parent().is_some_and(|parent| parent.starts_with(boundary)) {
        return Err(std::io::Error::other("sync boundary must be a parent directory"));
    }
    #[cfg(unix)]
    {
        let mut directories = Vec::new();
        let root = match beneath {
            Some(roots) => Some(
                roots
                    .iter()
                    .filter(|root| path.starts_with(root) && boundary.starts_with(root))
                    .max_by_key(|root| root.components().count())
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "sync boundary is outside controlled roots",
                        )
                    })?
                    .as_path(),
            ),
            None => None,
        };
        for directory in path.ancestors().skip(1) {
            if !directory.as_os_str().is_empty() {
                let handle = open_sync_directory(directory, root)?;
                if !handle.metadata()?.is_dir() {
                    return Err(std::io::Error::other("sync parent is not a directory"));
                }
                directories.push((directory.to_path_buf(), handle));
            }
            if directory == boundary {
                break;
            }
        }

        let plan = DirectorySyncPlan { directories };
        plan.verify()?;
        Ok(plan)
    }
    #[cfg(not(unix))]
    {
        let _ = beneath;
        Ok(DirectorySyncPlan {})
    }
}

pub(super) fn sync_parent_dirs(path: &Path, boundary: &Path, beneath: &Beneath) -> std::io::Result<()> {
    capture_directory_sync_plan(path, boundary, beneath)?.sync()
}

#[derive(Default)]
pub struct WriteOptions<'a> {
    pub append: bool,
    pub atomic: bool,
    pub create_new: bool,
    pub mode: Option<u32>,
    pub sync_boundary: Option<&'a Path>,
    /// Trusted explicit root directory (e.g. quarantine) when not inside a tool sandbox.
    /// Writes are anchored to an open directory handle for this root, refusing any
    /// symlink in the relative path beneath it, with no `/dev` exception.
    pub anchored_root: Option<&'a Path>,
    /// Full effective sandbox write policy for controlled writes (`beneath`).
    /// Preserved across the async/blocking boundary so the write re-checks the full policy
    /// (including `.git`/`.mare` protected subpaths and `deny_read`) against the opened
    /// parent directory's physical path before writing through that handle.
    pub policy: Option<&'a crate::ossandbox::Policy>,
}

fn deny_write(path: &Path, policy: &crate::ossandbox::Policy) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!("sandbox: write {} denied {}", path.display(), policy.denied_marker()),
    )
}

pub fn write_file(path: &Path, data: &[u8], options: WriteOptions<'_>, beneath: &Beneath) -> std::io::Result<()> {
    let WriteOptions { append, atomic, create_new, mode, sync_boundary, anchored_root, policy } = options;
    if let Some(root) = anchored_root {
        let sync_plan = if atomic && !append {
            let norm_root = normalize_lexical(root);
            let norm_path = normalize_lexical(path);
            let boundary = match sync_boundary {
                Some(b) => {
                    let b = normalize_lexical(b);
                    if !norm_path.parent().is_some_and(|parent| parent.starts_with(&b)) {
                        return Err(std::io::Error::other("sync boundary must be a parent directory"));
                    }
                    if !b.starts_with(&norm_root) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "sync boundary is outside the write target's anchored root",
                        ));
                    }
                    b
                }
                None => norm_root.clone(),
            };
            Some((norm_root, norm_path, boundary))
        } else {
            None
        };
        write_anchored(root, path, data, append, atomic, create_new, mode)?;
        if let Some((norm_root, norm_path, boundary)) = sync_plan {
            let physical = crate::ossandbox::resolve(&norm_path);
            let physical_root = crate::ossandbox::resolve(&norm_root);
            let physical_boundary = crate::ossandbox::resolve(&boundary);
            let anchored_beneath = Some(vec![physical_root]);
            sync_parent_dirs(&physical, &physical_boundary, &anchored_beneath)?;
        }
        return Ok(());
    }
    if let Some(pol) = policy
        && !pol.can_write(path)
    {
        return Err(deny_write(path, pol));
    }
    let physical = crate::ossandbox::resolve(path);
    if let Some(pol) = policy
        && !pol.can_write(&physical)
    {
        return Err(deny_write(&physical, pol));
    }
    let effective_beneath: std::borrow::Cow<'_, Beneath> = match (policy, beneath) {
        (Some(pol), None) => std::borrow::Cow::Owned(Some(pol.writable.clone())),
        _ => std::borrow::Cow::Borrowed(beneath),
    };
    let boundary = match sync_boundary {
        Some(boundary) => {
            let boundary = crate::ossandbox::resolve(boundary);
            if !physical.parent().is_some_and(|parent| parent.starts_with(&boundary)) {
                return Err(std::io::Error::other("sync boundary must be a parent directory"));
            }
            if let Some(roots) = effective_beneath.as_ref()
                && !roots.iter().any(|root| physical.starts_with(root) && boundary.starts_with(root))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "sync boundary is outside the write target's controlled root",
                ));
            }
            boundary
        }
        None => physical
            .ancestors()
            .skip(1)
            .find(|directory| directory.is_dir())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
    };
    let final_target =
        write_file_inner(path, data, append, atomic, create_new, mode, effective_beneath.as_ref(), policy)?;
    if atomic && !append {
        sync_parent_dirs(&final_target, &boundary, effective_beneath.as_ref())?;
    }
    Ok(())
}

fn write_atomic_unanchored(
    path: &Path,
    data: &[u8],
    create_new: bool,
    mode: Option<u32>,
    private: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let _ = private;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("mare"),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // dsh fs-local fsio.ts: the temp file is created exclusively and private (0600) so
    // nobody can read or swap it while it is being written; the final mode (requested, or
    // the replaced file's) is applied just before it is published by rename
    let final_perms = match mode {
        #[cfg(unix)]
        Some(m) => {
            use std::os::unix::fs::PermissionsExt;
            Some(std::fs::Permissions::from_mode(m))
        }
        _ => std::fs::metadata(path).ok().map(|m| m.permissions()),
    };
    let mut oo = std::fs::OpenOptions::new();
    oo.write(true).create_new(true);
    #[cfg(unix)]
    if final_perms.is_some() {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(0o600);
    }
    #[cfg(windows)]
    let mut f = if private { mare_shared::private::create_new(&tmp)? } else { oo.open(&tmp)? };
    #[cfg(not(windows))]
    let mut f = oo.open(&tmp)?;
    let written = f.write_all(data).and_then(|()| f.sync_all());
    let written = written.and_then(|()| match &final_perms {
        Some(p) => f.set_permissions(p.clone()),
        None => Ok(()),
    });
    drop(f);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if create_new {
        // link fails if the target exists: no window where another creator's file is lost
        let r = std::fs::hard_link(&tmp, path);
        let _ = std::fs::remove_file(&tmp);
        return r;
    }
    mare_shared::paths::rename_retry(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[allow(clippy::too_many_arguments)]
fn write_file_inner(
    path: &Path,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
    beneath: &Beneath,
    policy: Option<&crate::ossandbox::Policy>,
) -> std::io::Result<PathBuf> {
    use std::io::Write;
    // test-only fault injection (debug builds only; release ignores it):
    // MARE_TEST_FS_FAULT=write-then-eio:<file name> writes half of the data to the target, then
    // fails with EIO — a write that errored after changing the file (apply_patch's `unknown`)
    #[cfg(debug_assertions)]
    if let Ok(f) = std::env::var("MARE_TEST_FS_FAULT")
        && let Some(name) = f.strip_prefix("write-then-eio:")
        && path.file_name().is_some_and(|n| n == name)
    {
        std::fs::write(path, &data[..data.len() / 2])?;
        return Err(std::io::Error::other("injected I/O error (MARE_TEST_FS_FAULT)"));
    }
    // act on the physical path the policy checked (symlinks resolved per component, `..` after
    // them, as the kernel does — dsh fs-sandbox index.ts:148-175): `ws/link/..` can't be checked
    // as `ws/` and then opened as link's parent, and a write through a link edits its target
    let physical = crate::ossandbox::resolve(path);
    if let Some(pol) = policy
        && (!pol.can_write(path) || !pol.can_write(&physical))
    {
        return Err(deny_write(&physical, pol));
    }
    let roots = policy.map(|pol| &pol.writable).or(beneath.as_ref());
    if let Some(roots) = roots
        && !crate::ossandbox::is_write_device(&physical)
    {
        #[cfg(test)]
        fire_write_seam(WriteSeamPoint::BeforeAnchor)?;
        let Some((root, rel)) = anchor(roots, &physical) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "sandbox: {} changed after the policy check (now outside the writable roots)",
                    physical.display()
                ),
            ));
        };
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let (dir_fd, final_parent, name) = open_parent_dir_from_root(&root, &rel, mode, policy)?;
            let final_target = final_parent.join(&name);
            if let Some(pol) = policy
                && !pol.can_write(&final_target)
            {
                return Err(deny_write(&final_target, pol));
            }
            #[cfg(test)]
            fire_write_seam(WriteSeamPoint::AfterPostOpenCheckBeforeWrite)?;
            write_dir_fd(dir_fd.as_fd(), &name, data, append, atomic, create_new, mode)?;
            return Ok(final_target);
        }
        #[cfg(windows)]
        {
            let private = mode.is_some_and(|m| m & 0o077 == 0);
            write_anchored_windows(&root, &rel, data, append, atomic, create_new, mode, private)?;
            return Ok(physical);
        }
    }
    let path: &Path = &physical;
    // a private file (mode without group/other bits: auth.json, state, locks); Windows has no mode
    // bits: such a file gets the private DACL instead (`mare_shared::private`), anything else
    // inherits the directory's ACL
    let private = mode.is_some_and(|m| m & 0o077 == 0);
    if let Some(d) = path.parent()
        && !d.exists()
    {
        // ... and private parent directories too (0700), whatever the umask; anything else uses
        // the defaults
        if private {
            mare_shared::private::create_dir_all(d)?;
        } else {
            std::fs::create_dir_all(d)?;
        }
    }
    if atomic && !append {
        write_atomic_unanchored(path, data, create_new, mode, private)?;
        return Ok(physical);
    }
    if create_new {
        #[cfg(windows)]
        if private {
            mare_shared::private::create_new(path)?.write_all(data)?;
            return Ok(physical);
        }
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create_new(true);
        oo.open(path)?.write_all(data)?;
        return Ok(physical);
    }
    #[cfg(unix)]
    if let Some(m) = mode
        && path.exists()
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(m))?;
    }
    // the chmod of an existing file
    #[cfg(windows)]
    if private && path.exists() {
        mare_shared::private::restrict(path)?;
    }
    let mut oo = std::fs::OpenOptions::new();
    oo.write(true).create(true);
    if append {
        oo.append(true);
    } else {
        oo.truncate(true);
    }
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(m);
    }
    #[cfg(windows)]
    if private {
        mare_shared::private::open(&mut oo, path)?.write_all(data)?;
        return Ok(physical);
    }
    oo.open(path)?.write_all(data)?;
    Ok(physical)
}
