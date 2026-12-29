//! The fields of `mare.fs.stat`, for the Lua API and the exec server.

use std::fs::Metadata;
use std::io;
use std::path::Path;
use std::time::SystemTime;

pub(crate) struct FileStat {
    pub(crate) kind: &'static str,
    pub(crate) size: u64,
    /// Milliseconds since the epoch.
    pub(crate) mtime: f64,
    pub(crate) ctime: i64,
    /// Unix permission bits (e.g. credential files must not be group/other-readable).
    pub(crate) mode: Option<u32>,
    /// Hard links to this file: edits of a linked file write in place to keep them.
    pub(crate) nlink: Option<u64>,
}

impl FileStat {
    /// `m` is the metadata of `path`.
    #[cfg_attr(unix, allow(unused_variables))]
    pub(crate) fn of(path: &Path, m: &Metadata) -> Self {
        #[cfg(unix)]
        let (mode, nlink) = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            (Some(m.permissions().mode() & 0o7777), Some(m.nlink()))
        };
        #[cfg(windows)]
        let (mode, nlink) = (None, mare_store::link_count(path).map(u64::from));
        Self {
            kind: if m.is_dir() {
                "dir"
            } else if m.is_file() {
                "file"
            } else {
                "other"
            },
            size: m.len(),
            mtime: mtime(m),
            ctime: timestamp_ms(m.created()),
            mode,
            nlink,
        }
    }
}

fn mtime(meta: &Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn timestamp_ms(res: io::Result<SystemTime>) -> i64 {
    res.ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
