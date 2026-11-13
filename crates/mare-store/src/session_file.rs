//! The writer: `SessionFile` opens under the lock, validates, then appends batches
//! with rollback on failure.

use super::*;
use crate::validate::validate;

#[cfg(test)]
thread_local! {
    /// test seam: the next fsync on this thread fails (per thread: tests run concurrently)
    pub(crate) static AFTER_VALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static FAIL_NEXT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct SessionFile {
    path: PathBuf,
    file: File,
    _lock: LockGuard,
    /// written but not yet fsynced (made durable at the next semantic boundary / flush)
    dirty: bool,
    /// a failed write could not be rolled back: no further appends until reopened
    poisoned: bool,
    /// a torn final write starts here; cut before the next append (dsh `storage.ts`)
    torn_at: Option<u64>,
    /// bytes of complete lines (where a failed batch is truncated back to)
    len: u64,
    stats: OpenStats,
}

impl SessionFile {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, None)
    }

    /// Open a session for writing: lock first, then validate the format and contents strictly —
    /// all under the lock (SPEC §3.6). A corrupt file ([`CORRUPT`]), one locked elsewhere
    /// ([`LOCKED`]) or already open in this process ([`OPEN_HERE`]) is refused and left
    /// untouched; a torn final write is cut before the first append. With the session's last
    /// checkpoint (length + mtime), only the bytes after it are validated when it still holds;
    /// otherwise the whole file is, before anything can be written. The file is stat'ed before
    /// and after reading and read once more if it changed meanwhile.
    pub fn open_with(path: &Path, checkpoint: Option<&Checkpoint>) -> Result<Self> {
        Self::open_impl(path, checkpoint, false, false)
    }

    /// [`open_with`](Self::open_with) for resuming: the session file must already exist
    /// ([`NOT_FOUND`] otherwise) — a stale path never becomes a new, headerless session (pi
    /// `session-manager.ts` setSessionFile, Codex `session_index_tests.rs`). Nothing is created,
    /// not even the lock file, when it is missing.
    pub fn open_existing(path: &Path, checkpoint: Option<&Checkpoint>) -> Result<Self> {
        Self::open_impl(path, checkpoint, true, false)
    }

    /// Create a new session without ever opening an existing path.
    pub fn create_new(path: &Path) -> Result<Self> {
        Self::open_impl(path, None, false, true)
    }

    fn open_impl(path: &Path, checkpoint: Option<&Checkpoint>, must_exist: bool, must_create: bool) -> Result<Self> {
        if must_exist && !path.is_file() {
            anyhow::bail!("{NOT_FOUND}: {}", path.display());
        }
        let lock = lock_session(path)?;
        let mut stats = OpenStats::default();
        let (mut len, mut torn_at) = (0u64, None);
        let existed = path.exists();
        if must_exist && !existed {
            anyhow::bail!("{NOT_FOUND}: {}", path.display());
        }
        if must_create && existed {
            anyhow::bail!("session file already exists: {}", path.display());
        }
        let mut validated_stamp = None;
        if existed {
            let ((v, file_stamp), stable) = stable_read(path, || {
                let file_stamp = stamp(path)?;
                // A failed first batch rolls back to an empty newly-created file. The creation
                // path may retry that file, but resume still requires a complete session header.
                if !must_exist && file_stamp.len == 0 {
                    return Ok(((0, None, OpenStats::default()), file_stamp));
                }
                crate::format::check_file_header(path)?;
                let v = validate(path, checkpoint)?;
                Ok((v, stamp(path)?))
            })?;
            if !stable {
                anyhow::bail!("session file {} keeps changing while it is opened; try again", path.display());
            }
            (len, torn_at, stats) = v;
            validated_stamp = Some(file_stamp);
        }
        // read + write, not O_APPEND: on Windows an append-only handle lacks FILE_WRITE_DATA, so
        // `set_len` (cutting a torn tail, rolling back a failed batch) fails with access denied.
        // We hold the lock, so every write seeks to the end of the complete lines itself.
        #[cfg(test)]
        if let Some(hook) = AFTER_VALIDATION.with(|h| h.borrow_mut().take()) {
            hook();
        }
        let file = if existed {
            OpenOptions::new().read(true).write(true).open(path)
        } else {
            // The exclusive private constructor performs a single create on every platform.
            mare_shared::private::create_new(path)
        }
        .with_context(|| format!("opening session {}", path.display()))?;
        if validated_stamp.is_some_and(|expected| crate::stable::stamp_file(&file).ok() != Some(expected)) {
            anyhow::bail!("session file {} changed while it was opened; try again", path.display());
        }
        if !existed {
            // the new file's directory entry is durable before anything relies on it (dsh
            // generation.ts: fsync the parent after creating)
            sync_dir(path);
        }
        Ok(Self { path: path.to_path_buf(), file, _lock: lock, dirty: false, poisoned: false, torn_at, len, stats })
    }

    /// How this open validated the file.
    pub fn stats(&self) -> OpenStats {
        self.stats
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reuse is safe only when the target has the same lock name and still names this handle.
    pub fn matches_path(&self, path: &Path) -> bool {
        self._lock.matches_path(path)
            && matches!((crate::lock::file_id(&self.file), crate::lock::path_id(path)), (Ok(a), Ok(b)) if a == b)
    }

    /// A resume checkpoint of everything written so far (fsyncs pending writes first). `None`
    /// after a failed write that could not be rolled back, or when the file's length isn't what
    /// this handle wrote. The caller records it in the session index.
    pub fn checkpoint(&mut self) -> Result<Option<Checkpoint>> {
        if self.poisoned || self.torn_at.is_some() || !self.matches_path(&self.path) {
            return Ok(None);
        }
        self.flush()?;
        let st = stamp(&self.path)?;
        if st.len != self.len || !self.matches_path(&self.path) {
            return Ok(None); // something else touched the file: no anchor to vouch for
        }
        Ok(Some(Checkpoint { len: self.len, mtime_ns: st.mtime_ns }))
    }

    fn sync(&mut self) -> std::io::Result<()> {
        #[cfg(test)]
        if FAIL_NEXT_SYNC.with(|f| f.replace(false)) {
            return Err(std::io::Error::other("injected fsync failure"));
        }
        self.file.sync_data()
    }

    /// Append one entry. See [`append_batch`](Self::append_batch).
    pub fn append(&mut self, entry: &Value, sync: bool) -> Result<()> {
        self.append_batch(std::slice::from_ref(entry), sync)
    }

    /// Append entries as one write. With `sync`, fsync now — the semantic boundaries of SPEC
    /// §3.6 (before a model call, before a side-effecting tool, at each step start); without, a
    /// plain O_APPEND write, marked dirty until the next sync / [`flush`](Self::flush). If the write
    /// or its fsync fails, the file is truncated back to its length before the batch (dsh
    /// `index.ts` appendLines) and the error returned; if even that fails, the file refuses
    /// further appends until reopened.
    pub fn append_batch(&mut self, entries: &[Value], sync: bool) -> Result<()> {
        if self.poisoned {
            anyhow::bail!("session file has a partial write that could not be rolled back; reopen it");
        }
        if self.len == 0 && !entries.is_empty() {
            crate::format::check_header(&entries[0])?;
        }
        if let Some(at) = self.torn_at {
            // cut the half-written line of an earlier crash before anything lands after it
            self.file.set_len(at)?;
            self.sync()?;
            self.torn_at = None;
        }
        let mut buf = String::new();
        for e in entries {
            buf.push_str(&serde_json::to_string(e)?);
            buf.push('\n');
        }
        let before = self.len;
        let res = self
            .file
            .seek(SeekFrom::Start(before))
            .and_then(|_| self.file.write_all(buf.as_bytes()))
            .and_then(|_| if sync { self.sync() } else { Ok(()) });
        if let Err(e) = res {
            if self.file.set_len(before).and_then(|_| self.file.sync_data()).is_err() {
                self.poisoned = true;
            }
            return Err(e.into());
        }
        self.len += buf.len() as u64;
        if sync {
            self.dirty = false;
        } else if !entries.is_empty() {
            self.dirty = true;
        }
        Ok(())
    }

    /// fsync pending writes. Returns whether anything was flushed. On
    /// failure the writes stay in place and `dirty`, so the next flush retries them.
    pub fn flush(&mut self) -> Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        self.sync()?;
        self.dirty = false;
        Ok(true)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
}
