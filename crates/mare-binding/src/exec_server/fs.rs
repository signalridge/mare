//! The exec server's file requests: thin adapters over the code behind `mare.fs`.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use mare_exec::protocol::{
    Empty, ListEntry, ListParams, ListResult, MAX_LIST_ENTRIES, MAX_READ_BYTES, MAX_WRITE_BYTES, MkdirParams,
    PathParams, ReadParams, ReadResult, ReadWindowParams, ReadWindowResult, RealpathResult, RemoveParams, RenameParams,
    RpcError, SniffResult, Stat, StatParams, WriteMode, WriteParams, code,
};

use crate::fs::{self, FsFailure, FsResult, ListDirOpts, ReadWindowOpts};

/// Staged temporary files created via `fs/write { temp = true }` that have not yet been renamed
/// or removed. Cleaned up when the executor shuts down.
#[derive(Clone, Default)]
pub(super) struct TempFiles(Arc<Mutex<HashSet<PathBuf>>>);

impl TempFiles {
    fn insert(&self, path: PathBuf) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(path);
    }

    fn remove(&self, path: &Path) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
    }

    pub(super) fn cleanup_all(&self) {
        let paths = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Requests carry absolute paths only: this process's own working directory means nothing to
/// the client.
fn absolute(path: &str) -> Result<&Path, RpcError> {
    let absolute = Path::new(path);
    if absolute.is_absolute() {
        Ok(absolute)
    } else {
        Err(RpcError::new(code::INVALID_PARAMS, format!("path must be absolute: {path:?}")))
    }
}

/// Run `op` on the request's path and word its failure the way `mare.fs` does.
fn on_path<T>(op: &str, path: &str, run: impl FnOnce(&Path) -> FsResult<T>) -> Result<T, RpcError> {
    run(absolute(path)?).map_err(|failure| {
        let failure = failure.with_context(op, path);
        RpcError::fs(failure.kind.as_str(), failure.message)
    })
}

pub(super) fn stat(params: StatParams) -> Result<Stat, RpcError> {
    on_path("stat", &params.path, |path| {
        let follow = params.follow.unwrap_or(true);
        let meta = if follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) }?;
        let fs::FileStat { kind, size, mtime, ctime, mode, nlink } = fs::FileStat::of(path, &meta);
        Ok(Stat { kind: kind.into(), size, mtime, ctime, mode, nlink })
    })
}

pub(super) fn list(params: ListParams) -> Result<ListResult, RpcError> {
    on_path("list", &params.path, |path| {
        let opts = ListDirOpts { strict: params.strict, max_entries: Some(MAX_LIST_ENTRIES), ..Default::default() };
        let (mut entries, truncated) = fs::list_dir_entries_checked(path, None, &[], path, opts)?;
        if truncated {
            return Err(FsFailure::too_large(format!("it has more than {MAX_LIST_ENTRIES} entries (too_large)")));
        }
        entries.sort();
        let entries = entries.into_iter().map(|(name, kind)| ListEntry { name, kind: kind.as_str().into() }).collect();
        Ok(ListResult { entries })
    })
}

pub(super) fn read(params: ReadParams) -> Result<ReadResult, RpcError> {
    on_path("read", &params.path, |path| {
        let mut file = fs::open_regular_nonblocking(path, &params.path)?;
        file.seek(SeekFrom::Start(params.offset))?;
        let mut data = Vec::new();
        let max = params.max_bytes.unwrap_or(MAX_READ_BYTES).min(MAX_READ_BYTES);
        (&mut file).take(max).read_to_end(&mut data)?;
        // After the read, so a change during it shows up in the next range's answer.
        let meta = file.metadata()?;
        Ok(ReadResult { data, size: meta.len(), mtime_ns: mtime_ns(&meta) })
    })
}

fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    let since = meta.modified().ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok());
    since.and_then(|since| i64::try_from(since.as_nanos()).ok()).unwrap_or(0)
}

pub(super) fn read_window(params: ReadWindowParams) -> Result<ReadWindowResult, RpcError> {
    on_path("read", &params.path, |path| {
        let file = fs::open_regular_nonblocking(path, &params.path)?;
        let opts = ReadWindowOpts {
            offset: params.offset.max(1),
            limit: params.limit,
            max_bytes: None,
            max_output_bytes: Some(params.max_output_bytes),
            max_line_bytes: Some(params.max_line_bytes),
        };
        let window = fs::read_window_file(file, opts, &params.path)?;
        Ok(ReadWindowResult {
            lines: window.lines,
            total: window.total,
            size: window.size,
            hash: window.hash,
            truncated: window.truncated,
            truncated_lines: window.truncated_lines,
            encoding: window.encoding.into(),
        })
    })
}

pub(super) fn sniff(params: PathParams) -> Result<SniffResult, RpcError> {
    on_path("read", &params.path, |path| {
        let mut file = fs::open_regular_nonblocking(path, &params.path)?;
        let size = file.metadata()?.len();
        let mut head = vec![0; fs::MAX_SNIFF_BYTES];
        let read = file.read(&mut head)?;
        let sniffed = fs::sniff(&head[..read]);
        let encoding = sniffed.encoding.map(String::from);
        Ok(SniffResult { binary: sniffed.binary, kind: sniffed.kind.into(), size, encoding })
    })
}

pub(super) fn realpath(params: PathParams) -> Result<RealpathResult, RpcError> {
    on_path("resolve", &params.path, |path| {
        let resolved = mare_shared::paths::resolve_path_checked(path, |_| Ok(()))?;
        Ok(RealpathResult { path: resolved.physical.to_string_lossy().into_owned() })
    })
}

fn check_not_symlink_or_hardlink(path: &Path, refuse_hardlink: bool, op: &str) -> FsResult<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(FsFailure::from(e)),
    };
    #[cfg(windows)]
    let is_reparse = {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & 0x0400) != 0
    };
    #[cfg(not(windows))]
    let is_reparse = false;
    if meta.file_type().is_symlink() || is_reparse {
        return Err(FsFailure::denied(format!("refusing to {op} symlink or reparse point: {}", path.display())));
    }
    #[cfg(unix)]
    if refuse_hardlink && meta.is_file() {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(FsFailure::denied(format!("refusing to {op} hard-linked file: {}", path.display())));
        }
    }
    #[cfg(not(unix))]
    let _ = refuse_hardlink;
    Ok(())
}

fn ensure_parent_dir(path: &Path, private: bool) -> FsResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        if private {
            mare_shared::private::create_dir_all(parent)?;
        } else {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

pub(super) fn write(params: WriteParams, temps: &TempFiles) -> Result<Empty, RpcError> {
    if params.data.len() > MAX_WRITE_BYTES {
        return Err(RpcError::fs(
            "too_large",
            format!("write chunk of {} bytes exceeds the {MAX_WRITE_BYTES}-byte limit (too_large)", params.data.len()),
        ));
    }
    if params.expected_hash.is_some() && !matches!(params.mode, WriteMode::Truncate) {
        return Err(RpcError::new(code::INVALID_PARAMS, "expected_hash is only valid with write mode \"truncate\""));
    }
    on_path("write", &params.path, |path| {
        let private = params.file_mode.is_some_and(|m| m & 0o077 == 0);
        if matches!(params.mode, WriteMode::Truncate | WriteMode::Exclusive) {
            ensure_parent_dir(path, private)?;
        }
        // Reject non-regular existing targets (directories, FIFOs, sockets, devices) without
        // blocking when opening a FIFO that has no reader.
        if !matches!(params.mode, WriteMode::Exclusive) {
            match std::fs::metadata(path) {
                Ok(m) if !m.is_file() => {
                    return Err(FsFailure::io_failed("target is not a regular file"));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(FsFailure::from(e)),
            }
        }
        if let Some(expected) = params.expected_hash.as_deref() {
            let mut oo = std::fs::OpenOptions::new();
            oo.read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                oo.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
                oo.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let mut f = match oo.open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(fs::stale_missing_err()),
                Err(e) => return Err(FsFailure::from(e)),
            };
            fs::verify_file_sha256(&mut f, expected)?;
            #[cfg(unix)]
            if let Some(m) = params.file_mode {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(m & 0o7777))?;
            }
            f.set_len(0)?;
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&params.data)?;
            return Ok(Empty {});
        }
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true);
        match params.mode {
            WriteMode::Exclusive => {
                oo.create_new(true);
            }
            WriteMode::Append => {
                oo.create(true).append(true);
            }
            WriteMode::Truncate => {
                oo.create(true).truncate(true);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let flags = if matches!(params.mode, WriteMode::Exclusive) {
                libc::O_NOFOLLOW | libc::O_CLOEXEC
            } else {
                libc::O_NONBLOCK | libc::O_CLOEXEC
            };
            oo.custom_flags(flags);
            if params.temp {
                oo.mode(0o600);
            } else if let Some(m) = params.file_mode {
                oo.mode(m & 0o7777);
            }
        }
        let mut f = match oo.open(path) {
            Ok(f) => f,
            Err(e) => {
                #[cfg(unix)]
                if e.raw_os_error() == Some(libc::ENXIO) {
                    return Err(FsFailure::io_failed("target is not a regular file"));
                }
                return Err(FsFailure::from(e));
            }
        };
        if !f.metadata()?.is_file() {
            return Err(FsFailure::io_failed("target is not a regular file"));
        }
        if params.temp && matches!(params.mode, WriteMode::Exclusive) {
            temps.insert(path.to_path_buf());
        }
        #[cfg(unix)]
        if !params.temp
            && let Some(m) = params.file_mode
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(m & 0o7777))?;
        }
        f.write_all(&params.data)?;
        Ok(Empty {})
    })
}

pub(super) fn mkdir(params: MkdirParams) -> Result<Empty, RpcError> {
    on_path("create directory", &params.path, |path| {
        if params.recursive {
            std::fs::create_dir_all(path)?;
        } else {
            std::fs::create_dir(path)?;
        }
        Ok(Empty {})
    })
}

pub(super) fn remove(params: RemoveParams, temps: &TempFiles) -> Result<Empty, RpcError> {
    on_path("remove", &params.path, |path| {
        if params.refuse_links {
            check_not_symlink_or_hardlink(path, true, "remove")?;
        }
        let meta = std::fs::symlink_metadata(path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            if params.recursive {
                std::fs::remove_dir_all(path)?;
            } else {
                std::fs::remove_dir(path)?;
            }
        } else {
            std::fs::remove_file(path)?;
        }
        temps.remove(path);
        Ok(Empty {})
    })
}

#[cfg(unix)]
fn apply_publish_mode(from: &Path, to: &Path, file_mode: Option<u32>, preserve_mode: bool) -> FsResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let target_mode = if let Some(m) = file_mode {
        Some(m & 0o7777)
    } else if preserve_mode {
        match std::fs::symlink_metadata(to) {
            Ok(m) if !m.file_type().is_symlink() => Some(m.permissions().mode() & 0o7777),
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(0o666 & !(fs::process_umask() as u32)),
            Err(e) => return Err(FsFailure::from(e)),
        }
    } else {
        None
    };
    if let Some(m) = target_mode {
        std::fs::set_permissions(from, std::fs::Permissions::from_mode(m))?;
    }
    Ok(())
}

pub(super) fn rename(params: RenameParams, temps: &TempFiles) -> Result<Empty, RpcError> {
    let from = absolute(&params.from)?.to_path_buf();
    let to = absolute(&params.to)?.to_path_buf();
    let res: FsResult<()> = (|| {
        if params.no_follow || params.refuse_links {
            check_not_symlink_or_hardlink(&to, params.refuse_links, "overwrite")?;
        }
        // Sync staged source file before publishing when preserving mode or checking hash.
        if (params.preserve_mode || params.file_mode.is_some() || params.expected_hash.is_some() || params.create_new)
            && let Ok(f) = std::fs::File::open(&from)
        {
            let _ = f.sync_all();
        }
        #[cfg(unix)]
        apply_publish_mode(&from, &to, params.file_mode, params.preserve_mode)?;
        if params.create_new {
            std::fs::hard_link(&from, &to)?;
            let _ = std::fs::remove_file(&from);
            temps.remove(&from);
            return Ok(());
        }
        if let Some(expected) = params.expected_hash.as_deref() {
            let mut existing = match fs::open_regular_nonblocking(&to, &params.to) {
                Ok(f) => f,
                Err(failure) if failure.kind == fs::FsErrorKind::NotFound => {
                    return Err(fs::stale_missing_err());
                }
                Err(failure) => return Err(failure),
            };
            fs::verify_file_sha256(&mut existing, expected)?;
        }
        // Re-check right before rename when refusing links (closes race with link swap).
        if params.no_follow || params.refuse_links {
            check_not_symlink_or_hardlink(&to, params.refuse_links, "overwrite")?;
        }
        mare_shared::paths::rename_retry(&from, &to)?;
        temps.remove(&from);
        #[cfg(unix)]
        if let Some(parent) = to.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    res.map(|()| Empty {}).map_err(|failure| {
        let failure = failure.with_context("rename", &params.to);
        RpcError::fs(failure.kind.as_str(), failure.message)
    })
}
