//! The writer: `SessionFile` opens under the lock, validates, then appends batches
//! with rollback on failure.

use super::*;
use crate::validate::validate;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub(crate) static FAIL_NEXT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_OPEN_VALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static AFTER_OPEN_VALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static AFTER_VALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    /// Runs after a failed batch is visible but before its bytes and rollback revision are restored.
    pub(crate) static BEFORE_ROLLBACK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    /// Runs after the JSONL truncate is durable but before the rollback revision is completed.
    pub(crate) static AFTER_ROLLBACK_TRUNCATE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    /// Runs after the rollback offset and odd revision are durable but before the JSONL truncate.
    pub(crate) static AFTER_ROLLBACK_MARKER: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    /// The next fsync on this thread fails (tests run concurrently).
    pub(crate) static BEFORE_DURABLE_SYNC: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static FAIL_NEXT_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static BEFORE_SNAPSHOT_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static AFTER_SNAPSHOT_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static OPEN_BASELINE_SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub struct SessionFile {
    path: PathBuf,
    file: File,
    _lock: std::sync::Arc<LockGuard>,
    /// written but not yet fsynced (made durable at the next semantic boundary / flush)
    dirty: bool,
    /// file or lock identity was lost on disk: no further writes until reopened
    identity_lost: bool,
    /// offset of a failed append whose rollback did not finish; revalidated before retrying
    pending_rollback: Option<u64>,
    /// a torn final write starts here; cut before the next append
    torn_at: Option<u64>,
    /// bytes of complete lines (where a failed batch is truncated back to)
    len: u64,
    stats: OpenStats,
    durable_syncs: usize,
}

impl SessionFile {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, None)
    }

    /// Open a session for writing: lock first, then validate the format and contents strictly —
    /// all under the lock. A corrupt file ([`CORRUPT`]), one locked elsewhere
    /// ([`LOCKED`]) or already open in this process ([`OPEN_HERE`]) is refused and left
    /// untouched; a torn final write is cut before the first append. With the session's last
    /// checkpoint (length + mtime), only the bytes after it are validated when it still holds;
    /// otherwise the whole file is, before anything can be written. The file is stat'ed before
    /// and after reading and read once more if it changed meanwhile.
    pub fn open_with(path: &Path, checkpoint: Option<&Checkpoint>) -> Result<Self> {
        Self::open_impl(path, checkpoint, false, false)
    }

    /// [`open_with`](Self::open_with) for resuming: the session file must already exist
    /// ([`NOT_FOUND`] otherwise) — a stale path never becomes a new, headerless session.
    /// Nothing is created,
    /// not even the lock file, when it is missing.
    pub fn open_existing(path: &Path, checkpoint: Option<&Checkpoint>) -> Result<Self> {
        Self::open_impl(path, checkpoint, true, false)
    }

    /// Create a new session without ever opening an existing path.
    pub fn create_new(path: &Path) -> Result<Self> {
        Self::open_impl(path, None, false, true)
    }

    fn open_impl(path: &Path, checkpoint: Option<&Checkpoint>, must_exist: bool, must_create: bool) -> Result<Self> {
        let plain = crate::compression::plain_path(path);
        let gz = crate::compression::compressed_path(&plain);
        let has_gz = crate::compression::is_plain_session_path(&plain) && gz.is_file();
        if must_exist && !plain.is_file() && !has_gz {
            anyhow::bail!("{NOT_FOUND}: {}", path.display());
        }
        let path = plain.as_path();
        let lock = lock_session(path)?;
        // A crash during a batch rollback leaves an odd revision. The new exclusive owner
        // completes it before validating or appending to the recovered file.
        lock.recover_rollback_revision(path)?;
        let gz_exists = crate::compression::is_plain_session_path(path) && gz.is_file();
        if must_create && (path.exists() || gz_exists) {
            anyhow::bail!("session file already exists: {}", path.display());
        }
        let mut checkpoint = checkpoint;
        if !path.exists() && gz_exists {
            crate::compression::materialize_for_write(path, &gz)?;
            // A checkpoint bound to the compressed file no longer matches the materialized plain journal.
            checkpoint = None;
        }
        let mut stats = OpenStats::default();
        let (mut len, mut torn_at) = (0u64, None);
        let existed = path.exists();
        if must_exist && !existed {
            anyhow::bail!("{NOT_FOUND}: {}", path.display());
        }
        if must_create && existed {
            anyhow::bail!("session file already exists: {}", path.display());
        }
        // Open once under the lock; every byte used to validate must come from the handle
        // retained for writing, even if the path is temporarily replaced and restored.
        // A read/write handle supports set_len on Windows; writes seek to the complete end.
        let mut file = if existed {
            OpenOptions::new().read(true).write(true).open(path)
        } else {
            mare_shared::private::create_new(path)
        }
        .with_context(|| format!("opening session {}", path.display()))?;
        let matches_path = |file: &File| {
            lock.matches_path(path)
                && matches!((crate::lock::file_id(file), crate::lock::path_id(path)), (Ok(a), Ok(b)) if a == b)
        };
        if !matches_path(&file) {
            anyhow::bail!("session file {} changed while it was opened; try again", path.display());
        }
        let mut validated_stamp = None;
        if existed {
            let mut stable = false;
            for _ in 0..crate::stable::STABLE_READ_TRIES {
                let before = crate::stable::stamp_file(&file)?;
                #[cfg(test)]
                if let Some(hook) = BEFORE_OPEN_VALIDATION.with(|h| h.borrow_mut().take()) {
                    hook();
                }
                let result = (|| {
                    // A failed first batch may leave a retryable empty file; resume may not.
                    if !must_exist && before.len == 0 {
                        return Ok((0, None, OpenStats::default()));
                    }
                    crate::format::check_file_header_held(&mut file, path)?;
                    validate(&mut file, path, checkpoint)
                })();
                #[cfg(test)]
                if let Some(hook) = AFTER_OPEN_VALIDATION.with(|h| h.borrow_mut().take()) {
                    hook();
                }
                (len, torn_at, stats) = result?;
                if crate::stable::stamp_file(&file)? == before
                    && matches_path(&file)
                    && !crate::stable::forced_unstable(path)
                {
                    stable = true;
                    validated_stamp = Some(before);
                    break;
                }
            }
            if !stable {
                anyhow::bail!("session file {} keeps changing while it is opened; try again", path.display());
            }
        }
        #[cfg(test)]
        if let Some(hook) = AFTER_VALIDATION.with(|h| h.borrow_mut().take()) {
            hook();
        }
        if !matches_path(&file)
            || validated_stamp.is_some_and(|expected| crate::stable::stamp_file(&file).ok() != Some(expected))
        {
            anyhow::bail!("session file {} changed while it was opened; try again", path.display());
        }
        if !existed {
            // the new file's directory entry is durable before anything relies on it
            // (fsync the parent after creating)
            sync_dir(path)?;
        }
        let mut durable_syncs = 0;
        let file_id = crate::lock::file_id(&file)?;
        let lock_stamp = crate::stamp(&crate::lock_path(path))?;
        let lock_tuple = (lock_stamp.dev, lock_stamp.ino, lock_stamp.len);
        let committed = crate::lock::read_committed_prefix(path)?;
        let needs_commit_point = !committed.is_some_and(|point| {
            (point.dev, point.ino) == file_id
                && point.len <= len
                && (point.lock_dev, point.lock_ino, point.revision) == lock_tuple
        });
        if needs_commit_point {
            // If an interrupted materialization or compression left both `.jsonl` and `.jsonl.gz`
            // on disk while `.commit` still points at `.jsonl.gz`, preserve that committed prefix
            // boundary rather than promoting uncommitted tail records.
            let preserved_len = match committed {
                Some(point) if gz_exists => {
                    let gz_file = File::open(&gz)?;
                    if crate::lock::commit_point_matches_handles(&gz_file, point, lock_tuple)? {
                        if point.len > len {
                            anyhow::bail!(
                                "{CORRUPT}: durable fork boundary exceeds materialized length in {}",
                                path.display()
                            );
                        }
                        if point.len > 0 {
                            use std::io::Read;
                            let mut last = [0u8; 1];
                            file.seek(SeekFrom::Start(point.len - 1))?;
                            file.read_exact(&mut last)?;
                            if last[0] != b'\n' {
                                anyhow::bail!(
                                    "{CORRUPT}: durable fork boundary is not a complete line in {}",
                                    path.display()
                                );
                            }
                        }
                        Some(point.len)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            // The marker is a rebuildable projection. Establish a durable baseline for legacy
            // journals before any new writer can append to them; for empty sessions, record the
            // zero-length commit point so an interrupted first batch cannot be mistaken for a
            // legacy journal without a marker.
            if len > 0 {
                #[cfg(test)]
                OPEN_BASELINE_SYNCS.with(|c| c.set(c.get() + 1));
                file.sync_data()?;
                durable_syncs += 1;
            }
            crate::lock::write_committed_prefix(path, &file, preserved_len.unwrap_or(len))?;
        }
        if crate::compression::is_plain_session_path(path)
            && std::fs::symlink_metadata(&gz).is_ok_and(|m| m.file_type().is_file())
        {
            match std::fs::remove_file(&gz) {
                Ok(()) => sync_dir(path)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            file,
            _lock: std::sync::Arc::new(lock),
            dirty: false,
            identity_lost: false,
            pending_rollback: None,
            torn_at,
            len,
            stats,
            durable_syncs,
        })
    }

    /// How this open validated the file.
    pub fn stats(&self) -> OpenStats {
        self.stats
    }

    /// Number of durable `sync_data` + commit-marker cycles performed by this handle.
    pub fn durable_syncs(&self) -> usize {
        self.durable_syncs
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reuse is safe only when the target has the same lock name and still names this handle.
    pub fn matches_path(&self, path: &Path) -> bool {
        self.path_binding(path).unwrap_or(false)
    }

    fn is_poisoned(&self) -> bool {
        self.identity_lost || self.pending_rollback.is_some()
    }

    /// False proves the requested path does not identify the healthy held file/lock (missing
    /// or different identities). Other IO failures and a poisoned writer are errors.
    pub fn matches_path_checked(&self, path: &Path) -> std::io::Result<bool> {
        if self.is_poisoned() {
            return Err(std::io::Error::other("session writer is poisoned; reopen it"));
        }
        self.path_binding(path)
    }

    fn path_binding(&self, path: &Path) -> std::io::Result<bool> {
        let lock_matches = self._lock.matches_path_checked(path)?;
        let held = crate::lock::file_id(&self.file)?;
        let file_matches = match crate::lock::path_id(path) {
            Ok(current) => held == current,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        Ok(lock_matches && file_matches)
    }

    /// Clone the held identity and session lock without sharing a file cursor with readers.
    pub fn snapshot_reader(&self) -> Result<SessionSnapshot> {
        Ok(SessionSnapshot { held: self.file.try_clone()?, lock: self._lock.clone(), path: self.path.clone() })
    }

    pub fn read_snapshot(&mut self, expected: Option<FileStamp>) -> Result<Vec<Value>> {
        self.snapshot_reader()?.read_snapshot(expected)
    }

    pub fn read_tail_snapshot(&mut self) -> Result<(crate::reverse::Tail, Value, FileStamp)> {
        self.snapshot_reader()?.read_tail_snapshot()
    }

    /// Confirm that the handle, lock and recorded bytes have not changed since a held read.
    pub fn matches_snapshot(&self, stamp: FileStamp) -> bool {
        self.matches_path(&self.path) && crate::stable::stamp_file(&self.file).ok() == Some(stamp)
    }

    /// A resume checkpoint of everything written so far (fsyncs pending writes first). `None`
    /// after a failed write that could not be rolled back, or when the file's length isn't what
    /// this handle wrote. The caller records it in the session index.
    pub fn checkpoint(&mut self) -> Result<Option<Checkpoint>> {
        if self.is_poisoned() || self.torn_at.is_some() || !self.path_binding(&self.path)? {
            return Ok(None);
        }
        self.flush()?;
        let st = stamp(&self.path)?;
        if st.len != self.len || !self.path_binding(&self.path)? {
            return Ok(None); // something else touched the file: no anchor to vouch for
        }
        Ok(Some(Checkpoint { len: self.len, mtime_ns: st.mtime_ns }))
    }

    fn nothing_landed_at(&self, before: u64) -> bool {
        self.file.metadata().ok().is_some_and(|m| m.len() == before)
            && self._lock.revision().ok().is_some_and(|r| r % 2 == 0)
            && crate::lock::rollback_pending(&self.path).ok() == Some(false)
    }

    fn ensure_live_identity(&mut self) -> std::io::Result<()> {
        if self.identity_lost {
            return Err(std::io::Error::other(
                "session file identity changed before durable acknowledgement; reopen it",
            ));
        }
        if !self.path_binding(&self.path)? {
            self.identity_lost = true;
            return Err(std::io::Error::other(
                "session file identity changed before durable acknowledgement; reopen it",
            ));
        }
        Ok(())
    }

    /// Revalidate writer identity and finish any rollback that failed on an earlier append
    /// (for example due to `ENOSPC` when recording or clearing rollback state).
    fn recover_pending_rollback(&mut self) -> Result<()> {
        if self.identity_lost {
            anyhow::bail!("session file identity changed before durable acknowledgement; reopen it");
        }
        let Some(target) = self.pending_rollback else {
            return Ok(());
        };
        self.ensure_live_identity()?;
        let cur_len = self.file.metadata().context("session recovery failed: reading file metadata")?.len();
        if cur_len < target {
            self.identity_lost = true;
            anyhow::bail!(
                "session recovery failed: file length ({cur_len}) is shorter than rollback offset ({target}); reopen it"
            );
        }
        let rev = self._lock.revision().context("session recovery failed: reading rollback revision")?;
        let marker =
            crate::lock::rollback_record(&self.path).context("session recovery failed: reading rollback marker")?;
        if let Some((dev, ino, offset)) = marker {
            let held = crate::lock::file_id(&self.file).context("session recovery failed: reading file identity")?;
            if (dev, ino) != held || offset != target {
                self.identity_lost = true;
                anyhow::bail!("session recovery failed: rollback marker does not match active writer; reopen it");
            }
        }
        if cur_len == target && rev % 2 == 0 && marker.is_none() {
            self.file.sync_data().context("session recovery failed: syncing journal")?;
            self._lock.sync_data().context("session recovery failed: syncing lock file")?;
            self.ensure_live_identity()?;
            let _ = crate::lock::write_committed_prefix(&self.path, &self.file, target);
            self.pending_rollback = None;
            return Ok(());
        }
        if rev % 2 == 0 {
            self._lock.begin_rollback_revision(&self.path, &self.file, target).with_context(|| {
                format!("session recovery failed: rollback to {target} bytes could not be recorded")
            })?;
        } else if cur_len > target && marker.is_none() {
            crate::lock::write_rollback_marker(&self.path, &self.file, target).with_context(|| {
                format!("session recovery failed: rollback marker for {target} bytes could not be recorded")
            })?;
        }
        self.file
            .set_len(target)
            .and_then(|_| self.file.sync_data())
            .with_context(|| format!("session recovery failed: could not truncate journal to {target} bytes"))?;
        self.ensure_live_identity()?;
        self._lock
            .clear_rollback_marker(&self.path)
            .context("session recovery failed: rollback marker could not be cleared")?;
        self._lock
            .finish_rollback_revision()
            .context("session recovery failed: rollback revision could not be finalized")?;
        let _ = crate::lock::write_committed_prefix(&self.path, &self.file, target);
        self.pending_rollback = None;
        Ok(())
    }

    fn sync_file_data(&self) -> std::io::Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if FAIL_NEXT_SYNC.with(|f| f.replace(false)) {
            return Err(std::io::Error::other("injected fsync failure"));
        }
        self.file.sync_data()
    }

    fn sync(&mut self, committed_len: u64) -> std::io::Result<()> {
        self.ensure_live_identity()?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_DURABLE_SYNC.with(|h| h.borrow_mut().take()) {
            hook();
        }
        self.sync_file_data()?;
        self.durable_syncs += 1;
        self.ensure_live_identity()?;
        // JSONL is authoritative. If this rebuildable projection cannot advance, retain the last
        // known durable prefix; a fork may be refused until the next successful publication.
        let _ = crate::lock::write_committed_prefix(&self.path, &self.file, committed_len);
        self.ensure_live_identity()?;
        Ok(())
    }

    /// Append one entry. See [`append_batch`](Self::append_batch).
    pub fn append(&mut self, entry: &Value, sync: bool) -> Result<()> {
        self.append_batch(std::slice::from_ref(entry), sync)
    }

    /// Append entries as one write. With `sync`, fsync now at semantic boundaries
    /// (before a model call, before a side-effecting tool, at each step start); without, a
    /// plain O_APPEND write, marked dirty until the next sync / [`flush`](Self::flush). If the write
    /// or its fsync fails, the file is truncated back to its length before the batch
    /// and the error returned; if rollback itself fails (for example due to `ENOSPC`), the
    /// unfinished rollback offset is retained and revalidated before the next append or flush.
    pub fn append_batch(&mut self, entries: &[Value], sync: bool) -> Result<()> {
        if self.identity_lost {
            anyhow::bail!("session file identity changed before durable acknowledgement; reopen it");
        }
        if !self.path_binding(&self.path)? {
            anyhow::bail!("session file identity changed before append; reopen it");
        }
        self.recover_pending_rollback()?;
        if self.len == 0 && !entries.is_empty() {
            crate::format::check_header(&entries[0])?;
            let header_json = serde_json::to_string(&entries[0])?;
            if header_json.len() + 1 > crate::compression::MAX_HEADER_LINE_BYTES {
                anyhow::bail!(
                    "{}: session header exceeds {} byte limit",
                    crate::INVALID_RECORD,
                    crate::compression::MAX_HEADER_LINE_BYTES
                );
            }
        }
        // a core record is read back through the same types: a malformed one refuses the
        // whole batch before any byte, the torn-tail cut included, is written
        if crate::record::validation_enabled() {
            for (index, entry) in entries.iter().enumerate() {
                if let Err(error) = crate::record::validate(entry) {
                    let kind = entry.get("type").and_then(Value::as_str).unwrap_or_default();
                    anyhow::bail!("{}: record {index} (`{kind}`), {error}", crate::INVALID_RECORD);
                }
            }
        }
        if let Some(at) = self.torn_at {
            // cut the half-written line of an earlier crash before anything lands after it
            self.file.set_len(at)?;
            self.sync(at)?;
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
            .and_then(|_| {
                #[cfg(test)]
                if FAIL_NEXT_WRITE.with(|f| f.replace(false)) {
                    return Err(std::io::Error::other("injected write failure before append"));
                }
                self.file.write_all(buf.as_bytes())
            })
            .and_then(|_| if sync { self.sync(before + buf.len() as u64) } else { self.ensure_live_identity() });
        if let Err(e) = res {
            #[cfg(test)]
            if let Some(hook) = BEFORE_ROLLBACK.with(|h| h.borrow_mut().take()) {
                hook();
            }
            if let Err(id_err) = self.ensure_live_identity() {
                if !self.identity_lost && !self.nothing_landed_at(before) {
                    self.pending_rollback = Some(before);
                }
                return Err(id_err.into());
            }
            if self.nothing_landed_at(before) {
                return Err(e.into());
            }
            if let Err(revision_error) = self._lock.begin_rollback_revision(&self.path, &self.file, before) {
                self.pending_rollback = Some(before);
                anyhow::bail!("session batch failed ({e}) and rollback could not be recorded: {revision_error}");
            }
            #[cfg(test)]
            if let Some(hook) = AFTER_ROLLBACK_MARKER.with(|h| h.borrow_mut().take()) {
                hook();
            }
            let rollback = self.file.set_len(before).and_then(|_| self.file.sync_data());
            if rollback.is_err() {
                self.pending_rollback = Some(before);
            }
            if let Err(rollback_error) = rollback {
                anyhow::bail!("session batch failed ({e}) and rollback failed: {rollback_error}");
            }
            #[cfg(test)]
            if let Some(hook) = AFTER_ROLLBACK_TRUNCATE.with(|h| h.borrow_mut().take()) {
                hook();
            }
            if let Err(id_err) = self.ensure_live_identity() {
                if !self.identity_lost {
                    self.pending_rollback = Some(before);
                }
                return Err(id_err.into());
            }
            if let Err(rollback_error) = self._lock.clear_rollback_marker(&self.path) {
                self.pending_rollback = Some(before);
                anyhow::bail!(
                    "session batch failed ({e}) and its rollback marker could not be cleared: {rollback_error}"
                );
            }
            if let Err(revision_error) = self._lock.finish_rollback_revision() {
                self.pending_rollback = Some(before);
                anyhow::bail!(
                    "session batch failed ({e}) and its rollback revision could not be recorded: {revision_error}"
                );
            }
            let _ = crate::lock::write_committed_prefix(&self.path, &self.file, before);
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
        self.recover_pending_rollback()?;
        self.ensure_live_identity()?;
        if !self.dirty {
            return Ok(false);
        }
        self.sync(self.len)?;
        self.dirty = false;
        Ok(true)
    }

    /// Remove an empty, unwritten session file and its lock sidecars while still holding
    /// the exclusive session lock (`_lock`) and open file handle. Returns `Ok(true)` if
    /// removed, or `Ok(false)` otherwise.
    pub fn remove_if_empty_unwritten(&mut self) -> Result<bool> {
        if self.len != 0
            || self.dirty
            || self.torn_at.is_some()
            || self.identity_lost
            || self.pending_rollback.is_some()
        {
            return Ok(false);
        }
        if !self.matches_path_checked(&self.path)? {
            return Ok(false);
        }
        if self.file.metadata()?.len() != 0 {
            return Ok(false);
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.identity_lost = true;
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
        self.identity_lost = true;
        let remove_sidecar = |p: &Path| -> std::io::Result<()> {
            match std::fs::remove_file(p) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        };
        remove_sidecar(&crate::lock::commit_path(&self.path))?;
        remove_sidecar(&crate::lock::rollback_path(&self.path))?;
        remove_sidecar(&crate::lock_path(&self.path))?;
        if let Some(parent) = self.path.parent()
            && parent.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("agents"))
        {
            let _ = std::fs::remove_dir(parent);
        }
        Ok(true)
    }

    fn cleanup_pending_rollback_on_drop(&mut self) {
        let Some(target) = self.pending_rollback else {
            return;
        };
        if self.identity_lost || self.recover_pending_rollback().is_ok() || self.identity_lost {
            return;
        }
        // If marker creation never succeeded, no durable rollback intent exists on disk to protect
        // against reopening/indexing an uncommitted full JSONL line. Truncate the held handle
        // directly while we still own the session lock.
        let durable_rollback_recorded = crate::lock::rollback_record(&self.path).ok().flatten().is_some()
            && self._lock.revision().ok().is_some_and(|r| r % 2 == 1);
        if durable_rollback_recorded || matches!(self.path_binding(&self.path), Ok(false)) {
            return;
        }
        if self.file.metadata().ok().is_some_and(|m| m.len() > target)
            && self.file.set_len(target).is_ok()
            && self.sync_file_data().is_ok()
        {
            let _ = crate::lock::write_committed_prefix(&self.path, &self.file, target);
        }
    }
}

impl Drop for SessionFile {
    fn drop(&mut self) {
        self.cleanup_pending_rollback_on_drop();
    }
}

/// A detached snapshot source retains the original identity and exclusive session lock.
/// The held clone retains identity; each read opens and verifies a separate cursor.
pub struct SessionSnapshot {
    held: File,
    lock: std::sync::Arc<LockGuard>,
    path: PathBuf,
}

impl SessionSnapshot {
    fn matches_path(&self) -> bool {
        self.lock.matches_path(&self.path)
            && matches!((crate::lock::file_id(&self.held), crate::lock::path_id(&self.path)), (Ok(a), Ok(b)) if a == b)
    }

    fn open_reader(&self) -> Result<File> {
        let file = File::open(&self.path)?;
        if !self.matches_path()
            || !matches!((crate::lock::file_id(&self.held), crate::lock::file_id(&file)), (Ok(a), Ok(b)) if a == b)
        {
            anyhow::bail!("session source file changed before it was read");
        }
        Ok(file)
    }

    /// Read frozen complete lines from an independent handle verified against the held identity.
    /// Refuse if either handle's path identity or the file's metadata changes during the read.
    pub fn read_snapshot(&self, expected: Option<FileStamp>) -> Result<Vec<Value>> {
        use std::io::Read;
        let mut file = self.open_reader()?;
        let before = crate::stable::stamp_file(&file)?;
        if expected.is_some_and(|stamp| stamp != before) {
            anyhow::bail!("session source file changed since the tail was read");
        }
        #[cfg(test)]
        if let Some(hook) = BEFORE_SNAPSHOT_READ.with(|h| h.borrow_mut().take()) {
            hook();
        }
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::new((&mut file).take(before.len));
        let mut line = Vec::new();
        let mut out = Vec::new();
        let mut line_no = 0;
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 || line.last() != Some(&b'\n') {
                break;
            }
            line_no += 1;
            let bytes = &line[..n - 1];
            if line_no > 1 && crate::validate::blank(bytes) {
                continue;
            }
            let value = parse_line(bytes).ok_or_else(|| anyhow::anyhow!("{CORRUPT}: line {line_no} does not parse"))?;
            if line_no == 1 {
                crate::format::check_header(&value)?;
            }
            out.push(value);
        }
        drop(reader);
        #[cfg(test)]
        if let Some(hook) = AFTER_SNAPSHOT_READ.with(|h| h.borrow_mut().take()) {
            hook();
        }
        if out.is_empty() {
            anyhow::bail!("{CORRUPT}: missing complete session header");
        }
        if crate::stable::stamp_file(&file)? != before || !self.matches_path() {
            anyhow::bail!("session source file changed while it was read");
        }
        Ok(out)
    }

    /// Read a header and compaction tail through this same held file description.
    pub fn read_tail_snapshot(&self) -> Result<(crate::reverse::Tail, Value, FileStamp)> {
        let mut file = self.open_reader()?;
        let before = crate::stable::stamp_file(&file)?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_SNAPSHOT_READ.with(|h| h.borrow_mut().take()) {
            hook();
        }
        let (tail, header) = crate::reverse::read_from_compaction_held(&mut file, &self.path)?;
        #[cfg(test)]
        if let Some(hook) = AFTER_SNAPSHOT_READ.with(|h| h.borrow_mut().take()) {
            hook();
        }
        if crate::stable::stamp_file(&file)? != before || !self.matches_path() {
            anyhow::bail!("session source file changed while it was read");
        }
        Ok((tail, header, before))
    }
}

#[cfg(test)]
mod independent_snapshot_tests {
    use super::*;

    #[test]
    fn snapshot_io_does_not_move_writer_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();
        let reader = writer.snapshot_reader().unwrap();
        writer.file.seek(SeekFrom::Start(3)).unwrap();
        reader.read_snapshot(None).unwrap();
        assert_eq!(writer.file.stream_position().unwrap(), 3);
        reader.read_tail_snapshot().unwrap();
        assert_eq!(writer.file.stream_position().unwrap(), 3);
    }

    #[test]
    fn new_session_open_establishes_zero_commit_marker_without_baseline_data_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new-session.jsonl");
        OPEN_BASELINE_SYNCS.with(|c| c.set(0));
        let mut writer = SessionFile::create_new(&path).unwrap();
        assert_eq!(OPEN_BASELINE_SYNCS.with(|c| c.get()), 0);
        assert_eq!(writer.durable_syncs(), 0);
        let point = crate::lock::read_committed_prefix(&path)
            .unwrap()
            .expect("empty newly created session must establish a zero-length commit marker");
        assert_eq!(point.len, 0);
        assert!(crate::read_fork_snapshot(&path, Some("s")).is_err());

        writer.append_batch(&[serde_json::json!({"type":"session", "version":3, "session_id":"s"})], true).unwrap();
        assert_eq!(writer.durable_syncs(), 1);
        assert!(crate::lock::read_committed_prefix(&path).unwrap().is_some_and(|p| p.len > 0));
        assert_eq!(crate::read_fork_snapshot(&path, Some("s")).unwrap().len(), 1);
    }

    #[test]
    fn legacy_non_empty_open_without_commit_marker_establishes_baseline_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-session.jsonl");
        std::fs::write(&path, "{\"type\":\"session\",\"version\":3,\"session_id\":\"s\"}\n").unwrap();
        OPEN_BASELINE_SYNCS.with(|c| c.set(0));
        let _writer = SessionFile::open_existing(&path, None).unwrap();
        assert_eq!(OPEN_BASELINE_SYNCS.with(|c| c.get()), 1);
        assert!(crate::lock::read_committed_prefix(&path).unwrap().is_some());
    }

    /// Child process for first-batch crash-point tests (self-written, modeled after `rollback_crash_child`).
    #[test]
    fn first_batch_crash_child() {
        let Some(path) = std::env::var_os("MARE_STORE_FIRST_BATCH_CRASH_PATH") else { return };
        let mode = std::env::var("MARE_STORE_FIRST_BATCH_CRASH_MODE").unwrap();
        let path = std::path::PathBuf::from(path);
        let mut writer = SessionFile::create_new(&path).unwrap();
        let entries = match mode.as_str() {
            "before_sync" => {
                BEFORE_DURABLE_SYNC.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(|| std::process::exit(74)));
                });
                vec![
                    serde_json::json!({"type":"session", "version":3, "session_id":"s"}),
                    serde_json::json!({"type":"state", "state":"running", "created_at_ms":1}),
                    serde_json::json!({"type":"message", "entry_id":"m1", "parent_entry_id":null, "created_at_ms":2, "message":{"role":"user","content":"partial fork"}}),
                ]
            }
            "before_rollback" => {
                BEFORE_ROLLBACK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(|| std::process::exit(75)));
                });
                FAIL_NEXT_SYNC.with(|fail| fail.set(true));
                vec![
                    serde_json::json!({"type":"session", "version":3, "session_id":"s"}),
                    serde_json::json!({"type":"custom", "kind":"agent/run-end", "data":{"run_id":"uncommitted"}}),
                ]
            }
            other => panic!("unknown crash mode: {other}"),
        };
        let _ = writer.append_batch(&entries, true);
        panic!("child must exit at crash point {mode}");
    }

    #[test]
    fn first_batch_crash_before_sync_does_not_enter_fork_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crash-before-sync.jsonl");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "session_file::independent_snapshot_tests::first_batch_crash_child"])
            .env("MARE_STORE_FIRST_BATCH_CRASH_PATH", &path)
            .env("MARE_STORE_FIRST_BATCH_CRASH_MODE", "before_sync")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(74), "child must exit before initial sync_data");
        let err = crate::read_fork_snapshot(&path, Some("s")).unwrap_err().to_string();
        assert!(err.contains(CORRUPT), "uncommitted first batch must not be promoted into a forkable snapshot: {err}");
    }

    #[test]
    fn first_batch_sync_failure_before_rollback_intent_does_not_enter_fork_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crash-before-rollback.jsonl");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "session_file::independent_snapshot_tests::first_batch_crash_child"])
            .env("MARE_STORE_FIRST_BATCH_CRASH_PATH", &path)
            .env("MARE_STORE_FIRST_BATCH_CRASH_MODE", "before_rollback")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(75), "child must exit after sync failure before rollback intent");
        let err = crate::read_fork_snapshot(&path, Some("s")).unwrap_err().to_string();
        assert!(
            err.contains(CORRUPT),
            "uncommitted first batch with agent/run-end must not be promoted into a forkable snapshot: {err}"
        );
    }

    /// Issue #183: when a failed append also fails to write its rollback marker (e.g. ENOSPC /
    /// unwritable directory), the writer is poisoned permanently and refuses later appends even
    /// after the directory/disk condition recovers.
    #[test]
    fn poisoned_writer_recovers_after_rollback_marker_failure_clears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recover.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();

        // Deterministically inject a durable sync failure followed by two rollback-marker write
        // failures (works identically under root/DAC_OVERRIDE and non-Unix platforms).
        crate::lock::FAIL_WRITE_ROLLBACK_MARKER.with(|fail| fail.set(2));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let first_err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/fail", "data":{"n":1}}), true)
            .unwrap_err()
            .to_string();
        assert!(
            first_err.contains("rollback could not be recorded"),
            "expected rollback-marker failure, got: {first_err}"
        );

        // While marker writes are still failing, retries report an actionable recovery failure
        // and retain rollback state without corrupting the file.
        let still_blocked = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/still_blocked", "data":{"n":2}}), true)
            .unwrap_err()
            .to_string();
        assert!(
            still_blocked.contains("session recovery failed"),
            "expected actionable recovery failure while marker writes fail, got: {still_blocked}"
        );
        assert!(writer.matches_path_checked(&path).is_err(), "unrecovered writer remains poisoned");

        // Once the injected marker write failures clear, subsequent append recovers safely.
        let retry = writer.append(&serde_json::json!({"type":"custom", "kind":"test/recovered", "data":{"n":2}}), true);
        assert!(
            retry.is_ok(),
            "writer should recover after rollback failure condition clears, got: {:?}",
            retry.unwrap_err()
        );
        assert!(writer.matches_path_checked(&path).unwrap(), "recovered writer is healthy");
        assert!(!crate::lock::rollback_pending(&path).unwrap(), "rollback marker cleared after recovery");
        let entries = crate::read_fork_snapshot(&path, Some("s")).unwrap();
        assert_eq!(entries.len(), 2, "failed partial batch rolled back, recovered entry persisted: {entries:?}");
        assert_eq!(entries[1]["kind"], "test/recovered");
    }

    #[test]
    fn writer_recovers_after_mid_rollback_marker_clear_failure_and_pre_append_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recover-stages.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();

        // 1. Failure BEFORE a partial append (0 bytes written) must not poison the writer or try to
        //    write a rollback marker.
        crate::lock::FAIL_WRITE_ROLLBACK_MARKER.with(|fail| fail.set(1));
        FAIL_NEXT_WRITE.with(|fail| fail.set(true));
        let pre_err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/pre", "data":{}}), true)
            .unwrap_err()
            .to_string();
        assert!(pre_err.contains("injected write failure"), "{pre_err}");
        assert_eq!(
            crate::lock::FAIL_WRITE_ROLLBACK_MARKER.with(|f| f.replace(0)),
            1,
            "pre-append failure must not attempt to write a rollback marker"
        );
        assert!(writer.matches_path_checked(&path).unwrap(), "pre-append failure must not poison writer");
        writer.append(&serde_json::json!({"type":"custom", "kind":"test/after_pre", "data":{}}), true).unwrap();

        // 2. Failure AFTER truncate (at clear_rollback_marker) leaves an odd lock revision and
        //    leftover .rollback marker; flush() recovers both once marker clearing succeeds.
        crate::lock::FAIL_CLEAR_ROLLBACK_MARKER.with(|fail| fail.set(1));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let mid_err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/mid", "data":{}}), true)
            .unwrap_err()
            .to_string();
        assert!(mid_err.contains("rollback marker could not be cleared"), "{mid_err}");
        assert!(crate::lock::rollback_pending(&path).unwrap());
        assert_eq!(writer._lock.revision().unwrap() % 2, 1, "lock revision must be odd while rollback is incomplete");

        assert!(!writer.flush().unwrap(), "flush recovers pending rollback even when not dirty");
        assert!(!crate::lock::rollback_pending(&path).unwrap());
        assert_eq!(writer._lock.revision().unwrap() % 2, 0, "lock revision must be even after recovery");

        // 3. Failure at finish_rollback_revision's lock-file sync leaves an even revision, correct
        //    length, and cleared marker; retry must still sync the lock file before clearing
        //    pending_rollback.
        crate::lock::FAIL_LOCK_SYNC.with(|fail| fail.set(2));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let lock_sync_err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/lock_sync", "data":{}}), true)
            .unwrap_err()
            .to_string();
        assert!(lock_sync_err.contains("rollback revision could not be recorded"), "{lock_sync_err}");
        assert!(!crate::lock::rollback_pending(&path).unwrap(), "marker already cleared before lock sync failed");
        assert_eq!(writer._lock.revision().unwrap() % 2, 0, "revision already bumped to even before lock sync failed");

        // Second injected lock-sync failure: recovery must NOT clear pending_rollback yet.
        let retry_lock_err = writer.flush().unwrap_err().to_string();
        assert!(
            retry_lock_err.contains("syncing lock file"),
            "even-revision recovery must retry lock-file sync, got: {retry_lock_err}"
        );
        assert!(writer.matches_path_checked(&path).is_err(), "writer stays pending rollback until lock sync succeeds");

        // Third attempt: lock sync succeeds, pending_rollback clears, and new appends persist.
        assert!(!writer.flush().unwrap(), "flush succeeds once lock sync succeeds");
        assert!(writer.matches_path_checked(&path).unwrap(), "writer healthy after lock sync recovery");

        writer.append(&serde_json::json!({"type":"custom", "kind":"test/after_mid", "data":{}}), true).unwrap();
        let entries = crate::read_fork_snapshot(&path, Some("s")).unwrap();
        let kinds: Vec<_> = entries.iter().filter_map(|e| e.get("kind").and_then(Value::as_str)).collect();
        assert_eq!(kinds, ["test/after_pre", "test/after_mid"]);
    }

    #[test]
    fn dropping_writer_after_sync_and_marker_failure_rolls_back_full_jsonl_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop-rollback.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();

        // Full JSONL line written, then both fsync and marker creation fail repeatedly (including on close/drop).
        crate::lock::FAIL_WRITE_ROLLBACK_MARKER.with(|fail| fail.set(2));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/uncommitted", "data":{"n":1}}), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("rollback could not be recorded"), "{err}");

        drop(writer);

        let entries = crate::read_entries(&path).unwrap();
        assert_eq!(entries.len(), 1, "uncommitted full JSONL line leaked after drop: {entries:?}");
        let reopened = SessionFile::open_existing(&path, None).unwrap();
        drop(reopened);
        let fork_entries = crate::read_fork_snapshot(&path, Some("s")).unwrap();
        assert_eq!(fork_entries.len(), 1, "fork snapshot leaked uncommitted line: {fork_entries:?}");
    }

    #[test]
    fn drop_fallback_does_not_advance_committed_prefix_when_sync_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop-sync-fail-commit.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();
        let durable_len = crate::lock::read_committed_prefix(&path).unwrap().unwrap().len;

        // Write an unsynced entry (committed prefix remains at durable_len).
        writer.append(&serde_json::json!({"type":"custom", "kind":"test/unsynced", "data":{}}), false).unwrap();
        let unsynced_len = std::fs::metadata(&path).unwrap().len();
        assert!(unsynced_len > durable_len);
        assert_eq!(crate::lock::read_committed_prefix(&path).unwrap().unwrap().len, durable_len);

        // Fail sync + marker creation on the next synced append, then keep both failing during Drop.
        crate::lock::FAIL_WRITE_ROLLBACK_MARKER.with(|fail| fail.set(2));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/uncommitted", "data":{}}), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("rollback could not be recorded"), "{err}");

        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        drop(writer);

        assert_eq!(std::fs::metadata(&path).unwrap().len(), unsynced_len);
        assert_eq!(
            crate::lock::read_committed_prefix(&path).unwrap().unwrap().len,
            durable_len,
            "failed Drop sync must preserve the prior committed prefix"
        );
        let fork_entries = crate::read_fork_snapshot(&path, Some("s")).unwrap();
        assert_eq!(fork_entries.len(), 1, "unsynced entry must not become forkable: {fork_entries:?}");
    }

    #[test]
    fn rollback_marker_clear_retries_parent_dir_sync_after_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dir-sync-retry.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();

        // 1. In-process retry: marker unlink succeeds, parent-dir fsync fails twice.
        crate::lock::SYNC_DIR_CALLS.with(|c| c.set(0));
        crate::lock::FAIL_SYNC_DIR.with(|fail| fail.set(2));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/dir_sync", "data":{}}), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("rollback marker could not be cleared"), "{err}");
        assert!(!crate::lock::rollback_path(&path).exists(), "marker was already unlinked");
        assert_eq!(writer._lock.revision().unwrap() % 2, 1, "revision stays odd until dir sync succeeds");

        // Second dir-sync failure: retry sees NotFound on remove_file, must STILL retry sync_dir and fail.
        let retry_err = writer.flush().unwrap_err().to_string();
        assert!(retry_err.contains("rollback marker could not be cleared"), "{retry_err}");
        assert_eq!(writer._lock.revision().unwrap() % 2, 1, "revision must stay odd while dir sync fails");

        // Third attempt: sync_dir succeeds and revision becomes even.
        assert!(!writer.flush().unwrap());
        assert_eq!(crate::lock::SYNC_DIR_CALLS.with(|c| c.get()), 1, "sync_dir must have completed once");
        assert_eq!(writer._lock.revision().unwrap() % 2, 0);
        drop(writer);

        // 2. Across-reopen recovery: marker already unlinked (NotFound), odd lock revision left on disk
        //    (sync_dir also fails on drop, leaving odd revision for the next opener).
        let mut writer2 = SessionFile::open_existing(&path, None).unwrap();
        crate::lock::FAIL_SYNC_DIR.with(|fail| fail.set(2));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let err2 = writer2
            .append(&serde_json::json!({"type":"custom", "kind":"test/dir_sync_reopen", "data":{}}), true)
            .unwrap_err()
            .to_string();
        assert!(err2.contains("rollback marker could not be cleared"), "{err2}");
        drop(writer2);
        assert_eq!(crate::lock::FAIL_SYNC_DIR.with(|fail| fail.get()), 0);

        crate::lock::SYNC_DIR_CALLS.with(|c| c.set(0));
        crate::lock::FAIL_SYNC_DIR.with(|fail| fail.set(1));
        assert!(
            SessionFile::open_existing(&path, None).is_err(),
            "reopen must fail when parent-dir fsync for unlinked marker fails"
        );
        let recovered = SessionFile::open_existing(&path, None).unwrap();
        assert_eq!(
            crate::lock::SYNC_DIR_CALLS.with(|c| c.get()),
            1,
            "reopen must sync parent dir before even revision"
        );
        assert_eq!(recovered._lock.revision().unwrap() % 2, 0);
    }

    #[test]
    fn transient_eio_from_identity_query_does_not_poison_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eio-identity.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();

        // 1. Transient EIO before append must not set identity_lost.
        crate::lock::FAIL_IDENTITY_EIO.with(|fail| fail.set(1));
        let err =
            writer.append(&serde_json::json!({"type":"custom", "kind":"test/eio_pre", "data":{}}), true).unwrap_err();
        assert!(err.to_string().contains("EIO") || err.downcast_ref::<std::io::Error>().is_some(), "{err}");
        assert!(writer.matches_path_checked(&path).unwrap(), "transient EIO must not poison writer");
        writer.append(&serde_json::json!({"type":"custom", "kind":"test/after_eio_pre", "data":{}}), true).unwrap();

        // 2. Transient EIO during durable sync + rollback check must retain pending_rollback without identity_lost.
        BEFORE_DURABLE_SYNC.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| {
                crate::lock::FAIL_IDENTITY_EIO.with(|fail| fail.set(2));
            }));
        });
        let sync_eio_err =
            writer.append(&serde_json::json!({"type":"custom", "kind":"test/eio_sync", "data":{}}), true).unwrap_err();
        assert!(!sync_eio_err.to_string().contains("identity changed"), "unexpected permanent loss: {sync_eio_err}");
        // Once EIO clears, flush completes rollback and writer stays healthy.
        assert!(!writer.flush().unwrap());
        assert!(writer.matches_path_checked(&path).unwrap(), "writer healthy after EIO clears");

        // 3. Transient EIO during recover_pending_rollback must not poison writer.
        crate::lock::FAIL_WRITE_ROLLBACK_MARKER.with(|fail| fail.set(1));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let _ = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/eio_recover", "data":{}}), true)
            .unwrap_err();
        crate::lock::FAIL_IDENTITY_EIO.with(|fail| fail.set(1));
        let rec_err = writer.flush().unwrap_err();
        assert!(!rec_err.to_string().contains("identity changed"), "{rec_err}");
        assert!(!writer.flush().unwrap());
        assert!(writer.matches_path_checked(&path).unwrap(), "writer recovers after transient EIO clears");

        // 4. Transient EIO after rollback truncate keeps pending_rollback so flush() clears marker/revision.
        AFTER_ROLLBACK_TRUNCATE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| {
                crate::lock::FAIL_IDENTITY_EIO.with(|fail| fail.set(1));
            }));
        });
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        let trunc_eio_err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/eio_after_trunc", "data":{}}), true)
            .unwrap_err();
        assert!(!trunc_eio_err.to_string().contains("identity changed"), "{trunc_eio_err}");
        assert!(crate::lock::rollback_pending(&path).unwrap(), "marker remains pending until recovery");
        assert!(!writer.flush().unwrap());
        assert!(!crate::lock::rollback_pending(&path).unwrap());
        assert!(writer.matches_path_checked(&path).unwrap());

        writer.append(&serde_json::json!({"type":"custom", "kind":"test/final", "data":{}}), true).unwrap();
        let entries = crate::read_fork_snapshot(&path, Some("s")).unwrap();
        let kinds: Vec<_> = entries.iter().filter_map(|e| e.get("kind").and_then(Value::as_str)).collect();
        assert_eq!(kinds, ["test/after_eio_pre", "test/final"]);
    }

    #[cfg(unix)]
    #[test]
    fn temporary_replacement_before_append_does_not_poison_restored_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restore-before-append.jsonl");
        let backup = dir.path().join("restore-before-append.saved");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":3, "session_id":"s"}), true).unwrap();

        std::fs::rename(&path, &backup).unwrap();
        std::fs::write(&path, b"replaced journal identity").unwrap();
        let err = writer
            .append(&serde_json::json!({"type":"custom", "kind":"test/while_replaced", "data":{}}), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("before append"), "{err}");

        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        assert!(writer.matches_path_checked(&path).unwrap());
        writer.append(&serde_json::json!({"type":"custom", "kind":"test/after_restore", "data":{}}), true).unwrap();
        let entries = crate::read_fork_snapshot(&path, Some("s")).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["kind"], "test/after_restore");
    }

    #[test]
    fn remove_if_empty_unwritten_removes_empty_child_and_refuses_written_or_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("agents/r1");
        let child = run_dir.join("001-empty.jsonl");
        let mut writer = SessionFile::create_new(&child).unwrap();
        assert!(child.exists());
        assert!(crate::lock_path(&child).exists());
        assert!(crate::lock::commit_path(&child).exists());

        // Refusing an oversized first batch leaves len == 0; cleanup removes child, lock sidecars, and empty run_dir.
        let oversized = serde_json::json!({
            "type": "session",
            "version": crate::CURRENT_VERSION,
            "session_id": "s-big",
            "pad": "x".repeat(70 * 1024),
        });
        assert!(writer.append_batch(&[oversized], true).is_err());
        assert!(writer.remove_if_empty_unwritten().unwrap());
        assert!(!writer.remove_if_empty_unwritten().unwrap(), "second call must be an inert no-op");
        assert!(!child.exists());
        assert!(!crate::lock_path(&child).exists());
        assert!(!crate::lock::commit_path(&child).exists());
        assert!(!crate::lock::rollback_path(&child).exists());
        assert!(!run_dir.exists(), "empty child run_dir should be removed");
        drop(writer);

        // Recreating the same path succeeds after lock release.
        let mut recreated = SessionFile::create_new(&child).unwrap();
        recreated
            .append(&serde_json::json!({"type":"session", "version":crate::CURRENT_VERSION, "session_id":"s-ok"}), true)
            .unwrap();
        assert!(!recreated.remove_if_empty_unwritten().unwrap(), "non-empty file must never be removed");
        assert!(child.exists());
        drop(recreated);

        // Sibling files in the same run_dir stay intact.
        let shared_run = dir.path().join("agents/r_shared");
        let keep = shared_run.join("001-keep.jsonl");
        std::fs::create_dir_all(&shared_run).unwrap();
        std::fs::write(&keep, "keep").unwrap();
        let empty_sibling = shared_run.join("002-empty.jsonl");
        let mut sibling_writer = SessionFile::create_new(&empty_sibling).unwrap();
        assert!(sibling_writer.remove_if_empty_unwritten().unwrap());
        drop(sibling_writer);
        assert!(!empty_sibling.exists());
        assert!(keep.exists());
        assert!(shared_run.exists());

        // Replaced path on disk must not be removed.
        let replaced = dir.path().join("agents/r_rep/001-replaced.jsonl");
        let mut rep_writer = SessionFile::create_new(&replaced).unwrap();
        std::fs::remove_file(&replaced).unwrap();
        std::fs::write(&replaced, "foreign").unwrap();
        assert!(!rep_writer.remove_if_empty_unwritten().unwrap(), "foreign replaced inode must be left untouched");
        assert_eq!(std::fs::read_to_string(&replaced).unwrap(), "foreign");
    }
}
