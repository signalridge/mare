//! Files on the target, with the answers of the local `mare.fs`.

use super::conn::Connection;
use super::error::{EnvCode, ExecError};
use crate::protocol::{
    self, Empty, ListEntry, ListParams, ListResult, MAX_READ_BYTES, MAX_WHOLE_FILE_BYTES, MAX_WRITE_BYTES, MkdirParams,
    PathClass, PathParams, ReadParams, ReadResult, ReadWindowParams, ReadWindowResult, RealpathResult, RemoveParams,
    RenameParams, SniffResult, Stat, WriteMode, WriteParams,
};

/// Options for [`Connection::write_file`].
#[derive(Clone, Debug, Default)]
pub struct WriteTargetOptions {
    pub append: bool,
    pub atomic: bool,
    pub create_new: bool,
    pub mode: Option<u32>,
    pub expected_hash: Option<String>,
    /// Refuse to overwrite a symlink (or reparse point) when renaming atomically.
    pub no_follow: bool,
    /// Refuse to overwrite a symlink or hard-linked regular file (used by `/rewind`).
    pub refuse_links: bool,
}

fn temp_sibling_path(path: &str, class: PathClass) -> String {
    let name = format!(".mare-tmp-{}", uuid::Uuid::new_v4().simple());
    match class {
        PathClass::Posix => {
            if let Some(idx) = path.rfind('/') {
                if idx == 0 { format!("/{name}") } else { format!("{}/{name}", &path[..idx]) }
            } else {
                name
            }
        }
        PathClass::Windows => {
            if let Some(idx) = path.rfind(['\\', '/']) {
                format!("{}\\{name}", &path[..idx])
            } else {
                name
            }
        }
    }
}

fn rewrite_temp_error(err: ExecError, tmp: &str, target: &str) -> ExecError {
    match err {
        ExecError::Fs { kind, message } if message.contains(tmp) => {
            ExecError::Fs { kind, message: message.replace(tmp, target) }
        }
        other => other,
    }
}

struct TempCleanupGuard {
    conn: Connection,
    tmp: String,
    armed: bool,
}

impl TempCleanupGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempCleanupGuard {
    fn drop(&mut self) {
        if self.armed && self.conn.is_live() {
            let conn = self.conn.clone();
            let tmp = self.tmp.clone();
            super::registry::spawn(async move {
                let _ = conn.remove(&tmp, false, false).await;
            });
        }
    }
}

impl Connection {
    pub async fn stat(&self, path: &str) -> Result<Stat, ExecError> {
        self.call(protocol::FS_STAT, protocol::StatParams { path: path.into(), follow: None }).await
    }

    pub async fn stat_nofollow(&self, path: &str) -> Result<Stat, ExecError> {
        self.call(protocol::FS_STAT, protocol::StatParams { path: path.into(), follow: Some(false) }).await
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

    pub async fn mkdir(&self, path: &str, recursive: bool) -> Result<(), ExecError> {
        self.require_method(protocol::FS_MKDIR)?;
        let _: Empty = self.call(protocol::FS_MKDIR, MkdirParams { path: path.into(), recursive }).await?;
        Ok(())
    }

    pub async fn remove(&self, path: &str, recursive: bool, refuse_links: bool) -> Result<(), ExecError> {
        self.require_method(protocol::FS_REMOVE)?;
        let _: Empty =
            self.call(protocol::FS_REMOVE, RemoveParams { path: path.into(), recursive, refuse_links }).await?;
        Ok(())
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<(), ExecError> {
        self.require_method(protocol::FS_RENAME)?;
        let params = RenameParams {
            from: from.into(),
            to: to.into(),
            expected_hash: None,
            create_new: false,
            no_follow: false,
            refuse_links: false,
            file_mode: None,
            preserve_mode: false,
        };
        let _: Empty = self.call(protocol::FS_RENAME, params).await?;
        Ok(())
    }

    /// Write `data` to `path` in chunks of at most [`MAX_WRITE_BYTES`].
    ///
    /// When `opts.atomic && !opts.append`, data is written to a private sibling temp file first
    /// and published by `fs/rename` (with `expected_hash`, `create_new`, `no_follow`/`refuse_links`,
    /// and mode preservation enforced by the executor right before the rename). On a drop mid-write
    /// the original file stays untouched, and `on_temp_created` lets the caller track the temp path
    /// for cleanup on reconnect.
    pub async fn write_file(
        &self,
        path: &str,
        data: &[u8],
        opts: &WriteTargetOptions,
        on_temp_start: impl FnOnce(&str),
        on_temp_done: impl FnOnce(&str),
    ) -> Result<(), ExecError> {
        self.require_method(protocol::FS_WRITE)?;
        if opts.atomic && !opts.append {
            self.require_method(protocol::FS_RENAME)?;
        }
        if opts.expected_hash.is_some() && (opts.create_new || opts.append) {
            return Err(ExecError::fs("io_failed", "expected_hash cannot be combined with create_new or append"));
        }
        if (data.len() as u64) > MAX_WHOLE_FILE_BYTES {
            return Err(ExecError::fs(
                "too_large",
                format!(
                    "cannot write {path}: {} bytes exceeds the {MAX_WHOLE_FILE_BYTES}-byte limit (too_large)",
                    data.len()
                ),
            ));
        }

        if opts.atomic && !opts.append {
            let tmp = temp_sibling_path(path, self.info().path_class);
            on_temp_start(&tmp);
            let mut guard = TempCleanupGuard { conn: self.clone(), tmp: tmp.clone(), armed: true };
            let write_res = self.write_chunks(&tmp, data, WriteMode::Exclusive, None, None, true).await;
            if let Err(err) = write_res {
                let not_ours = matches!(&err, ExecError::Fs { kind, .. } if kind == "already_exists");
                let is_lost = matches!(&err, ExecError::Env { code: EnvCode::Lost, .. });
                guard.disarm();
                if not_ours {
                    on_temp_done(&tmp);
                } else if !is_lost {
                    let _ = self.remove(&tmp, false, false).await;
                    on_temp_done(&tmp);
                }
                return Err(rewrite_temp_error(err, &tmp, path));
            }
            let rename_params = RenameParams {
                from: tmp.clone(),
                to: path.into(),
                expected_hash: opts.expected_hash.clone(),
                create_new: opts.create_new,
                no_follow: opts.no_follow,
                refuse_links: opts.refuse_links,
                file_mode: opts.mode,
                preserve_mode: true,
            };
            match self.call::<Empty>(protocol::FS_RENAME, rename_params).await {
                Ok(_) => {
                    guard.disarm();
                    on_temp_done(&tmp);
                    Ok(())
                }
                Err(err) => {
                    let is_lost = matches!(&err, ExecError::Env { code: EnvCode::Lost, .. });
                    guard.disarm();
                    if !is_lost {
                        let _ = self.remove(&tmp, false, false).await;
                        on_temp_done(&tmp);
                    }
                    Err(rewrite_temp_error(err, &tmp, path))
                }
            }
        } else {
            let first_mode = if opts.create_new {
                WriteMode::Exclusive
            } else if opts.append {
                WriteMode::Append
            } else {
                WriteMode::Truncate
            };
            self.write_chunks(path, data, first_mode, opts.mode, opts.expected_hash.as_deref(), false).await
        }
    }

    async fn write_chunks(
        &self,
        path: &str,
        data: &[u8],
        first_mode: WriteMode,
        file_mode: Option<u32>,
        expected_hash: Option<&str>,
        temp: bool,
    ) -> Result<(), ExecError> {
        let mut chunks = data.chunks(MAX_WRITE_BYTES);
        let first = chunks.next().unwrap_or(&[]);
        let _: Empty = self
            .call(
                protocol::FS_WRITE,
                WriteParams {
                    path: path.into(),
                    data: first.to_vec(),
                    mode: first_mode,
                    file_mode,
                    expected_hash: expected_hash.map(str::to_owned),
                    temp,
                },
            )
            .await?;
        for chunk in chunks {
            let _: Empty = self
                .call(
                    protocol::FS_WRITE,
                    WriteParams {
                        path: path.into(),
                        data: chunk.to_vec(),
                        mode: WriteMode::Append,
                        file_mode: None,
                        expected_hash: None,
                        temp,
                    },
                )
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_sibling_names_are_random_and_error_rewrite_hides_temp_path() {
        let a = temp_sibling_path("/dir/file.txt", PathClass::Posix);
        let b = temp_sibling_path("/dir/file.txt", PathClass::Posix);
        assert_ne!(a, b);
        assert!(a.starts_with("/dir/.mare-tmp-"));
        assert!(!a.contains(&format!("-{}-", std::process::id())));
        let err = ExecError::fs("io_failed", format!("cannot write {a}: Not a directory"));
        let rewritten = rewrite_temp_error(err, &a, "/dir/file.txt");
        assert_eq!(rewritten.to_string(), "cannot write /dir/file.txt: Not a directory");
    }
}
