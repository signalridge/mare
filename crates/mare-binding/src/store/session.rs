use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use mlua::{Lua, Table, UserData, UserDataMethods, Value};
use tokio::sync::watch;

use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua, lua_to_json_lossy_bounded, reg, rt_err};
use mare_store::{SessionFile, list_sessions_with_unsupported};

use super::attachments::{
    AttachmentStage, StagingDir, attachment_dir, finish_staged_attachment_sync, install_staged_attachments,
    prepare_and_move_staged_attachments, run_before_attachment_directory_sync_hook,
};
use super::{check_handle_read, closed, host_only, sessions_root};

#[cfg(debug_assertions)]
static BEFORE_CLOSE_MARKER: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

#[cfg(debug_assertions)]
pub fn before_close_marker(hook: impl FnOnce() + Send + 'static) {
    *BEFORE_CLOSE_MARKER.lock().unwrap() = Some(Box::new(hook));
}

#[cfg(debug_assertions)]
static BEFORE_DISCARD_CLOSE: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

#[cfg(debug_assertions)]
pub fn before_discard_close(hook: impl FnOnce() + Send + 'static) {
    *BEFORE_DISCARD_CLOSE.lock().unwrap() = Some(Box::new(hook));
}

#[cfg(debug_assertions)]
static BEFORE_OPEN_ASYNC: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

#[cfg(debug_assertions)]
pub fn before_open_async(hook: impl FnOnce() + Send + 'static) {
    *BEFORE_OPEN_ASYNC.lock().unwrap() = Some(Box::new(hook));
}

#[cfg(debug_assertions)]
static BEFORE_AWAIT_PENDING_CLOSES: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

#[cfg(debug_assertions)]
pub fn before_await_pending_closes(hook: impl FnOnce() + Send + 'static) {
    *BEFORE_AWAIT_PENDING_CLOSES.lock().unwrap() = Some(Box::new(hook));
}

#[cfg(test)]
pub(super) static BEFORE_FINISH_CLOSE_CHECKPOINT: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

static PENDING_CLOSES: Mutex<Vec<(PathBuf, watch::Receiver<bool>)>> = Mutex::new(Vec::new());

struct PendingPathOp(watch::Sender<bool>);

impl Drop for PendingPathOp {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

fn register_pending_path_op(path: PathBuf) -> PendingPathOp {
    let (tx, rx) = watch::channel(false);
    let mut guard = PENDING_CLOSES.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|(_, r)| !*r.borrow());
    guard.push((path, rx));
    PendingPathOp(tx)
}

pub(super) async fn await_pending_closes(path: &Path) {
    let fname = path.file_name();
    loop {
        let pending: Vec<watch::Receiver<bool>> = {
            let mut guard = PENDING_CLOSES.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|(_, rx)| !*rx.borrow());
            guard
                .iter()
                .filter(|(p, _)| p == path || (fname.is_some() && p.file_name() == fname))
                .map(|(_, rx)| rx.clone())
                .collect()
        };
        if pending.is_empty() {
            break;
        }
        #[cfg(debug_assertions)]
        let hook = BEFORE_AWAIT_PENDING_CLOSES.lock().unwrap().take();
        #[cfg(debug_assertions)]
        if let Some(hook) = hook {
            hook();
        }
        for mut rx in pending {
            let _ = rx.wait_for(|done| *done).await;
        }
    }
}

pub(super) struct SessionState {
    pub(super) file: Mutex<Option<SessionFile>>,
    closed: AtomicBool,
    pub(super) generation: AtomicU64,
    root: PathBuf,
    close_path: PathBuf,
    blocking: crate::blocking::Scope,
    pub(super) close_tx: watch::Sender<bool>,
    pub(super) close_rx: watch::Receiver<bool>,
}

#[cfg(test)]
std::thread_local! {
    pub(super) static BEFORE_CLOSE_SIGNAL: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

fn signal_close_done(close_tx: &watch::Sender<bool>) {
    #[cfg(test)]
    BEFORE_CLOSE_SIGNAL.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
    let _ = close_tx.send(true);
}

pub(super) fn finish_close_file(
    file: Option<SessionFile>,
    root: &Path,
    checkpoint: bool,
    close_tx: &watch::Sender<bool>,
) {
    let _ = finish_close_with(file, root, checkpoint, false, close_tx);
}

fn finish_close_with(
    file: Option<SessionFile>,
    root: &Path,
    checkpoint: bool,
    remove_if_empty: bool,
    close_tx: &watch::Sender<bool>,
) -> anyhow::Result<bool> {
    struct CloseDone(watch::Sender<bool>);
    impl Drop for CloseDone {
        fn drop(&mut self) {
            signal_close_done(&self.0);
        }
    }
    let _done = CloseDone(close_tx.clone());
    let remove_res = {
        let mut file = file;
        #[cfg(test)]
        if checkpoint
            && let Some(hook) = BEFORE_FINISH_CLOSE_CHECKPOINT.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            hook();
        }
        let remove_res = if remove_if_empty {
            Some(match file.as_mut() {
                Some(f) => f.remove_if_empty_unwritten(),
                None => Err(anyhow::anyhow!("session file is closed")),
            })
        } else {
            None
        };
        if let Some(f) = file.as_mut()
            && checkpoint
            && !matches!(record_checkpoint(f, root), Ok(true))
        {
            let _ = f.flush();
        }
        remove_res
    };
    remove_res.transpose().map(|removed| removed.unwrap_or(false))
}

impl SessionState {
    pub(super) fn new(file: SessionFile, root: PathBuf, blocking: crate::blocking::Scope) -> Self {
        let close_path = file.path().to_path_buf();
        let (close_tx, close_rx) = watch::channel(false);
        Self {
            file: Mutex::new(Some(file)),
            closed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            root,
            close_path,
            blocking,
            close_tx,
            close_rx,
        }
    }

    pub(super) fn lock(&self) -> anyhow::Result<MutexGuard<'_, Option<SessionFile>>> {
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("session file is closed");
        }
        let guard = self.file.lock().unwrap();
        // A queued operation may have passed the first check before close claimed the handle.
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("session file is closed");
        }
        Ok(guard)
    }

    fn register_pending_close(&self) -> watch::Receiver<bool> {
        let rx = self.close_rx.clone();
        let mut guard = PENDING_CLOSES.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(_, r)| !*r.borrow());
        guard.push((self.close_path.clone(), rx.clone()));
        rx
    }

    pub(super) fn close(self: &Arc<Self>, checkpoint: bool) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Uncontended sync close / Drop releases the handle immediately; only spawn a
        // blocking worker when an in-flight I/O task currently holds the session mutex.
        match self.file.try_lock() {
            Ok(mut guard) => {
                let file = guard.take();
                drop(guard);
                finish_close_file(file, &self.root, checkpoint, &self.close_tx);
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                let _rx = self.register_pending_close();
                let state = Arc::clone(self);
                let finish = move || {
                    let file = state.file.lock().unwrap_or_else(|e| e.into_inner()).take();
                    finish_close_file(file, &state.root, checkpoint, &state.close_tx);
                };
                if let Ok(token) = self.blocking.token() {
                    std::thread::spawn(move || {
                        let _token = token;
                        finish();
                    });
                } else if tokio::runtime::Handle::try_current().is_err() {
                    finish();
                } else {
                    tracing::error!("contended session close deferred until handle drop after blocking scope shutdown");
                }
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                let file = e.into_inner().take();
                finish_close_file(file, &self.root, checkpoint, &self.close_tx);
            }
        }
    }

    pub(super) fn discard_removing_if_empty(self: &Arc<Self>) -> anyhow::Result<bool> {
        if self.closed.swap(true, Ordering::AcqRel) {
            anyhow::bail!("session file is closed");
        }
        let file = self.file.lock().unwrap_or_else(|e| e.into_inner()).take();
        finish_close_with(file, &self.root, false, true, &self.close_tx)
    }

    pub(super) async fn close_async(self: &Arc<Self>, checkpoint: bool) {
        let _ = self.close_async_with(checkpoint, false).await;
    }

    async fn close_async_with(self: &Arc<Self>, checkpoint: bool, remove_if_empty: bool) -> anyhow::Result<bool> {
        let mut rx = self.close_rx.clone();
        if self.closed.swap(true, Ordering::AcqRel) {
            if !*rx.borrow() {
                let _ = rx.wait_for(|done| *done).await;
            }
            if remove_if_empty {
                anyhow::bail!("session file is closed");
            }
            return Ok(false);
        }
        self.register_pending_close();
        let state = Arc::clone(self);
        let spawn_res = self.blocking.spawn(move || {
            #[cfg(debug_assertions)]
            if !checkpoint && let Some(hook) = BEFORE_DISCARD_CLOSE.lock().unwrap_or_else(|e| e.into_inner()).take() {
                hook();
            }
            let file = state.file.lock().unwrap_or_else(|e| e.into_inner()).take();
            finish_close_with(file, &state.root, checkpoint, remove_if_empty, &state.close_tx)
        });
        match spawn_res {
            Ok(handle) => {
                let res = handle.await?;
                let _ = rx.wait_for(|done| *done).await;
                res
            }
            Err(error) => {
                tracing::error!("session close_async after blocking scope shutdown: {error}");
                match self.file.try_lock() {
                    Ok(mut guard) => {
                        let file = guard.take();
                        drop(guard);
                        finish_close_with(file, &self.root, checkpoint, remove_if_empty, &self.close_tx)
                    }
                    Err(std::sync::TryLockError::Poisoned(e)) => {
                        let file = e.into_inner().take();
                        finish_close_with(file, &self.root, checkpoint, remove_if_empty, &self.close_tx)
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        // Contended while the blocking scope is closed: keep close_tx unsignaled
                        // until SessionState drops rather than waiting on a dead pool or signaling early.
                        if remove_if_empty {
                            anyhow::bail!("session discard_async contended during blocking scope shutdown");
                        }
                        Ok(false)
                    }
                }
            }
        }
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        let file = self.file.get_mut().unwrap_or_else(|e| e.into_inner()).take();
        drop(file);
        signal_close_done(&self.close_tx);
    }
}

pub(super) fn read_session<T>(
    state: &SessionState,
    expected: Option<u64>,
    read: impl FnOnce(&mut mare_store::SessionSnapshot) -> anyhow::Result<T>,
) -> anyhow::Result<(T, u64)> {
    let guard = state.lock()?;
    let generation = state.generation.load(Ordering::Acquire);
    if expected.is_some_and(|expected| expected != generation) {
        anyhow::bail!("session source file changed since the tail was read");
    }
    let mut reader = guard.as_ref().ok_or_else(|| anyhow::anyhow!("session file is closed"))?.snapshot_reader()?;
    drop(guard);
    let result = read(&mut reader)?;
    if state.generation.load(Ordering::Acquire) != generation {
        anyhow::bail!("session source file changed while it was read");
    }
    Ok((result, generation))
}

/// A session file. Appends are plain O_APPEND writes; fsync happens only at the semantic
/// boundaries the session plugin marks with `sync = true` (before a model call, before a
/// side-effecting tool, at each step start — session-checkpoint-policy), at an
/// explicit `flush()`, and on close. No timer-based group commit.
pub struct LuaSessionFile {
    /// Closing invalidates the handle immediately. An in-flight operation retains the session
    /// lock and registry entry until it finishes, then releases them after checkpointing.
    pub(super) file: Arc<SessionState>,
    /// an open journal arms the durable-start gate for tool calls in this VM
    pub(super) journal: crate::exec_gate::JournalHold,
    pub(super) created_new: bool,
}

pub(super) struct SnapshotRevision {
    pub(super) file: Arc<SessionState>,
    pub(super) stamp: mare_store::FileStamp,
    pub(super) generation: u64,
}

impl UserData for SnapshotRevision {}

impl UserData for LuaSessionFile {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // append(entry, {sync = false, ack}) — sync fsyncs now (semantic boundaries: before a model
        // call, before a side-effecting tool, at each step start); otherwise a plain write, made
        // durable by the next sync / flush. `ack = tool_call_id` requires a matching tool_state/started
        // entry, implies sync, and admits the call once fsynced.
        reg::sync_method(m, "mare.SessionFile", "append", |lua, this, (v, opts): (Value, Option<Table>)| {
            host_only(lua, "append")?;
            #[cfg(any(test, feature = "test-support"))]
            if crate::exec_gate::take_append_failure(lua) {
                return Err(rt_err("injected journal append failure"));
            }
            let (mut j, lossy) = lua_to_json_lossy_bounded(lua, v, HISTORY_LOSSLESS_MAX_NODES)?;
            crate::projection::JsonProjector::from_lua(lua)?.project_journal_entry_checked(&mut j)?;
            this.write(vec![j], opts)?;
            Ok((true, lossy))
        });
        // append_batch({entry, ...}, {sync, ack}) -> (true, lossy); same key/value/number rules as append
        // sync); a failed write or fsync truncates the file back to before the batch
        reg::sync_method(m, "mare.SessionFile", "append_batch", |lua, this, (list, opts): (Table, Option<Table>)| {
            host_only(lua, "append_batch")?;
            #[cfg(any(test, feature = "test-support"))]
            if crate::exec_gate::take_append_failure(lua) {
                return Err(rt_err("injected journal append failure"));
            }
            let projector = crate::projection::JsonProjector::from_lua(lua)?;
            let mut lossy = false;
            let entries = list
                .sequence_values::<Value>()
                .map(|v| {
                    let (mut j, entry_lossy) = lua_to_json_lossy_bounded(lua, v?, HISTORY_LOSSLESS_MAX_NODES)?;
                    projector.project_journal_entry_checked(&mut j)?;
                    lossy |= entry_lossy;
                    Ok(j)
                })
                .collect::<mlua::Result<Vec<_>>>()?;
            this.write(entries, opts)?;
            Ok((true, lossy))
        });
        reg::async_method(
            m,
            "mare.SessionFile",
            "append_batch_async",
            |lua, this, (list, opts): (Table, Option<Table>)| {
                let prep = (|| -> mlua::Result<_> {
                    host_only(&lua, "append_batch_async")?;
                    #[cfg(any(test, feature = "test-support"))]
                    if crate::exec_gate::take_append_failure(&lua) {
                        return Err(rt_err("injected journal append failure"));
                    }
                    let projector = crate::projection::JsonProjector::from_lua(&lua)?;
                    let mut lossy = false;
                    let entries = list
                        .sequence_values::<Value>()
                        .map(|v| {
                            let (mut j, entry_lossy) = lua_to_json_lossy_bounded(&lua, v?, HISTORY_LOSSLESS_MAX_NODES)?;
                            projector.project_journal_entry_checked(&mut j)?;
                            lossy |= entry_lossy;
                            Ok(j)
                        })
                        .collect::<mlua::Result<Vec<_>>>()?;
                    let (sync, ack_id) = this.parse_write_opts(&entries, opts)?;
                    let ack = match ack_id {
                        Some(id) => Some((this.journal.begin_ack()?, id)),
                        None => None,
                    };
                    #[cfg(debug_assertions)]
                    if entries.iter().any(|e| {
                        mare_store::record::core::<mare_store::record::State>(e)
                            .is_some_and(|record| record.is_closed())
                    }) && let Some(hook) = BEFORE_CLOSE_MARKER.lock().unwrap().take()
                    {
                        hook();
                    }
                    Ok((this.file.clone(), entries, sync, ack, lossy))
                })();
                async move {
                    let (file, entries, sync, ack, lossy) = prep?;
                    crate::blocking::spawn(&lua, move || {
                        let mut guard = file.lock()?;
                        // Count attempts too: a failed write can be rolled back to the same length.
                        file.generation.fetch_add(1, Ordering::AcqRel);
                        guard
                            .as_mut()
                            .ok_or_else(|| anyhow::anyhow!("session file is closed"))?
                            .append_batch(&entries, sync)
                    })?
                    .await
                    .map_err(rt_err)?
                    .map_err(rt_err)?;
                    if let Some((token, id)) = ack {
                        token.ack(id)?;
                    }
                    Ok((true, lossy))
                }
            },
        );
        reg::sync_method(m, "mare.SessionFile", "flush", |lua, this, ()| {
            host_only(lua, "flush")?;
            this.file.lock().map_err(rt_err)?.as_mut().ok_or_else(closed)?.flush().map_err(rt_err)
        });
        reg::async_method(m, "mare.SessionFile", "flush_async", |lua, this, ()| {
            let allowed = host_only(&lua, "flush_async");
            let file = this.file.clone();
            async move {
                allowed?;
                crate::blocking::spawn(&lua, move || {
                    file.lock()?.as_mut().ok_or_else(|| anyhow::anyhow!("session file is closed"))?.flush()
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)
            }
        });
        // Select this writable journal as the session whose tool starts gate execution.
        reg::sync_method(m, "mare.SessionFile", "activate", |lua, this, ()| {
            host_only(lua, "activate")?;
            this.journal.activate()
        });
        // checkpoint(): fsync and record a resume checkpoint in the session index
        // — after a compaction; a clean close records one automatically
        reg::async_method(m, "mare.SessionFile", "checkpoint", |lua, this, ()| {
            let allowed = host_only(&lua, "checkpoint");
            let file = this.file.clone();
            async move {
                allowed?;
                crate::blocking::spawn(&lua, move || match file.lock()?.as_mut() {
                    Some(f) => record_checkpoint(f, &file.root),
                    None => Ok(false),
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)
            }
        });
        // close(): flush, record a checkpoint and release the session (lock + in-process registry)
        // when idle; otherwise defer cleanup until in-flight work completes. Idempotent.
        reg::sync_method(m, "mare.SessionFile", "close", |lua, this, ()| {
            host_only(lua, "close")?;
            #[cfg(any(test, feature = "test-support"))]
            if crate::exec_gate::take_close_failure(lua) {
                return Err(rt_err("injected journal close failure"));
            }
            this.journal.release();
            this.file.close(!this.journal.is_poisoned());
            Ok(())
        });
        reg::async_method(m, "mare.SessionFile", "close_async", |lua, this, ()| {
            let allowed = host_only(&lua, "close");
            let file = Arc::clone(&this.file);
            let checkpoint = !this.journal.is_poisoned();
            #[cfg(any(test, feature = "test-support"))]
            let injected_fail = crate::exec_gate::take_close_failure(&lua);
            #[cfg(not(any(test, feature = "test-support")))]
            let injected_fail = false;
            if allowed.is_ok() && !injected_fail {
                this.journal.release();
            }
            async move {
                allowed?;
                if injected_fail {
                    return Err(rt_err("injected journal close failure"));
                }
                file.close_async(checkpoint).await;
                Ok(())
            }
        });
        // A prepared target never became the active journal; do not write its checkpoint.
        reg::sync_method(m, "mare.SessionFile", "discard", |lua, this, opts: Option<Table>| {
            host_only(lua, "close")?;
            let remove_if_empty = parse_discard_remove_if_empty(opts, this.created_new)?;
            #[cfg(any(test, feature = "test-support"))]
            if crate::exec_gate::take_discard_before_release_failure(lua) {
                return Err(rt_err("injected discard failure before release"));
            }
            this.journal.release();
            let removed = if remove_if_empty {
                Some(this.file.discard_removing_if_empty().map_err(rt_err)?)
            } else {
                this.file.close(false);
                None
            };
            #[cfg(any(test, feature = "test-support"))]
            if crate::exec_gate::take_close_failure(lua) {
                return Err(rt_err("injected target discard failure"));
            }
            Ok(removed)
        });
        reg::async_method(m, "mare.SessionFile", "discard_async", |lua, this, opts: Option<Table>| {
            let parsed = host_only(&lua, "close").and_then(|()| parse_discard_remove_if_empty(opts, this.created_new));
            #[cfg(any(test, feature = "test-support"))]
            let before_fail = crate::exec_gate::take_discard_before_release_failure(&lua);
            #[cfg(not(any(test, feature = "test-support")))]
            let before_fail = false;
            #[cfg(any(test, feature = "test-support"))]
            let close_fail = crate::exec_gate::take_close_failure(&lua);
            #[cfg(not(any(test, feature = "test-support")))]
            let close_fail = false;
            let file = Arc::clone(&this.file);
            if parsed.is_ok() && !before_fail {
                this.journal.release();
            }
            async move {
                let remove_if_empty = parsed?;
                if before_fail {
                    return Err(rt_err("injected discard failure before release"));
                }
                let removed = if remove_if_empty {
                    Some(file.close_async_with(false, true).await.map_err(rt_err)?)
                } else {
                    file.close_async(false).await;
                    None
                };
                if close_fail {
                    return Err(rt_err("injected target discard failure"));
                }
                Ok(removed)
            }
        });
        // Transfer prepared attachments into a newly-created session's exclusive directory.
        reg::sync_method(m, "mare.SessionFile", "install_staged_attachments", |lua, this, stage: mlua::AnyUserData| {
            host_only(lua, "install_staged_attachments")?;
            if !this.created_new {
                return Err(rt_err("attachments can only be installed for a newly created session"));
            }
            let stage = stage.borrow::<AttachmentStage>()?.acquire()?;
            let guard = this.file.lock().map_err(rt_err)?;
            let file = guard.as_ref().ok_or_else(closed)?;
            let path = file.path();
            if !file.matches_path_checked(path).map_err(rt_err)? {
                return Err(rt_err("session attachment target changed before installation"));
            }
            install_staged_attachments(lua, &stage, path).map_err(rt_err)?;
            if !file.matches_path_checked(path).map_err(rt_err)? {
                return Err(rt_err("session attachment target changed during installation"));
            }
            Ok(())
        });
        reg::async_method(
            m,
            "mare.SessionFile",
            "install_staged_attachments_async",
            |lua, this, stage: mlua::AnyUserData| {
                let allowed = host_only(&lua, "install_staged_attachments");
                let created_new = this.created_new;
                let file_state = Arc::clone(&this.file);
                let acquired = if allowed.is_ok() && created_new {
                    Some(stage.borrow::<AttachmentStage>().and_then(|s| s.acquire()))
                } else {
                    None
                };
                async move {
                    allowed?;
                    if !created_new {
                        return Err(rt_err("attachments can only be installed for a newly created session"));
                    }
                    let stage = acquired.transpose()?.ok_or_else(|| rt_err("missing attachment stage"))?;
                    let stage_phase1 = Arc::clone(&stage);
                    let file_phase1 = Arc::clone(&file_state);
                    let (path, publication) = crate::blocking::spawn(&lua, move || -> mlua::Result<_> {
                        let guard = file_phase1.lock().map_err(rt_err)?;
                        let file = guard.as_ref().ok_or_else(closed)?;
                        let path = file.path().to_path_buf();
                        if !file.matches_path_checked(&path).map_err(rt_err)? {
                            return Err(rt_err("session attachment target changed before installation"));
                        }
                        let publication = prepare_and_move_staged_attachments(&stage_phase1, &path).map_err(rt_err)?;
                        Ok((path, publication))
                    })?
                    .await
                    .map_err(rt_err)??;

                    run_before_attachment_directory_sync_hook(&lua, &path).map_err(rt_err)?;

                    let stage_phase2 = Arc::clone(&stage);
                    let file_phase2 = Arc::clone(&file_state);
                    crate::blocking::spawn(&lua, move || -> mlua::Result<()> {
                        finish_staged_attachment_sync(publication, &stage_phase2).map_err(rt_err)?;
                        let guard = file_phase2.lock().map_err(rt_err)?;
                        let file = guard.as_ref().ok_or_else(closed)?;
                        if !file.matches_path_checked(&path).map_err(rt_err)? {
                            return Err(rt_err("session attachment target changed during installation"));
                        }
                        Ok(())
                    })?
                    .await
                    .map_err(rt_err)??;
                    Ok(())
                }
            },
        );
        // stats() -> {scanned_from, checkpoint_mismatch, torn_bytes}: how open validated the file
        reg::sync_method(m, "mare.SessionFile", "stats", |lua, this, ()| {
            check_handle_read(lua, this)?;
            let st = this.file.lock().map_err(rt_err)?.as_ref().ok_or_else(closed)?.stats();
            let t = lua.create_table()?;
            t.set("scanned_from", st.scanned_from)?;
            t.set("checkpoint_mismatch", st.checkpoint_mismatch)?;
            t.set("torn_bytes", st.torn_bytes)?;
            Ok(t)
        });
        reg::sync_method(m, "mare.SessionFile", "path", |lua, this, ()| {
            check_handle_read(lua, this)?;
            Ok(this.file.lock().map_err(rt_err)?.as_ref().ok_or_else(closed)?.path().to_string_lossy().into_owned())
        });
        reg::sync_method(m, "mare.SessionFile", "matches_path", |lua, this, path: String| {
            host_only(lua, "matches_path")?;
            this.file
                .lock()
                .map_err(rt_err)?
                .as_ref()
                .ok_or_else(closed)?
                .matches_path_checked(Path::new(&path))
                .map_err(rt_err)
        });
    }
}

fn parse_discard_remove_if_empty(opts: Option<Table>, created_new: bool) -> mlua::Result<bool> {
    let remove_if_empty =
        opts.as_ref().map(|o| o.get::<Option<bool>>("remove_if_empty")).transpose()?.flatten().unwrap_or(false);
    if remove_if_empty && !created_new {
        return Err(rt_err("discard: remove_if_empty requires a handle opened with create_new = true"));
    }
    Ok(remove_if_empty)
}

impl LuaSessionFile {
    fn parse_write_opts(
        &self,
        entries: &[serde_json::Value],
        opts: Option<Table>,
    ) -> mlua::Result<(bool, Option<String>)> {
        let opt = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<Value>>(k).ok().flatten());
        let ack = match opt("ack") {
            None => None,
            Some(Value::String(s)) => Some(s.to_string_lossy()),
            Some(v) => return Err(rt_err(format!("append: ack must be a call id string, got {}", v.type_name()))),
        };
        if let Some(id) = ack.as_deref() {
            self.journal.check_ack()?;
            let matching_start = entries.iter().any(|entry| {
                mare_store::record::core::<mare_store::record::ToolState>(entry)
                    .is_some_and(|record| record.is_started_for(id))
            });
            if !matching_start {
                return Err(rt_err("ack requires a tool_state started record with the same tool_call_id"));
            }
        }
        let sync = ack.is_some() || matches!(opt("sync"), Some(Value::Boolean(true)));
        Ok((sync, ack))
    }

    fn write(&self, entries: Vec<serde_json::Value>, opts: Option<Table>) -> mlua::Result<()> {
        let (sync, ack) = self.parse_write_opts(&entries, opts)?;
        #[cfg(debug_assertions)]
        if entries
            .iter()
            .any(|e| mare_store::record::core::<mare_store::record::State>(e).is_some_and(|record| record.is_closed()))
            && let Some(hook) = BEFORE_CLOSE_MARKER.lock().unwrap().take()
        {
            hook();
        }
        let mut file = self.file.lock().map_err(rt_err)?;
        // Count attempts too: a failed write can be rolled back to the same length.
        self.file.generation.fetch_add(1, Ordering::AcqRel);
        file.as_mut().ok_or_else(closed)?.append_batch(&entries, sync).map_err(rt_err)?;
        if let Some(id) = ack {
            self.journal.ack(id)?;
        }
        Ok(())
    }
}

/// fsync, then record the file's resume checkpoint and source generation in the session index
/// (which also catches the session's row up with what was appended).
fn record_checkpoint(f: &mut SessionFile, root: &Path) -> anyhow::Result<bool> {
    match f.checkpoint()? {
        Some(c) => {
            let path = f.path().to_path_buf();
            if !f.matches_path(&path) {
                return Ok(false);
            }
            let generation = mare_store::index::checkpoint_generation(&path)?;
            if !f.matches_path(&path) {
                return Ok(false);
            }
            let ix = mare_store::index::shared(root)?;
            ix.lock().unwrap_or_else(|e| e.into_inner()).set_checkpoint_for_generation(&path, &c, generation)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

impl Drop for LuaSessionFile {
    fn drop(&mut self) {
        self.file.close(!self.journal.is_poisoned());
    }
}

/// The resume checkpoint of a session file (none when the index can't be read: a full scan).
fn read_checkpoint(path: &Path) -> Option<mare_store::Checkpoint> {
    let ix = mare_store::index::shared(&sessions_root()).ok()?;
    let ix = ix.lock().unwrap_or_else(|e| e.into_inner());
    ix.checkpoint(path).ok().flatten()
}

pub(super) fn install_session_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // open(path) -> handle: lock (`<path>.lock`, inode re-checked) → validate (from the last
    // checkpoint when it matches) → append (a torn tail is cut first). Unsupported versions
    // are rejected; the file and existing backups are left untouched.
    reg::set_sync_fn(
        lua,
        t,
        "mare.store",
        // open(path, {existing = true}): resuming — a missing file is an error carrying
        // mare_store::NOT_FOUND instead of a new, headerless session (nothing is created)
        "open",
        |lua, (p, opts): (String, Option<Table>)| {
            host_only(lua, "open")?;
            let existing =
                opts.as_ref().and_then(|o| o.get::<Option<bool>>("existing").ok().flatten()).unwrap_or(false);
            let auxiliary =
                opts.as_ref().map(|o| o.get::<Option<bool>>("auxiliary")).transpose()?.flatten().unwrap_or(false);
            // a matching checkpoint lets open validate only what was appended after it
            let cp = read_checkpoint(Path::new(&p));
            let create_new =
                opts.as_ref().map(|o| o.get::<Option<bool>>("create_new")).transpose()?.flatten().unwrap_or(false);
            if existing && create_new {
                return Err(rt_err("store.open: existing and create_new are mutually exclusive"));
            }
            let f = if create_new {
                SessionFile::create_new(Path::new(&p))
            } else if existing {
                SessionFile::open_existing(Path::new(&p), cp.as_ref())
            } else {
                SessionFile::open_with(Path::new(&p), cp.as_ref())
            };
            let file = Arc::new(SessionState::new(f.map_err(rt_err)?, sessions_root(), crate::blocking::scope(lua)));
            let defer_activation = opts
                .as_ref()
                .map(|o| o.get::<Option<bool>>("defer_activation"))
                .transpose()?
                .flatten()
                .unwrap_or(false);
            Ok(LuaSessionFile {
                file,
                journal: crate::exec_gate::JournalHold::new(lua, auxiliary, defer_activation)?,
                created_new: create_new,
            })
        },
    )?;
    reg::set_async_fn(lua, t, "mare.store", "open_async", |lua, (p, opts): (String, Option<Table>)| {
        let allowed = host_only(&lua, "open");
        let parsed = (|| -> mlua::Result<(bool, bool, bool, bool)> {
            let existing =
                opts.as_ref().and_then(|o| o.get::<Option<bool>>("existing").ok().flatten()).unwrap_or(false);
            let auxiliary =
                opts.as_ref().map(|o| o.get::<Option<bool>>("auxiliary")).transpose()?.flatten().unwrap_or(false);
            let create_new =
                opts.as_ref().map(|o| o.get::<Option<bool>>("create_new")).transpose()?.flatten().unwrap_or(false);
            if existing && create_new {
                return Err(rt_err("store.open: existing and create_new are mutually exclusive"));
            }
            let defer_activation = opts
                .as_ref()
                .map(|o| o.get::<Option<bool>>("defer_activation"))
                .transpose()?
                .flatten()
                .unwrap_or(false);
            Ok((existing, auxiliary, create_new, defer_activation))
        })();
        async move {
            allowed?;
            let (existing, auxiliary, create_new, defer_activation) = parsed?;
            await_pending_closes(Path::new(&p)).await;
            let path = PathBuf::from(&p);
            let open_guard = register_pending_path_op(path.clone());
            let (open_res, _open_guard) = crate::blocking::spawn(&lua, move || {
                #[cfg(debug_assertions)]
                let hook = BEFORE_OPEN_ASYNC.lock().unwrap().take();
                #[cfg(debug_assertions)]
                if let Some(hook) = hook {
                    hook();
                }
                // a matching checkpoint lets open validate only what was appended after it
                let cp = read_checkpoint(&path);
                let res = if create_new {
                    SessionFile::create_new(&path)
                } else if existing {
                    SessionFile::open_existing(&path, cp.as_ref())
                } else {
                    SessionFile::open_with(&path, cp.as_ref())
                };
                // Drop order matters: `res` (and any opened flock/session lock) drops first
                // if this blocking future was aborted, then `open_guard` signals waiters.
                (res, open_guard)
            })?
            .await
            .map_err(rt_err)?;
            let f = open_res.map_err(rt_err)?;
            let file = Arc::new(SessionState::new(f, sessions_root(), crate::blocking::scope(&lua)));
            Ok(LuaSessionFile {
                file,
                journal: crate::exec_gate::JournalHold::new(&lua, auxiliary, defer_activation)?,
                created_new: create_new,
            })
        }
    })?;
    // A private, exclusively-created staging directory for a not-yet-published fork.
    reg::set_sync_fn(lua, t, "mare.store", "reserve_staging_attachments", |lua, path: String| {
        host_only(lua, "reserve_staging_attachments")?;
        let path = attachment_dir(Path::new(&path));
        mare_shared::private::create_dir_new(&path).map_err(rt_err)?;
        lua.create_userdata(AttachmentStage {
            inner: Mutex::new(Some(Arc::new(StagingDir::capture(path).map_err(rt_err)?))),
        })
    })?;
    reg::set_async_fn(lua, t, "mare.store", "reserve_staging_attachments_async", |lua, path: String| {
        let allowed = host_only(&lua, "reserve_staging_attachments");
        async move {
            allowed?;
            let path = attachment_dir(Path::new(&path));
            let staged = crate::blocking::spawn(&lua, move || -> std::io::Result<StagingDir> {
                mare_shared::private::create_dir_new(&path)?;
                StagingDir::capture(path)
            })?
            .await
            .map_err(rt_err)?
            .map_err(rt_err)?;
            lua.create_userdata(AttachmentStage { inner: Mutex::new(Some(Arc::new(staged))) })
        }
    })?;
    // Read an attachment for `journal` by directory-handle constraint, refusing symlinked
    // attachment directories/files and verifying content sha256 against the attachment name.
    reg::set_async_fn(
        lua,
        t,
        "mare.store",
        "read_attachment",
        |lua, (journal, name, max_bytes): (String, String, Option<u64>)| {
            let allowed = host_only(&lua, "read_attachment");
            let max = max_bytes.unwrap_or(32 * 1024 * 1024);
            async move {
                allowed?;
                let journal = PathBuf::from(journal);
                match crate::blocking::spawn(&lua, move || {
                    super::attachments::read_verified_attachment(&journal, &name, max)
                })?
                .await
                {
                    Ok(Ok(mut bytes)) => {
                        bytes.reserve_exact(1);
                        Ok(mlua::MultiValue::from_vec(vec![Value::String(lua.create_external_string(bytes)?)]))
                    }
                    Ok(Err(e)) => Ok(mlua::MultiValue::from_vec(vec![
                        Value::Nil,
                        Value::String(lua.create_string(e.to_string())?),
                    ])),
                    Err(e) => Err(rt_err(e)),
                }
            }
        },
    )?;
    // list(dir) -> { {path, header, mtime, size} } newest first
    // files(path) -> every file of a session (session, lock, attachments, snapshots, sub-agents) — for delete
    reg::set_sync_fn(lua, t, "mare.store", "files", |lua, p: String| {
        host_only(lua, "files")?;
        Ok(mare_store::session_files(Path::new(&p))
            .into_iter()
            .map(|f| f.to_string_lossy().into_owned())
            .collect::<Vec<_>>())
    })?;
    // delete(path) -> true | nil, err: the session and everything that belongs to it (lock,
    // backup, attachments, snapshots, sub-agent sessions), under its lock — refused (LOCKED /
    // OPEN_HERE) while open. The index is the caller's: append a tombstone {session_id, deleted = true}.
    reg::set_async_fn(lua, t, "mare.store", "delete", |lua, p: String| {
        let allowed = host_only(&lua, "delete");
        async move {
            allowed?;
            await_pending_closes(Path::new(&p)).await;
            let r = crate::blocking::spawn(&lua, move || mare_store::delete_session(Path::new(&p)))?
                .await
                .map_err(rt_err)?;
            Ok(match r {
                Ok(()) => (true, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            })
        }
    })?;
    // async: reads the header of every session file in the dir
    reg::set_async_fn(lua, t, "mare.store", "list", |lua, p: String| {
        let allowed = host_only(&lua, "list");
        async move {
            allowed?;
            let (sessions, unsupported) =
                crate::blocking::spawn(&lua, move || list_sessions_with_unsupported(Path::new(&p)))?
                    .await
                    .map_err(rt_err)?;
            let out = lua.create_table()?;
            for (i, s) in sessions.into_iter().enumerate() {
                let e = lua.create_table()?;
                e.set("path", s.path.to_string_lossy().into_owned())?;
                if let Some(h) = &s.header {
                    e.set("header", json_to_lua(&lua, h)?)?;
                }
                let ms = s.modified.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0);
                e.set("mtime", ms)?;
                e.set("size", s.size)?;
                out.set(i + 1, e)?;
            }
            Ok((out, unsupported))
        }
    })?;
    // dir(cwd) -> sessions directory for a working directory
    reg::set_sync_fn(lua, t, "mare.store", "dir", |_, cwd: String| {
        let d: PathBuf = mare_shared::paths::sessions_dir().join(mare_store::cwd_slug(Path::new(&cwd)));
        Ok(d.to_string_lossy().into_owned())
    })?;
    // plain_path(path) -> canonical plain `.jsonl` path (strips `.gz` from `.jsonl.gz`)
    reg::set_sync_fn(lua, t, "mare.store", "plain_path", |_, p: String| {
        Ok(mare_store::compression::plain_path(Path::new(&p)).to_string_lossy().into_owned())
    })?;
    // resolve_path(path) -> existing on-disk session file path (preferring `.jsonl` over `.jsonl.gz`), or nil
    reg::set_sync_fn(lua, t, "mare.store", "resolve_path", |lua, p: String| {
        host_only(lua, "resolve_path")?;
        Ok(mare_store::compression::resolve_existing_path(Path::new(&p))
            .map(|path| path.to_string_lossy().into_owned()))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::ObjectLike;

    fn new_lua_handle(
        lua: &Lua,
        writer: SessionFile,
        root: &Path,
        created_new: bool,
    ) -> mlua::Result<mlua::AnyUserData> {
        let file = Arc::new(SessionState::new(writer, root.to_path_buf(), crate::blocking::scope(lua)));
        lua.create_userdata(LuaSessionFile {
            file,
            journal: crate::exec_gate::JournalHold::new(lua, true, false)?,
            created_new,
        })
    }

    #[tokio::test]
    async fn discard_and_discard_async_support_remove_if_empty_opt_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let lua = Lua::new();

        // 1. Existing 0-arg discard() and discard_async() leave empty created_new file on disk and return nil.
        let keep_sync = dir.path().join("keep-sync.jsonl");
        let h_keep_sync = new_lua_handle(&lua, SessionFile::create_new(&keep_sync).unwrap(), dir.path(), true).unwrap();
        assert!(h_keep_sync.call_method::<Option<bool>>("discard", ()).unwrap().is_none());
        assert!(keep_sync.exists(), "0-arg discard() must keep file on disk");

        let keep_async = dir.path().join("keep-async.jsonl");
        let h_keep_async =
            new_lua_handle(&lua, SessionFile::create_new(&keep_async).unwrap(), dir.path(), true).unwrap();
        assert!(h_keep_async.call_async_method::<Option<bool>>("discard_async", ()).await.unwrap().is_none());
        assert!(keep_async.exists(), "0-arg discard_async() must keep file on disk");

        // 2. discard({ remove_if_empty = true }) and discard_async({ remove_if_empty = true })
        //    remove unwritten empty files, lock sidecars, and empty agents run_dir, returning true.
        let child_sync = dir.path().join("agents/r_sync/001-empty.jsonl");
        let h_child_sync =
            new_lua_handle(&lua, SessionFile::create_new(&child_sync).unwrap(), dir.path(), true).unwrap();
        let opts_sync = lua.create_table().unwrap();
        opts_sync.set("remove_if_empty", true).unwrap();
        assert!(h_child_sync.call_method::<bool>("discard", opts_sync).unwrap());
        assert!(!child_sync.exists());
        assert!(!mare_store::lock_path(&child_sync).exists());
        assert!(!mare_store::commit_path(&child_sync).exists());
        assert!(!child_sync.parent().unwrap().exists());

        let child_async = dir.path().join("agents/r_async/001-empty.jsonl");
        let h_child_async =
            new_lua_handle(&lua, SessionFile::create_new(&child_async).unwrap(), dir.path(), true).unwrap();
        let opts_async = lua.create_table().unwrap();
        opts_async.set("remove_if_empty", true).unwrap();
        assert!(h_child_async.call_async_method::<bool>("discard_async", opts_async).await.unwrap());
        assert!(!child_async.exists());
        assert!(!mare_store::lock_path(&child_async).exists());
        assert!(!mare_store::commit_path(&child_async).exists());
        assert!(!child_async.parent().unwrap().exists());

        // 3. Non-empty created_new file is preserved, returns false, and closes cleanly.
        let non_empty = dir.path().join("agents/r_nonempty/001-written.jsonl");
        let mut w_non_empty = SessionFile::create_new(&non_empty).unwrap();
        w_non_empty
            .append(
                &serde_json::json!({"type":"session","version":mare_store::CURRENT_VERSION,"session_id":"s-ne"}),
                true,
            )
            .unwrap();
        let h_non_empty = new_lua_handle(&lua, w_non_empty, dir.path(), true).unwrap();
        let opts_ne = lua.create_table().unwrap();
        opts_ne.set("remove_if_empty", true).unwrap();
        assert!(!h_non_empty.call_async_method::<bool>("discard_async", opts_ne).await.unwrap());
        assert!(non_empty.exists(), "non-empty file must never be removed by remove_if_empty");
        SessionFile::open_existing(&non_empty, None).expect("lock must be released after discard_async");

        // 3b. Replaced file on disk returns false and leaves replacement + run_dir untouched.
        for (name, use_async) in [("r_rep_sync", false), ("r_rep_async", true)] {
            let replaced = dir.path().join(format!("agents/{name}/001-replaced.jsonl"));
            let handle = new_lua_handle(&lua, SessionFile::create_new(&replaced).unwrap(), dir.path(), true).unwrap();
            std::fs::remove_file(&replaced).unwrap();
            std::fs::write(&replaced, "foreign-replacement").unwrap();
            let opts_rep = lua.create_table().unwrap();
            opts_rep.set("remove_if_empty", true).unwrap();
            let removed = if use_async {
                handle.call_async_method::<bool>("discard_async", opts_rep).await.unwrap()
            } else {
                handle.call_method::<bool>("discard", opts_rep).unwrap()
            };
            assert!(!removed, "replaced inode must return false");
            assert_eq!(std::fs::read_to_string(&replaced).unwrap(), "foreign-replacement");
            assert!(replaced.parent().unwrap().exists());
        }

        // 4. created_new = false refuses remove_if_empty = true in both sync and async paths.
        let existing_path = dir.path().join("existing-empty.jsonl");
        drop(SessionFile::create_new(&existing_path).unwrap());
        let h_existing =
            new_lua_handle(&lua, SessionFile::open_with(&existing_path, None).unwrap(), dir.path(), false).unwrap();
        let opts_err1 = lua.create_table().unwrap();
        opts_err1.set("remove_if_empty", true).unwrap();
        assert!(h_existing.call_method::<()>("discard", opts_err1).is_err());
        let opts_err2 = lua.create_table().unwrap();
        opts_err2.set("remove_if_empty", true).unwrap();
        assert!(h_existing.call_async_method::<()>("discard_async", opts_err2).await.is_err());
        assert!(existing_path.exists());
        h_existing.call_async_method::<()>("discard_async", ()).await.unwrap();

        crate::blocking::close_and_wait(&lua).await;
        let _ = mare_store::index::close_idle(dir.path());
    }
}
