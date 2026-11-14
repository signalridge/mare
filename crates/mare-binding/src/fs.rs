//! `mare.fs`: read/write, stat, list, walk (gitignore-aware), glob.

use std::path::{Path, PathBuf};

use mlua::{Lua, MultiValue, Table, Value};

use mare_shared::lua::{nil_err, rt_err};

/// A binary format recognized by its magic number.
fn sniff_kind(head: &[u8]) -> Option<&'static str> {
    const MAGIC: &[(&[u8], &str)] = &[
        (b"\x89PNG", "PNG image"),
        (b"\xff\xd8\xff", "JPEG image"),
        (b"GIF8", "GIF image"),
        (b"%PDF", "PDF document"),
        (b"PK\x03\x04", "zip archive"),
        (b"\x1f\x8b", "gzip archive"),
        (b"\x7fELF", "ELF executable"),
        (b"\xcf\xfa\xed\xfe", "Mach-O executable"),
        (b"\xca\xfe\xba\xbe", "Mach-O universal binary"),
        (b"MZ", "Windows executable"),
        (b"\0asm", "WebAssembly module"),
        (b"SQLite format 3\0", "SQLite database"),
        (b"(\xb5/\xfd", "zstd archive"),
    ];
    MAGIC.iter().find(|(m, _)| head.starts_with(m)).map(|(_, k)| *k)
}

pub fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    resolve(cwd, p)
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = mare_shared::paths::expand(p);
    if p.is_absolute() { p } else { cwd.join(p) }
}

fn mtime(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

struct WalkOpts {
    hidden: bool,
    gitignore: bool,
    max_depth: Option<usize>,
    limit: usize,
    glob: Option<globset::GlobSet>,
    dirs: bool,
}

fn walk(root: &Path, o: &WalkOpts) -> Vec<String> {
    let mut b = ignore::WalkBuilder::new(root);
    b.hidden(!o.hidden).git_ignore(o.gitignore).git_global(o.gitignore).git_exclude(o.gitignore).ignore(o.gitignore);
    b.max_depth(o.max_depth);
    b.filter_entry(|e| e.file_name() != ".git");
    let mut out = Vec::new();
    for e in b.build().flatten() {
        if e.depth() == 0 {
            continue;
        }
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir && !o.dirs {
            continue;
        }
        let rel = e.path().strip_prefix(root).unwrap_or(e.path());
        let rel_s = rel.to_string_lossy().into_owned();
        if let Some(g) = &o.glob
            && !g.is_match(rel)
        {
            continue;
        }
        out.push(if is_dir { format!("{rel_s}/") } else { rel_s });
        if out.len() >= o.limit {
            break;
        }
    }
    out
}

fn build_glob(patterns: &[String]) -> mlua::Result<globset::GlobSet> {
    let mut gb = globset::GlobSetBuilder::new();
    for p in patterns {
        let g = globset::GlobBuilder::new(p).literal_separator(false).build().map_err(rt_err)?;
        gb.add(g);
    }
    gb.build().map_err(rt_err)
}

/// Writable roots of the calling tool's sandbox (SPEC §3.6 part 2.6): a policy-checked write is
/// re-anchored to the root it was checked against when it actually happens.
pub type Beneath = Option<Vec<PathBuf>>;

/// The canonical writable root containing `path` and the path relative to it.
fn anchor(roots: &[PathBuf], path: &Path) -> Option<(PathBuf, PathBuf)> {
    let real = crate::ossandbox::resolve(path);
    roots
        .iter()
        .filter(|r| real.starts_with(r))
        .max_by_key(|r| r.components().count())
        .map(|r| (r.clone(), real.strip_prefix(r).unwrap_or(Path::new("")).to_path_buf()))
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

/// Linux: perform the write relative to the writable root with `open_beneath_fd(RESOLVE_BENEATH |
/// RESOLVE_NO_SYMLINKS)` — a directory or symlink swapped in between the policy check and the
/// write can't redirect it outside the root. `None` when openat2 is unavailable (kernel < 5.6,
/// or filtered): the caller falls back to the check-time guarantee (documented in SPEC §3.6).
#[cfg(target_os = "linux")]
fn write_beneath(
    root: &Path,
    rel: &Path,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
) -> Option<std::io::Result<()>> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let cs = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);

    let root_fd = match std::fs::File::open(root) {
        Ok(f) => OwnedFd::from(f),
        Err(e) => return Some(Err(e)),
    };
    let name = rel.file_name()?.to_owned();
    let parent = rel.parent().unwrap_or(Path::new(""));
    // the parent directory, beneath the root, creating missing components one by one
    let dir = {
        let mut cur = root_fd;
        for comp in parent.components() {
            let c = Path::new(comp.as_os_str());
            let next = match open_beneath_fd(cur.as_raw_fd(), c, libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)
            {
                Ok(fd) => fd,
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let cc = match cs(c) {
                        Ok(cc) => cc,
                        Err(e) => return Some(Err(e)),
                    };
                    if unsafe { libc::mkdirat(cur.as_raw_fd(), cc.as_ptr(), 0o777) } != 0 {
                        let e = std::io::Error::last_os_error();
                        if e.kind() != std::io::ErrorKind::AlreadyExists {
                            return Some(Err(e));
                        }
                    }
                    match open_beneath_fd(cur.as_raw_fd(), c, libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC, 0) {
                        Ok(fd) => fd,
                        Err(e) => return Some(Err(e)),
                    }
                }
                Err(e) => return Some(Err(e)),
            };
            cur = next;
        }
        // O_PATH can't be used as an *at() base for creation everywhere: reopen as a directory
        match open_beneath_fd(cur.as_raw_fd(), Path::new("."), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC, 0)
        {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => return None,
            Err(e) => return Some(Err(e)),
        }
    };
    let perm = mode.unwrap_or(0o666);
    let run = || -> std::io::Result<()> {
        let name_p = Path::new(&name);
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
            let fd = open_beneath_fd(
                dir.as_raw_fd(),
                tmp_p,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                0o600,
            )?;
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
    Some(run())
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

fn sync_parent_dirs(path: &Path, boundary: &Path, beneath: &Beneath) -> std::io::Result<()> {
    capture_directory_sync_plan(path, boundary, beneath)?.sync()
}

#[derive(Default)]
pub struct WriteOptions<'a> {
    pub append: bool,
    pub atomic: bool,
    pub create_new: bool,
    pub mode: Option<u32>,
    pub sync_boundary: Option<&'a Path>,
}

pub fn write_file(path: &Path, data: &[u8], options: WriteOptions<'_>, beneath: &Beneath) -> std::io::Result<()> {
    let WriteOptions { append, atomic, create_new, mode, sync_boundary } = options;
    let physical = crate::ossandbox::resolve(path);
    let boundary = match sync_boundary {
        Some(boundary) => {
            let boundary = crate::ossandbox::resolve(boundary);
            if !physical.parent().is_some_and(|parent| parent.starts_with(&boundary)) {
                return Err(std::io::Error::other("sync boundary must be a parent directory"));
            }
            if let Some(roots) = beneath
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
    write_file_inner(path, data, append, atomic, create_new, mode, beneath)?;
    if atomic && !append {
        sync_parent_dirs(&physical, &boundary, beneath)?;
    }
    Ok(())
}

fn write_file_inner(
    path: &Path,
    data: &[u8],
    append: bool,
    atomic: bool,
    create_new: bool,
    mode: Option<u32>,
    beneath: &Beneath,
) -> std::io::Result<()> {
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
    let path: &Path = &physical;
    if let Some(roots) = beneath {
        match anchor(roots, path) {
            Some((_root, _rel)) => {
                #[cfg(target_os = "linux")]
                if let Some(r) = write_beneath(&_root, &_rel, data, append, atomic, create_new, mode) {
                    return r;
                }
            }
            // checked as writable a moment ago, now resolves outside every root: swapped
            None if !crate::ossandbox::resolve(path).starts_with("/dev") => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "sandbox: {} changed after the policy check (now outside the writable roots)",
                        path.display()
                    ),
                ));
            }
            None => {}
        }
    }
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
    let open = |p: &Path, append: bool| -> std::io::Result<std::fs::File> {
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
            return mare_shared::private::open(&mut oo, p);
        }
        oo.open(p)
    };
    if atomic && !append {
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
        return mare_shared::paths::rename_retry(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        });
    }
    if create_new {
        #[cfg(windows)]
        if private {
            return mare_shared::private::create_new(path)?.write_all(data);
        }
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create_new(true);
        return oo.open(path)?.write_all(data);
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
    open(path, append)?.write_all(data)
}

/// Read a whole file, refusing one larger than `max` bytes — checked by the size first, and again
/// while reading (one byte past the cap), so growth after the stat is caught too.
pub fn read_capped(path: &Path, max: Option<u64>, shown: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let Some(max) = max else { return std::fs::read(path) };
    let too_large = |what: String| {
        std::io::Error::other(format!("cannot read {shown}: {what} exceeds the {max}-byte limit (too_large)"))
    };
    let f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    if size > max {
        return Err(too_large(format!("{size} bytes")));
    }
    let mut buf = Vec::with_capacity(size as usize);
    f.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(too_large("the content".into()));
    }
    Ok(buf)
}

/// Stream `path` line by line, keeping lines `offset..offset+limit` (1-based, without their line
/// breaks — like `str::lines`), counting all lines and hashing the whole content.
fn read_window(
    path: &Path,
    offset: usize,
    limit: usize,
    shown: &str,
) -> std::io::Result<(Vec<String>, usize, u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::BufRead;
    let f = std::fs::File::open(path)?;
    let mut r = std::io::BufReader::with_capacity(64 * 1024, f);
    let (mut hasher, mut size, mut total) = (Sha256::new(), 0u64, 0usize);
    let mut lines = Vec::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = r.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf);
        size += n as u64;
        total += 1;
        // a multi-byte UTF-8 character never contains a 0x0A byte, so lines validate on their own
        let body = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let text = std::str::from_utf8(body).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("cannot read {shown}: invalid UTF-8 text (not_text)"),
            )
        })?;
        if total >= offset && total - offset < limit {
            lines.push(text.to_string());
        }
    }
    Ok((lines, total, size, hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let t = lua.create_table()?;
    macro_rules! cwdc {
        () => {
            cwd.clone()
        };
    }

    let c = cwdc!();
    t.set("resolve", lua.create_function(move |_, p: String| Ok(resolve(&c, &p).to_string_lossy().into_owned()))?)?;
    // relative(p) -> p without the cwd in front when it lies below it, else p as given (what
    // tool results and views show; Windows spellings of the cwd fold to one: relpath.rs)
    let base = cwd.to_string_lossy().into_owned();
    t.set(
        "relative",
        lua.create_function(move |_, p: String| Ok(crate::relpath::relative_to(&p, &base).unwrap_or(p)))?,
    )?;
    // read / write / list run on the blocking pool (async): large files never stall the
    // single-threaded runtime. Call them from coroutines (all plugin code runs in one).
    // read(path, {max_bytes}?) -> content | nil, err. With max_bytes the size is checked first
    // and the read stops one byte past the cap, so a file that grows after the stat is still
    // refused (dsh fsio.ts readWholeBytes, FS_TOO_LARGE); the error ends in "(too_large)".
    let c = cwdc!();
    t.set(
        "read",
        lua.create_async_function(move |lua, (p, opts): (String, Option<Table>)| {
            let path = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "read", &path.to_string_lossy());
            let max = opts.and_then(|o| o.get::<Option<u64>>("max_bytes").ok().flatten());
            async move {
                denied?;
                let shown = p.clone();
                // the room for the NUL an external string appends is made here, off the Lua thread
                let r = tokio::task::spawn_blocking(move || {
                    read_capped(&path, max, &shown).map(|mut b| {
                        b.reserve_exact(1);
                        b
                    })
                })
                .await
                .map_err(rt_err)?;
                match r {
                    // handed to Lua as is (Lua 5.5 external string), never copied on the Lua
                    // thread: copying 128 MiB into fresh Lua memory stalled timers ~160 ms on
                    // Windows, where first-touch page faults are slow
                    Ok(b) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_external_string(b)?)])),
                    Err(e) => nil_err(&lua, e),
                }
            }
        })?,
    )?;
    // read_window(path, {offset=1, limit, max_bytes?}) -> {lines, total, size, hash} | nil, err
    // — streams the file line by line (dsh tool-fs read streams files ≥ 10 MiB): only the window
    // is kept, the whole content is hashed (sha256 hex, same as mare.crypto.sha256) for the
    // read-before-edit record; a line that isn't UTF-8 is a refusal ending in "(not_text)".
    let c = cwdc!();
    t.set(
        "read_window",
        lua.create_async_function(move |lua, (p, opts): (String, Option<Table>)| {
            let path = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "read", &path.to_string_lossy());
            let get = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<usize>>(k).ok().flatten());
            let (offset, limit) = (get("offset").unwrap_or(1).max(1), get("limit").unwrap_or(usize::MAX));
            async move {
                denied?;
                let shown = p.clone();
                let r = tokio::task::spawn_blocking(move || read_window(&path, offset, limit, &shown))
                    .await
                    .map_err(rt_err)?;
                match r {
                    Ok((lines, total, size, hash)) => {
                        let t = lua.create_table()?;
                        t.set("lines", lines)?;
                        t.set("total", total)?;
                        t.set("size", size)?;
                        t.set("hash", hash)?;
                        Ok(MultiValue::from_vec(vec![Value::Table(t)]))
                    }
                    Err(e) => nil_err(&lua, e),
                }
            }
        })?,
    )?;
    // write(path, data, {mode=0o600, append=false, atomic=false, create_new=false}) -> true | nil, err
    // (creates parent dirs; atomic = write a temp file, fsync, rename — for credentials etc.)
    let c = cwdc!();
    t.set(
        "write",
        lua.create_async_function(move |lua, (p, data, opts): (String, mlua::LuaString, Option<Table>)| {
            let path = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "write", &path.to_string_lossy());
            let data = data.as_bytes().to_vec();
            let flag = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten()).unwrap_or(false);
            let (append, atomic, create_new) = (flag("append"), flag("atomic"), flag("create_new"));
            let mode = opts.as_ref().and_then(|o| o.get::<Option<u32>>("mode").ok().flatten());
            let sync_boundary = opts
                .as_ref()
                .map(|o| o.get::<Option<String>>("sync_boundary"))
                .transpose()
                .map(|boundary| boundary.flatten().map(|p| resolve(&c, &p)));
            let boundary_denied = sync_boundary
                .as_ref()
                .ok()
                .and_then(|boundary| boundary.as_ref())
                .map(|boundary| crate::exec_ctx::check(&lua, "write", &boundary.to_string_lossy()))
                .transpose();
            // the roots the check was made against: the write is re-anchored to them
            let beneath: Beneath = crate::exec_ctx::active(&lua).ok().flatten().map(|a| a.policy.writable.clone());
            // inside a tool call: back up the original first (SPEC §5.4.1 snapshot journal)
            let snap = crate::snapshot::in_tool(&lua);
            async move {
                denied?;
                let sync_boundary = sync_boundary?;
                boundary_denied?;
                let r = tokio::task::spawn_blocking(move || {
                    if let Some(call) = &snap {
                        crate::snapshot::capture(&path, call.as_deref());
                    }
                    let r = write_file(
                        &path,
                        &data,
                        WriteOptions { append, atomic, create_new, mode, sync_boundary: sync_boundary.as_deref() },
                        &beneath,
                    );
                    if r.is_ok() && snap.is_some() {
                        crate::snapshot::after(&path);
                    }
                    r
                })
                .await
                .map_err(rt_err)?;
                match r {
                    Ok(()) => Ok(MultiValue::from_vec(vec![Value::Boolean(true)])),
                    Err(e) => nil_err(&lua, e),
                }
            }
        })?,
    )?;
    // realpath(path) -> canonical path, or the absolute path when it doesn't exist yet
    // (pi file-mutation-queue keys mutations of the same file by realpath)
    let c = cwdc!();
    t.set(
        "realpath",
        lua.create_function(move |lua, p: String| {
            let p = resolve(&c, &p);
            crate::exec_ctx::check(lua, "read", &p.to_string_lossy())?;
            Ok(dunce::canonicalize(&p).unwrap_or(p).to_string_lossy().into_owned())
        })?,
    )?;
    let c = cwdc!();
    t.set(
        "exists",
        lua.create_function(move |lua, p: String| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "read", &path.to_string_lossy())?;
            Ok(path.exists())
        })?,
    )?;
    // stat(path) -> {kind, size, mtime} | nil
    let c = cwdc!();
    t.set(
        "stat",
        lua.create_function(move |lua, p: String| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "read", &path.to_string_lossy())?;
            let Ok(m) = std::fs::metadata(path) else { return Ok(None) };
            let t = lua.create_table()?;
            t.set(
                "kind",
                if m.is_dir() {
                    "dir"
                } else if m.is_file() {
                    "file"
                } else {
                    "other"
                },
            )?;
            t.set("size", m.len())?;
            t.set("mtime", mtime(&m))?;
            // Unix permission bits (e.g. credential files must not be group/other-readable)
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                t.set("mode", m.permissions().mode() & 0o7777)?;
                // hard links to this file (edits of a linked file write in place to keep them)
                t.set("nlink", std::os::unix::fs::MetadataExt::nlink(&m))?;
            }
            Ok(Some(t))
        })?,
    )?;
    let c = cwdc!();
    t.set(
        "mkdir",
        lua.create_function(move |lua, p: String| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "write", &path.to_string_lossy())?;
            std::fs::create_dir_all(path).map_err(rt_err)
        })?,
    )?;
    let c = cwdc!();
    t.set(
        "remove",
        // async: removing a large tree must not block the Lua thread (SPEC §3.6 part five)
        lua.create_async_function(move |lua, (p, recursive): (String, Option<bool>)| {
            let path = resolve(&c, &p);
            let checked = crate::exec_ctx::check(&lua, "write", &path.to_string_lossy());
            let snap = crate::snapshot::in_tool(&lua);
            async move {
                checked?;
                tokio::task::spawn_blocking(move || {
                    if let Some(call) = &snap
                        && path.is_file()
                    {
                        crate::snapshot::capture(&path, call.as_deref());
                    }
                    if path.is_dir() {
                        if recursive.unwrap_or(false) {
                            std::fs::remove_dir_all(&path)
                        } else {
                            std::fs::remove_dir(&path)
                        }
                    } else {
                        std::fs::remove_file(&path)
                    }
                })
                .await
                .map_err(rt_err)?
                .map_err(rt_err)
            }
        })?,
    )?;
    let c = cwdc!();
    t.set(
        "rename",
        lua.create_function(move |lua, (a, b): (String, String)| {
            let (a, b) = (resolve(&c, &a), resolve(&c, &b));
            // Moving an unreadable file to a readable location would expose its contents;
            // snapshot capture also reads both paths before the rename.
            crate::exec_ctx::check_all(lua, "read", [&*a.to_string_lossy(), &*b.to_string_lossy()])?;
            crate::exec_ctx::check_all(lua, "write", [&*a.to_string_lossy(), &*b.to_string_lossy()])?;
            let snap = crate::snapshot::in_tool(lua);
            if let Some(call) = &snap {
                crate::snapshot::capture(&a, call.as_deref());
                crate::snapshot::capture(&b, call.as_deref());
            }
            std::fs::rename(&a, &b).map_err(rt_err)?;
            if snap.is_some() {
                crate::snapshot::after(&a);
                crate::snapshot::after(&b);
            }
            Ok(())
        })?,
    )?;
    // identity(path) -> "dev:ino" (Windows "volume:index") | nil: one key per file however the path
    // is spelled (read-before-edit records, file locks, the mutation queue — SPEC §8.1 part three)
    let c = cwdc!();
    t.set(
        "identity",
        lua.create_function(move |lua, p: String| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "read", &path.to_string_lossy())?;
            Ok(mare_store::file_identity(&path))
        })?,
    )?;
    // sniff(path) -> {binary, kind, size}: a look at the first 8 KiB only (dsh fs read rejects
    // binary files with their type and size; never loads a large binary to find out)
    let c = cwdc!();
    t.set(
        "sniff",
        lua.create_async_function(move |lua, p: String| {
            let path = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "read", &path.to_string_lossy());
            async move {
                denied?;
                let (head, size) = tokio::task::spawn_blocking(move || -> std::io::Result<(Vec<u8>, u64)> {
                    use std::io::Read;
                    let mut f = std::fs::File::open(&path)?;
                    let size = f.metadata()?.len();
                    let mut buf = vec![0u8; 8192];
                    let n = f.read(&mut buf)?;
                    buf.truncate(n);
                    Ok((buf, size))
                })
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                let kind = sniff_kind(&head);
                let binary = kind.is_some() || head.contains(&0);
                let t = lua.create_table()?;
                t.set("binary", binary)?;
                t.set("kind", kind.unwrap_or(if binary { "binary data" } else { "text" }))?;
                t.set("size", size)?;
                Ok(t)
            }
        })?,
    )?;
    // list(dir, {strict=false}) -> { {name, kind}, ... } sorted | nil, err (when strict)
    let c = cwdc!();
    t.set(
        "list",
        lua.create_async_function(move |lua, (p, opts): (String, Option<Table>)| {
            let dir = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "read", &dir.to_string_lossy());
            let policy = crate::exec_ctx::active(&lua).map(|a| a.map(|a| a.policy));
            let strict = opts
                .as_ref()
                .map(|o| o.get::<Option<bool>>("strict"))
                .transpose()
                .map(|v| v.flatten().unwrap_or(false));
            async move {
                denied?;
                let policy = policy?;
                let strict = strict?;
                let r = tokio::task::spawn_blocking(move || list_dir_entries(&dir, policy.as_ref(), strict))
                    .await
                    .map_err(rt_err)?;
                match r {
                    Ok(mut v) => {
                        v.sort();
                        let t = lua.create_table()?;
                        for (i, (n, d)) in v.into_iter().enumerate() {
                            let e = lua.create_table()?;
                            e.set("name", n)?;
                            e.set("kind", if d { "dir" } else { "file" })?;
                            t.set(i + 1, e)?;
                        }
                        Ok(MultiValue::from_vec(vec![Value::Table(t)]))
                    }
                    Err(e) => nil_err(&lua, e),
                }
            }
        })?,
    )?;
    // walk(dir, {hidden, gitignore=true, max_depth, limit=20000, glob, dirs}) -> relative paths
    let c = cwdc!();
    t.set(
        "walk",
        lua.create_async_function(move |lua, (p, opts): (Option<String>, Option<Table>)| {
            let root = resolve(&c, p.as_deref().unwrap_or("."));
            let denied = crate::exec_ctx::check(&lua, "read", &root.to_string_lossy());
            let recursive = crate::exec_ctx::refuse_deny_read(&lua, "mare.fs.walk");
            async move {
                denied?;
                recursive?;
                let get_b =
                    |k: &str, d: bool| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten()).unwrap_or(d);
                let globs: Option<Vec<String>> = match opts.as_ref().map(|o| o.get::<Value>("glob")).transpose()? {
                    Some(Value::String(s)) => Some(vec![s.to_str()?.to_string()]),
                    Some(Value::Table(t)) => Some(t.sequence_values::<String>().collect::<mlua::Result<_>>()?),
                    _ => None,
                };
                let o = WalkOpts {
                    hidden: get_b("hidden", false),
                    gitignore: get_b("gitignore", true),
                    dirs: get_b("dirs", false),
                    max_depth: opts.as_ref().and_then(|o| o.get::<Option<usize>>("max_depth").ok().flatten()),
                    limit: opts.as_ref().and_then(|o| o.get::<Option<usize>>("limit").ok().flatten()).unwrap_or(20000),
                    glob: globs.map(|g| build_glob(&g)).transpose()?,
                };
                tokio::task::spawn_blocking(move || walk(&root, &o)).await.map_err(rt_err)
            }
        })?,
    )?;
    // index(dir, {hidden, gitignore=true, dirs, limit=50000}) -> an incrementally refreshed file
    // list (`@` completion; super::fileindex): idx:refresh{min_interval_ms} -> generation,
    // idx:files() -> relative paths
    let c = cwdc!();
    t.set(
        "index",
        lua.create_function(move |lua, (p, opts): (Option<String>, Option<Table>)| {
            let root = resolve(&c, p.as_deref().unwrap_or("."));
            crate::exec_ctx::check(lua, "read", &root.to_string_lossy())?;
            crate::exec_ctx::refuse_deny_read(lua, "mare.fs.index")?;
            let get_b =
                |k: &str, d: bool| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten()).unwrap_or(d);
            let o = super::fileindex::Opts {
                hidden: get_b("hidden", false),
                gitignore: get_b("gitignore", true),
                dirs: get_b("dirs", false),
                limit: opts.as_ref().and_then(|o| o.get::<Option<usize>>("limit").ok().flatten()).unwrap_or(50000),
            };
            Ok(super::fileindex::create(lua, root, o))
        })?,
    )?;
    t.set("cwd", cwd.to_string_lossy().into_owned())?;
    t.set("home", dirs::home_dir().map(|p| p.to_string_lossy().into_owned()))?;
    t.set("sep", std::path::MAIN_SEPARATOR.to_string())?;
    mare.set("fs", t)?;
    Ok(())
}

fn list_dir_entries(
    dir: &Path,
    policy: Option<&crate::ossandbox::Policy>,
    strict: bool,
) -> std::io::Result<Vec<(String, bool)>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if strict => return Err(e),
        Err(_) => return Ok(Vec::new()),
    };
    let mut v = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if strict => return Err(e),
            Err(_) => continue,
        };
        let path = entry.path();
        if policy.is_some_and(|p| !p.can_read(&path)) {
            if strict {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("read_dir blocked by policy for {}", path.display()),
                ));
            }
            continue;
        }
        v.push((entry.file_name().to_string_lossy().into_owned(), path.is_dir()));
    }
    Ok(v)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_validates_boundary_and_propagates_directory_sync_failure() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let boundary = root.path().join("boundary");
        let objects = boundary.join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        let path = objects.join("image.bin");
        let other = root.path().join("other");
        std::fs::create_dir(&other).unwrap();
        assert!(
            write_file(
                &path,
                b"bytes",
                WriteOptions { atomic: true, sync_boundary: Some(&other), ..Default::default() },
                &None
            )
            .is_err()
        );
        assert!(!path.exists(), "invalid boundary is rejected before writing");
        assert!(
            write_file(
                &path,
                b"bytes",
                WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
                &Some(vec![objects.clone()])
            )
            .is_err()
        );
        // The object directory already exists, possibly created by a concurrent first saver.
        // A write can succeed with execute/write permission while directory fsync cannot open
        // the vouched boundary. Publication must report that real OS error.
        std::fs::set_permissions(&boundary, std::fs::Permissions::from_mode(0o300)).unwrap();
        let result = write_file(
            &path,
            b"complete",
            WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
            &None,
        );
        std::fs::set_permissions(&boundary, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err(), "directory sync failure must prevent acknowledgement");
        assert_eq!(std::fs::read(&path).unwrap(), b"complete");
        write_file(
            &path,
            b"retry",
            WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
            &None,
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"retry");
    }

    #[test]
    fn directory_sync_refuses_a_symlink_replaced_after_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(root.join("objects")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let physical = root.join("objects/image.bin");
        std::fs::remove_dir(root.join("objects")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("objects")).unwrap();
        assert!(
            sync_parent_dirs(&physical, &root, &Some(vec![root.clone()])).is_err(),
            "sync must open relative to the controlled root without following a swapped symlink"
        );
    }

    #[test]
    fn captured_directory_sync_plan_never_reopens_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let objects = dir.path().join("objects");
        let saved = dir.path().join("saved");
        std::fs::create_dir(&objects).unwrap();
        let plan = capture_directory_sync_plan(&objects.join("image.bin"), dir.path(), &None).unwrap();
        let held = plan.directories[0].1.metadata().unwrap();
        std::fs::rename(&objects, &saved).unwrap();
        std::fs::create_dir(&objects).unwrap();
        assert!(
            plan.sync().is_err(),
            "a new directory at the old name cannot stand in for the held publication directory"
        );
        use std::os::unix::fs::MetadataExt;
        assert_eq!(plan.directories[0].1.metadata().unwrap().ino(), held.ino());
    }

    /// the cap holds at the size check and again while reading: exactly at the cap is fine, a
    /// file that is bigger than its stat said (here a FIFO: size 0, then 100 bytes) is refused
    #[test]
    fn read_capped_checks_the_size_and_the_bytes_read() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f");
        std::fs::write(&f, [b'x'; 64]).unwrap();
        assert_eq!(read_capped(&f, Some(64), "f").unwrap().len(), 64);
        assert!(read_capped(&f, Some(63), "f").unwrap_err().to_string().contains("(too_large)"));
        let fifo = dir.path().join("p");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let w = fifo.clone();
        let t = std::thread::spawn(move || {
            use std::io::Write;
            let _ = std::fs::OpenOptions::new().write(true).open(w).and_then(|mut p| p.write_all(&[b'y'; 100]));
        });
        let e = read_capped(&fifo, Some(64), "p").unwrap_err().to_string();
        assert!(e.contains("the content exceeds") && e.contains("(too_large)"), "{e}");
        t.join().unwrap();
    }

    #[test]
    fn list_dir_entries_strict_surfaces_missing_and_unreadable_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(list_dir_entries(&empty, None, true).unwrap(), vec![]);

        let missing = dir.path().join("missing");
        assert!(list_dir_entries(&missing, None, false).unwrap().is_empty());
        assert_eq!(list_dir_entries(&missing, None, true).unwrap_err().kind(), std::io::ErrorKind::NotFound);

        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.txt"), "hi").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let non_strict = list_dir_entries(&locked, None, false);
        let strict = list_dir_entries(&locked, None, true);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(non_strict.unwrap().is_empty());
        assert_eq!(strict.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
    }
}
