// exec-ctx: not a tool entry (anchored-open helpers split from fs/write.rs; gated by callers in fs/lua_api.rs)
use super::*;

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
pub(super) fn open_parent_dir_from_root(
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
pub(super) fn write_dir_fd(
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

pub(super) fn write_anchored(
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
pub(super) fn write_anchored_windows(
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
