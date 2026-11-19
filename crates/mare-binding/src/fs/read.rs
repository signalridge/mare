//! File reading and binary sniffing helpers for `mare.fs`.

use std::path::Path;

/// A binary format recognized by its magic number.
pub(super) fn sniff_kind(head: &[u8]) -> Option<&'static str> {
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

/// Read an already-opened file, refusing one larger than `max` bytes — checked by the size first,
/// and again while reading (one byte past the cap), so growth after the stat is caught too.
pub fn read_file_capped(f: std::fs::File, max: Option<u64>, shown: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let meta = f.metadata()?;
    #[cfg(unix)]
    let regular_or_fifo = {
        use std::os::unix::fs::FileTypeExt;
        meta.is_file() || meta.file_type().is_fifo()
    };
    #[cfg(not(unix))]
    let regular_or_fifo = meta.is_file();
    if meta.file_type().is_symlink() || !regular_or_fifo {
        return Err(std::io::Error::other(format!("cannot read {shown}: not a regular file")));
    }
    let Some(max) = max else {
        let mut f = f;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        return Ok(buf);
    };
    let too_large = |what: String| {
        std::io::Error::other(format!("cannot read {shown}: {what} exceeds the {max}-byte limit (too_large)"))
    };
    let size = meta.len();
    if size > max {
        return Err(too_large(format!("{size} bytes")));
    }
    #[cfg(any(test, debug_assertions))]
    testing::run_read_capped_after_stat_hook();
    let mut buf = Vec::with_capacity(size as usize);
    f.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(too_large("the content".into()));
    }
    Ok(buf)
}

#[cfg(any(test, debug_assertions))]
pub mod testing {
    use std::sync::{Mutex, OnceLock};

    type AfterStatHook = Box<dyn FnOnce() + Send>;
    static HOOK: OnceLock<Mutex<Option<AfterStatHook>>> = OnceLock::new();

    pub fn set_read_capped_after_stat_hook(hook: impl FnOnce() + Send + 'static) {
        *HOOK.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(Box::new(hook));
    }

    pub(super) fn run_read_capped_after_stat_hook() {
        if let Some(lock) = HOOK.get()
            && let Some(hook) = lock.lock().unwrap().take()
        {
            hook();
        }
    }
}

/// Read a whole file, refusing one larger than `max` bytes — checked by the size first, and again
/// while reading (one byte past the cap), so growth after the stat is caught too.
pub fn read_capped(path: &Path, max: Option<u64>, shown: &str) -> std::io::Result<Vec<u8>> {
    read_file_capped(std::fs::File::open(path)?, max, shown)
}

pub(super) fn resolve_policies(
    lua: &mlua::Lua,
    opts: Option<&mlua::Table>,
    cwd: &Path,
) -> mlua::Result<Vec<crate::ossandbox::Policy>> {
    let mut out = Vec::new();
    let use_session = opts.and_then(|o| o.get::<Option<bool>>("session_policy").ok().flatten()).unwrap_or(false);
    if use_session
        && mare_shared::exec_ctx::current(lua).is_none()
        && let Some(pol) = crate::ossandbox::enforce_ceiling(lua, crate::ossandbox::current(lua))
    {
        out.push(pol);
    }
    let Some(opts) = opts else {
        return Ok(out);
    };
    let Some(val) = opts.get::<Option<mlua::Value>>("policies")? else {
        return Ok(out);
    };
    let mlua::Value::Table(t) = val else {
        return Err(mlua::Error::RuntimeError("policies must be a table".into()));
    };
    for item in t.sequence_values::<mlua::Value>() {
        if let Some(pol) = crate::ossandbox::Policy::from_lua(lua, &item?, cwd)? {
            out.push(pol);
        }
    }
    Ok(out)
}

pub(super) fn check_policies_op(
    policies: &[crate::ossandbox::Policy],
    op: &str,
    path: &Path,
    cwd: &Path,
) -> std::io::Result<()> {
    let target = path.to_string_lossy();
    for pol in policies {
        if let Err(err) = pol.check(op, &target, cwd) {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, pol.denial_marker(&err)));
        }
    }
    Ok(())
}

pub(super) fn check_policies_read(
    policies: &[crate::ossandbox::Policy],
    path: &Path,
    cwd: &Path,
) -> std::io::Result<()> {
    check_policies_op(policies, "read", path, cwd)
}

pub(super) fn check_with_resolved<E>(
    path: &Path,
    physical: &Path,
    mut check: impl FnMut(&Path) -> Result<(), E>,
) -> Result<(), E> {
    check(path)?;
    if physical != path {
        check(physical)?;
    }
    Ok(())
}

pub(super) fn check_read_resolved(
    policies: &[crate::ossandbox::Policy],
    path: &Path,
    physical: &Path,
    cwd: &Path,
) -> std::io::Result<()> {
    check_with_resolved(path, physical, |target| check_policies_read(policies, target, cwd))
}

pub(super) fn check_read_with_symlink(
    policies: &[crate::ossandbox::Policy],
    path: &Path,
    cwd: &Path,
) -> std::io::Result<std::path::PathBuf> {
    let physical = crate::ossandbox::resolve(path);
    check_read_resolved(policies, path, &physical, cwd)?;
    Ok(physical)
}

/// Stream `path` line by line, keeping lines `offset..offset+limit` (1-based, without their line
/// breaks — like `str::lines`), counting all lines and hashing the whole content.
pub(super) fn read_window(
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
