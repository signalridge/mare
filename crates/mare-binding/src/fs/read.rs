// exec-ctx: not a tool entry (read helpers split from fs.rs; gated by callers in fs/lua_api.rs and store/attachments.rs)
//! File reading and binary sniffing helpers for `mare.fs`.

use std::path::Path;

use super::error::{FsFailure, FsResult};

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

const MAX_WINDOW_LINE_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_SNIFF_BYTES: usize = 8192;

pub(super) fn open_regular_nonblocking(path: &Path, shown: &str) -> FsResult<std::fs::File> {
    Ok(mare_shared::paths::open_regular_nonblocking(path, shown)?)
}

/// Read an already-opened file, refusing one larger than `max` bytes — checked by the size first,
/// and again while reading (one byte past the cap), so growth after the stat is caught too.
pub(super) fn read_file_capped_typed(f: std::fs::File, max: Option<u64>, shown: &str) -> FsResult<Vec<u8>> {
    #[cfg(any(test, debug_assertions))]
    return read_file_capped_typed_with_hook(f, max, shown, None);
    #[cfg(not(any(test, debug_assertions)))]
    return read_file_capped_typed_inner(f, max, shown);
}

#[cfg(any(test, debug_assertions))]
pub(super) fn read_file_capped_typed_with_hook(
    f: std::fs::File,
    max: Option<u64>,
    shown: &str,
    extra_hook: Option<testing::LuaAfterStatHook>,
) -> FsResult<Vec<u8>> {
    read_file_capped_typed_inner(f, max, shown, extra_hook)
}

fn read_file_capped_typed_inner(
    f: std::fs::File,
    max: Option<u64>,
    shown: &str,
    #[cfg(any(test, debug_assertions))] extra_hook: Option<testing::LuaAfterStatHook>,
) -> FsResult<Vec<u8>> {
    use std::io::Read;
    let meta = f.metadata()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(FsFailure::io_failed(format!("cannot read {shown}: not a regular file")));
    }
    let Some(max) = max else {
        let mut f = f;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        return Ok(buf);
    };
    let too_large = |what: String| {
        FsFailure::too_large(format!("cannot read {shown}: {what} exceeds the {max}-byte limit (too_large)"))
    };
    let size = meta.len();
    if size > max {
        return Err(too_large(format!("{size} bytes")));
    }
    #[cfg(any(test, debug_assertions))]
    {
        if let Some(hook) = extra_hook.and_then(|slot| slot.0.lock().unwrap().take()) {
            hook();
        } else {
            testing::run_read_capped_after_stat_hook();
        }
    }
    let mut buf = Vec::with_capacity(size as usize);
    f.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(too_large("the content".into()));
    }
    Ok(buf)
}

/// Read an already-opened file, refusing one larger than `max` bytes — checked by the size first,
/// and again while reading (one byte past the cap), so growth after the stat is caught too.
pub fn read_file_capped(f: std::fs::File, max: Option<u64>, shown: &str) -> std::io::Result<Vec<u8>> {
    read_file_capped_typed(f, max, shown).map_err(FsFailure::into_io_error)
}

#[cfg(any(test, debug_assertions))]
pub mod testing {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};

    type AfterStatHook = Box<dyn FnOnce() + Send>;
    thread_local! {
        static HOOK: RefCell<Option<AfterStatHook>> = const { RefCell::new(None) };
    }

    #[derive(Clone)]
    pub(in super::super) struct LuaAfterStatHook(pub(super) Arc<Mutex<Option<AfterStatHook>>>);

    #[derive(Clone)]
    pub(in super::super) struct LuaBeforeOpenHook(pub(super) Arc<Mutex<Option<AfterStatHook>>>);

    pub fn set_read_capped_after_stat_hook(hook: impl FnOnce() + Send + 'static) {
        HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(hook));
        });
    }

    pub fn set_read_capped_after_stat_hook_for_lua(lua: &mlua::Lua, hook: impl FnOnce() + Send + 'static) {
        lua.set_app_data(LuaAfterStatHook(Arc::new(Mutex::new(Some(Box::new(hook))))));
    }

    pub fn set_before_open_hook_for_lua(lua: &mlua::Lua, hook: impl FnOnce() + Send + 'static) {
        lua.set_app_data(LuaBeforeOpenHook(Arc::new(Mutex::new(Some(Box::new(hook))))));
    }

    pub(in super::super) fn clone_lua_after_stat_hook(lua: &mlua::Lua) -> Option<LuaAfterStatHook> {
        lua.app_data_ref::<LuaAfterStatHook>().map(|slot| slot.clone())
    }

    pub(in super::super) fn clone_lua_before_open_hook(lua: &mlua::Lua) -> Option<LuaBeforeOpenHook> {
        lua.app_data_ref::<LuaBeforeOpenHook>().map(|slot| slot.clone())
    }

    pub(super) fn run_read_capped_after_stat_hook() {
        let hook = HOOK.with(|cell| cell.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
}

pub(super) enum ReadOpenError {
    ActiveDenied(crate::ossandbox::Denial),
    Failure(FsFailure),
}

/// Open ONE regular file handle (no-follow or following `physical`) and verify/authorize the
/// actually-opened handle (`opened_path`) against both the active `exec_ctx` policy ceiling and
/// any explicit `opts.policies`.
#[allow(clippy::too_many_arguments)]
pub(super) fn open_authorized_regular(
    path: &Path,
    physical: &Path,
    no_follow: bool,
    active: Option<&(crate::ossandbox::Policy, std::path::PathBuf)>,
    policies: &[crate::ossandbox::Policy],
    policy_cwd: &Path,
    shown: &str,
    #[cfg(any(test, debug_assertions))] before_open_hook: Option<testing::LuaBeforeOpenHook>,
) -> Result<std::fs::File, ReadOpenError> {
    if !no_follow {
        if let Some((act_pol, act_cwd)) = active {
            check_with_resolved(
                path,
                physical,
                |target| match crate::ossandbox::access::resolve_and_check_read_policies(&[act_pol], target, act_cwd) {
                    Ok(_) => Ok(()),
                    Err(crate::ossandbox::access::ReadPoliciesError::Denied { denial, .. }) => {
                        Err(ReadOpenError::ActiveDenied(denial))
                    }
                    Err(crate::ossandbox::access::ReadPoliciesError::Io(e)) => {
                        Err(ReadOpenError::Failure(FsFailure::from_io(e)))
                    }
                },
            )?;
        }
        check_read_resolved(policies, path, physical, policy_cwd).map_err(ReadOpenError::Failure)?;
    }

    #[cfg(any(test, debug_assertions))]
    if let Some(hook) = before_open_hook.and_then(|slot| slot.0.lock().unwrap().take()) {
        hook();
    }

    let file = if no_follow {
        super::open_no_follow(path, None).map_err(|e| ReadOpenError::Failure(FsFailure::from_io(e)))?
    } else {
        open_regular_nonblocking(physical, shown).map_err(ReadOpenError::Failure)?
    };

    if active.is_some() || !policies.is_empty() {
        let opened = super::opened_path(&file).map_err(|e| ReadOpenError::Failure(FsFailure::from_io(e)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let fmeta = file.metadata().map_err(|e| ReadOpenError::Failure(FsFailure::from_io(e)))?;
            let pmeta =
                std::fs::symlink_metadata(&opened).map_err(|e| ReadOpenError::Failure(FsFailure::from_io(e)))?;
            if pmeta.file_type().is_symlink()
                || !pmeta.is_file()
                || (pmeta.dev(), pmeta.ino()) != (fmeta.dev(), fmeta.ino())
            {
                return Err(ReadOpenError::Failure(FsFailure::io_failed(format!(
                    "cannot read {shown}: opened file identity mismatch"
                ))));
            }
        }
        if let Some((act_pol, act_cwd)) = active {
            match crate::ossandbox::access::resolve_and_check_read_policies(&[act_pol], &opened, act_cwd) {
                Ok(_) => {}
                Err(crate::ossandbox::access::ReadPoliciesError::Denied { denial, .. }) => {
                    return Err(ReadOpenError::ActiveDenied(denial));
                }
                Err(crate::ossandbox::access::ReadPoliciesError::Io(e)) => {
                    return Err(ReadOpenError::Failure(FsFailure::from_io(e)));
                }
            }
        }
        check_policies_read(policies, &opened, policy_cwd).map_err(ReadOpenError::Failure)?;
    }

    Ok(file)
}

/// Read a whole file, refusing one larger than `max` bytes — checked by the size first, and again
/// while reading (one byte past the cap), so growth after the stat is caught too.
pub(super) fn read_capped_typed(path: &Path, max: Option<u64>, shown: &str) -> FsResult<Vec<u8>> {
    read_file_capped_typed(open_regular_nonblocking(path, shown)?, max, shown)
}

/// Read a whole file, refusing one larger than `max` bytes — checked by the size first, and again
/// while reading (one byte past the cap), so growth after the stat is caught too.
pub fn read_capped(path: &Path, max: Option<u64>, shown: &str) -> std::io::Result<Vec<u8>> {
    read_capped_typed(path, max, shown).map_err(FsFailure::into_io_error)
}

pub(super) fn resolve_policies(
    lua: &mlua::Lua,
    opts: Option<&mlua::Table>,
    cwd: &Path,
) -> mlua::Result<Vec<crate::ossandbox::Policy>> {
    resolve_policies_key(lua, opts, "policies", cwd)
}

pub(crate) fn resolve_policies_key(
    lua: &mlua::Lua,
    opts: Option<&mlua::Table>,
    key: &str,
    cwd: &Path,
) -> mlua::Result<Vec<crate::ossandbox::Policy>> {
    let mut out = Vec::new();
    let Some(opts) = opts else {
        return Ok(out);
    };
    let Some(val) = opts.get::<Option<mlua::Value>>(key)? else {
        return Ok(out);
    };
    let mlua::Value::Table(t) = val else {
        return Err(mlua::Error::RuntimeError(format!("{key} must be a table")));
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
) -> FsResult<()> {
    let target = path.to_string_lossy();
    for pol in policies {
        if let Err(err) = pol.check(op, &target, cwd) {
            return Err(FsFailure::denied(pol.denial_marker(&err)));
        }
    }
    Ok(())
}

pub(super) fn check_policies_read(policies: &[crate::ossandbox::Policy], path: &Path, cwd: &Path) -> FsResult<()> {
    if policies.is_empty() {
        return Ok(());
    }
    let refs: Vec<&crate::ossandbox::Policy> = policies.iter().collect();
    match crate::ossandbox::access::resolve_and_check_read_policies(&refs, path, cwd) {
        Ok(_) => Ok(()),
        Err(crate::ossandbox::access::ReadPoliciesError::Denied { policy_index, denial, .. }) => {
            Err(FsFailure::denied(policies[policy_index].denial_marker(&denial)))
        }
        Err(crate::ossandbox::access::ReadPoliciesError::Io(e)) => Err(FsFailure::from_io(e)),
    }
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
) -> FsResult<()> {
    check_with_resolved(path, physical, |target| check_policies_read(policies, target, cwd))
}

pub(super) fn check_read_with_symlink_typed_inner(
    policies: &[crate::ossandbox::Policy],
    path: &Path,
    cwd: &Path,
    trim_host_protected: bool,
) -> FsResult<Option<std::path::PathBuf>> {
    if policies.is_empty() {
        return Ok(Some(crate::ossandbox::resolve(path)?));
    }
    let refs: Vec<&crate::ossandbox::Policy> = policies.iter().collect();
    match crate::ossandbox::access::resolve_and_check_read_policies(&refs, path, cwd) {
        Ok(resolved) => Ok(Some(resolved.physical)),
        Err(crate::ossandbox::access::ReadPoliciesError::Denied { host_protected: true, .. })
            if trim_host_protected =>
        {
            Ok(None)
        }
        Err(crate::ossandbox::access::ReadPoliciesError::Denied { policy_index, denial, .. }) => {
            Err(FsFailure::denied(policies[policy_index].denial_marker(&denial)))
        }
        Err(crate::ossandbox::access::ReadPoliciesError::Io(e)) => Err(FsFailure::from_io(e)),
    }
}

pub(super) fn check_read_with_symlink_typed(
    policies: &[crate::ossandbox::Policy],
    path: &Path,
    cwd: &Path,
) -> FsResult<std::path::PathBuf> {
    Ok(check_read_with_symlink_typed_inner(policies, path, cwd, false)?.expect("non-trimmed policy check"))
}

pub(crate) fn check_read_with_symlink(
    policies: &[crate::ossandbox::Policy],
    path: &Path,
    cwd: &Path,
) -> std::io::Result<std::path::PathBuf> {
    check_read_with_symlink_typed(policies, path, cwd).map_err(FsFailure::into_io_error)
}

#[derive(Clone, Copy, Default)]
pub(super) struct ReadWindowOpts {
    pub offset: usize,
    pub limit: usize,
    pub max_bytes: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub max_line_bytes: Option<usize>,
}

pub(super) struct ReadWindowResult {
    pub lines: Vec<String>,
    pub total: usize,
    pub size: u64,
    pub hash: String,
    pub truncated: bool,
    pub truncated_lines: Vec<usize>,
    /// The file's text encoding: "utf-8", or "utf-16le"/"utf-16be" when decoded from UTF-16.
    pub encoding: &'static str,
}

struct Utf8StreamValidator {
    carry: [u8; 4],
    carry_len: usize,
}

impl Utf8StreamValidator {
    fn new() -> Self {
        Self { carry: [0; 4], carry_len: 0 }
    }

    fn push(&mut self, mut bytes: &[u8]) -> Result<(), ()> {
        if self.carry_len > 0 {
            let width = match self.carry[0] {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => return Err(()),
            };
            let have = self.carry_len;
            if bytes.len() < width - have {
                self.carry[have..have + bytes.len()].copy_from_slice(bytes);
                self.carry_len += bytes.len();
                return match std::str::from_utf8(&self.carry[..self.carry_len]) {
                    Err(e) if e.error_len().is_none() => Ok(()),
                    _ => Err(()),
                };
            }
            let take = width - have;
            self.carry[have..width].copy_from_slice(&bytes[..take]);
            if std::str::from_utf8(&self.carry[..width]).is_err() {
                return Err(());
            }
            self.carry_len = 0;
            bytes = &bytes[take..];
        }
        match std::str::from_utf8(bytes) {
            Ok(_) => Ok(()),
            Err(e) if e.error_len().is_none() => {
                let tail = &bytes[e.valid_up_to()..];
                self.carry[..tail.len()].copy_from_slice(tail);
                self.carry_len = tail.len();
                Ok(())
            }
            Err(_) => Err(()),
        }
    }

    fn finish_line(&mut self) -> Result<(), ()> {
        if self.carry_len != 0 {
            self.carry_len = 0;
            Err(())
        } else {
            Ok(())
        }
    }
}

/// Stream an already-opened regular handle line by line, keeping lines `offset..offset+limit`
/// bounded by `max_output_bytes` and `max_line_bytes`, while hashing and counting every line.
/// A file with a UTF-16 byte order mark is decoded to UTF-8 first (`super::text_bom`).
pub(super) fn read_window_file(f: std::fs::File, opts: ReadWindowOpts, shown: &str) -> FsResult<ReadWindowResult> {
    let meta = f.metadata()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(FsFailure::io_failed(format!("cannot read {shown}: not a regular file")));
    }
    if let Some(max) = opts.max_bytes {
        let len = meta.len();
        if len > max {
            return Err(too_large(shown, max, format!("{len} bytes")));
        }
    }
    match super::text_bom::read_utf16_window(std::io::BufReader::with_capacity(64 * 1024, f), opts, shown)? {
        Ok(decoded) => Ok(decoded),
        Err(r) => window_lines(r, opts, shown),
    }
}

fn too_large(shown: &str, limit_bytes: u64, what: String) -> FsFailure {
    FsFailure::too_large(format!("cannot read {shown}: {what} exceeds the {limit_bytes}-byte limit (too_large)"))
}

/// The line window over UTF-8 text from `r`; `size` and `hash` cover the bytes read.
pub(super) fn window_lines(
    mut r: impl std::io::BufRead,
    opts: ReadWindowOpts,
    shown: &str,
) -> FsResult<ReadWindowResult> {
    use sha2::{Digest, Sha256};

    let offset = opts.offset.max(1);
    let (mut hasher, mut size, mut total) = (Sha256::new(), 0u64, 0usize);
    let mut lines = Vec::new();
    let mut truncated_lines = Vec::new();
    let mut used_output_bytes = 0usize;
    let mut output_truncated = false;
    let mut output_budget_exhausted = false;
    let mut retained = Vec::new();
    let mut utf8 = Utf8StreamValidator::new();

    loop {
        retained.clear();
        let line_idx = total + 1;
        let mut want_keep =
            !output_budget_exhausted && opts.limit > 0 && line_idx >= offset && line_idx - offset < opts.limit;
        let is_first_kept_line = want_keep && lines.is_empty();
        let remaining_out =
            opts.max_output_bytes.map(|cap| cap.saturating_sub(used_output_bytes + usize::from(!lines.is_empty())));
        let mut line_has_bytes = false;
        let mut raw_line_bytes = 0usize;
        let mut pending_cr = false;
        let mut exceeded_line_cap = false;
        let mut saw_newline = false;

        let feed_body = |slice: &[u8],
                         utf8: &mut Utf8StreamValidator,
                         retained: &mut Vec<u8>,
                         want_keep: &mut bool,
                         exceeded_line_cap: &mut bool,
                         output_truncated: &mut bool,
                         output_budget_exhausted: &mut bool|
         -> FsResult<()> {
            if slice.is_empty() {
                return Ok(());
            }
            utf8.push(slice)
                .map_err(|()| FsFailure::not_text(format!("cannot read {shown}: invalid UTF-8 text (not_text)")))?;
            if !*want_keep {
                return Ok(());
            }
            if let Some(line_cap) = opts.max_line_bytes {
                if retained.len() < line_cap {
                    let take = (line_cap - retained.len()).min(slice.len());
                    retained.extend_from_slice(&slice[..take]);
                    if slice.len() > take {
                        *exceeded_line_cap = true;
                    }
                } else {
                    *exceeded_line_cap = true;
                }
            } else if let Some(rem) = remaining_out {
                if is_first_kept_line {
                    if retained.len() < rem {
                        let take = (rem - retained.len()).min(slice.len());
                        retained.extend_from_slice(&slice[..take]);
                        if slice.len() > take {
                            *exceeded_line_cap = true;
                            *output_truncated = true;
                            *output_budget_exhausted = true;
                        }
                    } else {
                        *exceeded_line_cap = true;
                        *output_truncated = true;
                        *output_budget_exhausted = true;
                    }
                } else if retained.len() + slice.len() > rem {
                    *output_truncated = true;
                    *output_budget_exhausted = true;
                    *want_keep = false;
                    retained.clear();
                } else {
                    retained.extend_from_slice(slice);
                }
            } else {
                retained.extend_from_slice(slice);
            }
            Ok(())
        };

        loop {
            let chunk = r.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            let take = match memchr::memchr(b'\n', chunk) {
                Some(pos) => {
                    saw_newline = true;
                    pos + 1
                }
                None => chunk.len(),
            };
            let raw_chunk = &chunk[..take];
            let new_size = size + take as u64;
            if let Some(max) = opts.max_bytes
                && new_size > max
            {
                return Err(too_large(shown, max, "the content".into()));
            }
            raw_line_bytes = raw_line_bytes.saturating_add(take);
            if opts.max_line_bytes.is_none()
                && opts.max_output_bytes.is_none()
                && raw_line_bytes > MAX_WINDOW_LINE_BYTES
            {
                return Err(FsFailure::too_large(format!(
                    "cannot read {shown}: line {} exceeds the {MAX_WINDOW_LINE_BYTES}-byte line limit (too_large)",
                    total + 1
                )));
            }
            line_has_bytes = true;
            hasher.update(raw_chunk);

            let body = raw_chunk.strip_suffix(b"\n").unwrap_or(raw_chunk);
            let (body, next_pending_cr) = if saw_newline {
                if body.ends_with(b"\r") { (&body[..body.len() - 1], false) } else { (body, false) }
            } else if body.ends_with(b"\r") {
                (&body[..body.len() - 1], true)
            } else {
                (body, false)
            };

            if pending_cr && !raw_chunk.starts_with(b"\n") {
                feed_body(
                    b"\r",
                    &mut utf8,
                    &mut retained,
                    &mut want_keep,
                    &mut exceeded_line_cap,
                    &mut output_truncated,
                    &mut output_budget_exhausted,
                )?;
            }
            pending_cr = next_pending_cr;
            feed_body(
                body,
                &mut utf8,
                &mut retained,
                &mut want_keep,
                &mut exceeded_line_cap,
                &mut output_truncated,
                &mut output_budget_exhausted,
            )?;

            r.consume(take);
            size = new_size;
            if saw_newline {
                break;
            }
        }

        if pending_cr {
            feed_body(
                b"\r",
                &mut utf8,
                &mut retained,
                &mut want_keep,
                &mut exceeded_line_cap,
                &mut output_truncated,
                &mut output_budget_exhausted,
            )?;
        }
        utf8.finish_line()
            .map_err(|()| FsFailure::not_text(format!("cannot read {shown}: invalid UTF-8 text (not_text)")))?;
        if !line_has_bytes {
            break;
        }
        total += 1;

        if want_keep {
            if exceeded_line_cap {
                let valid_len = match std::str::from_utf8(&retained) {
                    Ok(s) => s.len(),
                    Err(e) => e.valid_up_to(),
                };
                retained.truncate(valid_len);
            }
            let text = String::from_utf8(std::mem::take(&mut retained))
                .map_err(|_| FsFailure::not_text(format!("cannot read {shown}: invalid UTF-8 text (not_text)")))?;
            let sep = usize::from(!lines.is_empty());
            let new_used = used_output_bytes.checked_add(sep + text.len());
            if let Some(out_cap) = opts.max_output_bytes
                && new_used.is_none_or(|u| u > out_cap)
            {
                output_truncated = true;
                output_budget_exhausted = true;
                if lines.is_empty() && out_cap > 0 {
                    // Preserve a UTF-8 char-boundary truncated preview of the first kept line
                    // instead of omitting it when a single line exceeds `out_cap`.
                    let cut = crate::text::truncate::cut(text.as_bytes(), out_cap, false, false);
                    if !cut.is_empty() {
                        let preview = std::str::from_utf8(cut)
                            .map_err(|_| {
                                FsFailure::not_text(format!("cannot read {shown}: invalid UTF-8 text (not_text)"))
                            })?
                            .to_string();
                        used_output_bytes = preview.len();
                        lines.push(preview);
                        truncated_lines.push(lines.len());
                    }
                }
            } else if exceeded_line_cap && text.is_empty() && lines.is_empty() && opts.max_output_bytes.is_some() {
                output_truncated = true;
                output_budget_exhausted = true;
            } else {
                used_output_bytes = new_used.unwrap_or_else(|| used_output_bytes + sep + text.len());
                lines.push(text);
                if exceeded_line_cap {
                    truncated_lines.push(lines.len());
                }
            }
        }
    }

    Ok(ReadWindowResult {
        lines,
        total,
        size,
        hash: hex::encode(hasher.finalize()),
        truncated: output_truncated,
        truncated_lines,
        encoding: "utf-8",
    })
}

/// Stream `path` line by line, keeping lines `offset..offset+limit` (1-based, without their line
/// breaks — like `str::lines`), counting all lines and hashing the whole content.
#[cfg_attr(not(all(test, unix)), allow(dead_code))]
pub(super) fn read_window(
    path: &Path,
    offset: usize,
    limit: usize,
    max_bytes: Option<u64>,
    shown: &str,
) -> FsResult<(Vec<String>, usize, u64, String)> {
    let f = open_regular_nonblocking(path, shown)?;
    let res = read_window_file(f, ReadWindowOpts { offset, limit, max_bytes, ..Default::default() }, shown)?;
    Ok((res.lines, res.total, res.size, res.hash))
}
