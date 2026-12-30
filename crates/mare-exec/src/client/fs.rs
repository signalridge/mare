//! Files on the target, with the answers of the local `mare.fs`.

use super::conn::Connection;
use super::error::ExecError;
use crate::protocol::{self, ListEntry, ListParams, ListResult, MAX_READ_BYTES, MAX_WHOLE_FILE_BYTES, PathParams};
use crate::protocol::{ReadParams, ReadResult, ReadWindowParams, ReadWindowResult, RealpathResult, SniffResult, Stat};

impl Connection {
    pub async fn stat(&self, path: &str) -> Result<Stat, ExecError> {
        self.call(protocol::FS_STAT, protocol::StatParams { path: path.into(), follow: None }).await
    }

    pub async fn list(&self, path: &str, strict: bool) -> Result<Vec<ListEntry>, ExecError> {
        let listed: ListResult = self.call(protocol::FS_LIST, ListParams { path: path.into(), strict }).await?;
        Ok(listed.entries)
    }

    /// The whole file, read in ranges. One over `max_bytes` ([`MAX_WHOLE_FILE_BYTES`] unless
    /// given) fails with `too_large`, and one that changes on the way with `io_failed`.
    pub async fn read(&self, path: &str, max_bytes: Option<u64>) -> Result<Vec<u8>, ExecError> {
        let max = max_bytes.unwrap_or(MAX_WHOLE_FILE_BYTES);
        let too_large = |what: String| {
            ExecError::fs("too_large", format!("cannot read {path}: {what} exceeds the {max}-byte limit (too_large)"))
        };
        let changed = || ExecError::fs("io_failed", format!("cannot read {path}: file changed while reading"));
        let first = self.read_range(path, 0).await?;
        // A file in /proc says it is empty and still has content.
        let size = first.size.max(first.data.len() as u64);
        if size > max {
            return Err(too_large(format!("{size} bytes")));
        }
        let mut data = first.data;
        while (data.len() as u64) < first.size {
            let next = self.read_range(path, data.len() as u64).await?;
            if (next.size, next.mtime_ns) != (first.size, first.mtime_ns) || next.data.is_empty() {
                return Err(changed());
            }
            data.extend_from_slice(&next.data);
        }
        Ok(data)
    }

    async fn read_range(&self, path: &str, offset: u64) -> Result<ReadResult, ExecError> {
        let params = ReadParams { path: path.into(), offset, max_bytes: Some(MAX_READ_BYTES) };
        self.call(protocol::FS_READ, params).await
    }

    pub async fn read_window(&self, params: ReadWindowParams) -> Result<ReadWindowResult, ExecError> {
        self.call(protocol::FS_READ_WINDOW, params).await
    }

    pub async fn sniff(&self, path: &str) -> Result<SniffResult, ExecError> {
        self.call(protocol::FS_SNIFF, PathParams { path: path.into() }).await
    }

    pub async fn realpath(&self, path: &str) -> Result<String, ExecError> {
        let resolved: RealpathResult = self.call(protocol::FS_REALPATH, PathParams { path: path.into() }).await?;
        Ok(resolved.path)
    }
}
