//! The exec server's file requests: thin adapters over the code behind `mare.fs`.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use mare_exec::protocol::{
    ListEntry, ListParams, ListResult, MAX_LIST_ENTRIES, MAX_READ_BYTES, PathParams, ReadParams, ReadResult,
    ReadWindowParams, ReadWindowResult, RealpathResult, RpcError, SniffResult, Stat, StatParams, code,
};

use crate::fs::{self, FsFailure, FsResult, ListDirOpts, ReadWindowOpts};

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
