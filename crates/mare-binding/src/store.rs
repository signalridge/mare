//! `mare.store`: session JSONL append/read.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use mlua::{Lua, Table, UserData, UserDataMethods, Value};

use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};
use mare_store::index::{Kinds, Query};
use mare_store::{SessionFile, list_sessions_with_unsupported};

use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, TryLockError,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[cfg(debug_assertions)]
static BEFORE_CLOSE_MARKER: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

#[cfg(debug_assertions)]
pub fn before_close_marker(hook: impl FnOnce() + Send + 'static) {
    *BEFORE_CLOSE_MARKER.lock().unwrap() = Some(Box::new(hook));
}

struct SessionState {
    file: Mutex<Option<SessionFile>>,
    closed: AtomicBool,
    generation: AtomicU64,
    root: PathBuf,
    blocking: crate::blocking::Scope,
}

impl SessionState {
    fn new(file: SessionFile, root: PathBuf, blocking: crate::blocking::Scope) -> Self {
        Self {
            file: Mutex::new(Some(file)),
            closed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            root,
            blocking,
        }
    }

    fn lock(&self) -> anyhow::Result<MutexGuard<'_, Option<SessionFile>>> {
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

    fn close(self: &Arc<Self>, checkpoint: bool) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let root = self.root.clone();
        let finish = move |mut file: Option<SessionFile>| {
            if let Some(f) = file.as_mut()
                && checkpoint
                && record_checkpoint(f, &root).is_err()
            {
                let _ = f.flush();
            }
        };
        match self.file.try_lock() {
            Ok(mut guard) => finish(guard.take()),
            Err(TryLockError::WouldBlock) => {
                // Non-cancellable blocking tasks retain the file lock. Keep their session exclusively
                // owned through checkpointing, without blocking Lua's cancellation cleanup.
                let state = Arc::clone(self);
                let token = match self.blocking.token() {
                    Ok(token) => token,
                    Err(error) => {
                        tracing::error!("session close after blocking scope shutdown: {error}");
                        return;
                    }
                };
                std::thread::spawn(move || {
                    let _token = token;
                    let file = state.file.lock().unwrap_or_else(|e| e.into_inner()).take();
                    finish(file);
                });
            }
            Err(TryLockError::Poisoned(e)) => finish(e.into_inner().take()),
        }
    }
}

fn read_session<T>(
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
/// side-effecting tool, at each step start — SPEC §3.6, dsh session-checkpoint-policy), at an
/// explicit `flush()`, and on close. No timer-based group commit.
pub struct LuaSessionFile {
    /// Closing invalidates the handle immediately. An in-flight operation retains the session
    /// lock and registry entry until it finishes, then releases them after checkpointing.
    file: Arc<SessionState>,
    /// an open journal arms the durable-start gate for tool calls in this VM (SPEC §3.6)
    journal: crate::exec_gate::JournalHold,
    created_new: bool,
}

struct SnapshotRevision {
    file: Arc<SessionState>,
    stamp: mare_store::FileStamp,
    generation: u64,
}

impl UserData for SnapshotRevision {}

fn attachment_dir(path: &Path) -> PathBuf {
    let mut name = path.with_extension("").into_os_string();
    name.push(".attachments");
    PathBuf::from(name)
}

/// A private staging directory lives until the owner and every in-flight blocking write release
/// it. A cancelled Lua future may detach its blocking task; that task's Arc prevents cleanup
/// until the write has actually stopped using the directory.
struct StagingDir {
    path: PathBuf,
    directories: crate::fs::DirectorySyncPlan,
}

impl StagingDir {
    fn capture(path: PathBuf) -> std::io::Result<Self> {
        let path = dunce::canonicalize(path)?;
        let boundary = path.ancestors().last().ok_or_else(|| std::io::Error::other("staging path has no root"))?;
        let directories = crate::fs::capture_directory_sync_plan(&path.join("entry"), boundary, &None)?;
        Ok(Self { path, directories })
    }
}

#[cfg(unix)]
fn open_attachment_relative(
    directory: &std::fs::File,
    name: &std::ffi::OsStr,
    flags: i32,
    mode: u32,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(std::io::Error::other("invalid relative attachment name"));
    }
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    #[cfg(target_os = "linux")]
    match crate::fs::open_beneath_fd(directory.as_raw_fd(), Path::new(name), flags, mode) {
        Ok(file) => return Ok(std::fs::File::from(file)),
        Err(error) if error.raw_os_error() == Some(libc::ENOSYS) => {}
        Err(error) => return Err(error),
    }
    let name = std::ffi::CString::new(name.as_bytes()).map_err(std::io::Error::other)?;
    // Only one checked normal component is resolved below the held directory.
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, mode) };
    if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { std::fs::File::from_raw_fd(fd) }) }
}

#[cfg(unix)]
fn same_attachment_file(a: &std::fs::File, b: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

#[cfg(debug_assertions)]
type AttachmentDirectorySyncHook = Box<dyn Fn(&Path) -> std::io::Result<()>>;

#[cfg(debug_assertions)]
struct BeforeAttachmentDirectorySync(AttachmentDirectorySyncHook);

/// Per-VM fault/ordering seam; not installed into the Lua API.
#[cfg(debug_assertions)]
pub fn before_attachment_directory_sync(lua: &Lua, callback: impl Fn(&Path) -> std::io::Result<()> + 'static) {
    lua.set_app_data(BeforeAttachmentDirectorySync(Box::new(callback)));
}

fn install_staged_attachments(lua: &Lua, stage: &StagingDir, journal: &Path) -> std::io::Result<()> {
    stage.directories.verify()?;
    let entries = std::fs::read_dir(&stage.path)?.collect::<std::io::Result<Vec<_>>>()?;
    for entry in &entries {
        if !entry.file_type()?.is_file() {
            return Err(std::io::Error::other("staged attachment is not a regular file"));
        }
    }
    stage.directories.verify()?;
    let destination = attachment_dir(&dunce::canonicalize(journal)?);
    // The filesystem root is the conservative boundary: the target's intermediate date/
    // session directories may also have been created by the same uncommitted operation.
    let boundary =
        destination.ancestors().last().ok_or_else(|| std::io::Error::other("attachment path has no root"))?;
    let mut publication = crate::fs::capture_directory_sync_plan(&destination, boundary, &None)?;
    publication.verify()?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let parent = &publication.directories[0].1;
        let name = destination.file_name().ok_or_else(|| std::io::Error::other("attachment directory has no name"))?;
        let c_name = std::ffi::CString::new(name.as_bytes()).map_err(std::io::Error::other)?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let target = open_attachment_relative(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        publication.directories.insert(0, (destination.clone(), target));
        publication.verify()?;
        let source = &stage.directories.directories[0].1;
        let target = &publication.directories[0].1;
        for entry in entries {
            let name = entry.file_name();
            let file = open_attachment_relative(source, &name, libc::O_RDONLY, 0)?;
            if !file.metadata()?.is_file() {
                return Err(std::io::Error::other("staged attachment is not a regular file"));
            }
            let c_name = std::ffi::CString::new(name.as_bytes()).map_err(std::io::Error::other)?;
            if unsafe { libc::renameat(source.as_raw_fd(), c_name.as_ptr(), target.as_raw_fd(), c_name.as_ptr()) } != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let installed = open_attachment_relative(target, &name, libc::O_RDONLY, 0)?;
            if !same_attachment_file(&file, &installed)? {
                return Err(std::io::Error::other("attachment identity changed during installation"));
            }
            file.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    {
        mare_shared::private::create_dir_new(&destination)?;
        for entry in entries {
            let installed = destination.join(entry.file_name());
            std::fs::rename(entry.path(), &installed)?;
            std::fs::File::open(installed)?.sync_all()?;
        }
    }
    #[cfg(debug_assertions)]
    if let Some(callback) = lua.remove_app_data::<BeforeAttachmentDirectorySync>() {
        (callback.0)(journal)?;
    }
    #[cfg(not(debug_assertions))]
    let _ = lua;
    publication.sync()?;
    stage.directories.sync()
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if let Err(error) = self.directories.verify() {
            tracing::warn!("staged attachment directory changed before cleanup {}: {error}", self.path.display());
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("could not remove staged attachments {}: {e}", self.path.display());
        }
    }
}

fn write_staged_attachment(stage: Arc<StagingDir>, name: String, bytes: Vec<u8>) -> std::io::Result<()> {
    stage.directories.verify()?;
    #[cfg(not(unix))]
    let path = stage.path.join(&name);
    #[cfg(unix)]
    let created = open_attachment_relative(
        &stage.directories.directories[0].1,
        std::ffi::OsStr::new(&name),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    );
    #[cfg(not(unix))]
    let created = mare_shared::private::create_new(&path);
    match created {
        Ok(mut file) => {
            let result = file.write_all(&bytes).and_then(|_| file.sync_all()).and_then(|_| stage.directories.verify());
            if result.is_err() {
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;
                    let parent = &stage.directories.directories[0].1;
                    if open_attachment_relative(parent, std::ffi::OsStr::new(&name), libc::O_RDONLY, 0)
                        .and_then(|named| same_attachment_file(&file, &named))
                        .unwrap_or(false)
                        && let Ok(name) = std::ffi::CString::new(name.as_bytes())
                    {
                        let _ = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) };
                    }
                }
                #[cfg(not(unix))]
                let _ = std::fs::remove_file(&path);
            }
            result
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            #[cfg(unix)]
            let existing = {
                use std::io::Read;
                let mut file = open_attachment_relative(
                    &stage.directories.directories[0].1,
                    std::ffi::OsStr::new(&name),
                    libc::O_RDONLY,
                    0,
                )?;
                let mut data = Vec::new();
                file.read_to_end(&mut data)?;
                data
            };
            #[cfg(not(unix))]
            let existing = std::fs::read(&path)?;
            stage.directories.verify()?;
            if existing == bytes {
                Ok(())
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "staged attachment hash collision"))
            }
        }
        Err(e) => Err(e),
    }
}

struct AttachmentStage {
    inner: Mutex<Option<Arc<StagingDir>>>,
}

impl AttachmentStage {
    fn acquire(&self) -> mlua::Result<Arc<StagingDir>> {
        self.inner.lock().unwrap().clone().ok_or_else(|| rt_err("attachment staging is closed"))
    }
}

impl UserData for AttachmentStage {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("close", |lua, this, ()| {
            host_only(lua, "close attachment staging")?;
            this.inner.lock().unwrap().take();
            Ok(())
        });
        m.add_async_method("write", |lua, this, (name, data): (String, mlua::LuaString)| {
            let allowed = host_only(&lua, "write staged attachment");
            let stage = this.acquire();
            let bytes = data.as_bytes().to_vec();
            async move {
                allowed?;
                let stage = stage?;
                let mut parts = Path::new(&name).components();
                if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
                    return Err(rt_err("invalid staged attachment name"));
                }
                crate::blocking::spawn(&lua, move || write_staged_attachment(stage, name, bytes))?
                    .await
                    .map_err(rt_err)?
                    .map_err(rt_err)?;
                Ok(true)
            }
        });
    }
}

fn closed() -> mlua::Error {
    mlua::Error::runtime("session file is closed")
}

/// Session management touches locks, indexes and related files, so it is a host operation.
fn host_only(lua: &Lua, operation: &str) -> mlua::Result<()> {
    if mare_shared::exec_ctx::current(lua).is_some() {
        return Err(rt_err(format!("store: {operation} is unavailable inside a tool call")));
    }
    if matches!(
        operation,
        "append"
            | "append_batch"
            | "open"
            | "delete"
            | "install_staged_attachments"
            | "reserve_staging_attachments"
            | "write staged attachment"
            | "checkpoint"
            | "index_append"
            | "index_reconcile"
            | "index_rebuild"
    ) {
        crate::exec_gate::check_unpoisoned(lua)?;
    }
    Ok(())
}

fn check_handle_read(lua: &Lua, file: &LuaSessionFile) -> mlua::Result<()> {
    let path = file.file.lock().map_err(rt_err)?.as_ref().ok_or_else(closed)?.path().to_string_lossy().into_owned();
    crate::exec_ctx::check(lua, "read", &path)
}

impl UserData for LuaSessionFile {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // append(entry, {sync = false, ack}) — sync fsyncs now (the semantic boundaries of SPEC
        // §3.6: before a model call, before a side-effecting tool, at each step start); otherwise
        // a plain write, made durable by the next sync / flush. `ack = call_id` requires a
        // matching tool_state/started entry, implies sync, and admits the call once fsynced.
        m.add_method("append", |lua, this, (v, opts): (Value, Option<Table>)| {
            host_only(lua, "append")?;
            #[cfg(debug_assertions)]
            if crate::exec_gate::take_append_failure(lua) {
                return Err(rt_err("injected journal append failure"));
            }
            let j = lua_to_json(lua, v)?;
            this.write(vec![j], opts)
        });
        // append_batch({entry, ...}, {sync, ack}) — several entries as one write (one fsync with
        // sync); a failed write or fsync truncates the file back to before the batch
        m.add_method("append_batch", |lua, this, (list, opts): (Table, Option<Table>)| {
            host_only(lua, "append_batch")?;
            #[cfg(debug_assertions)]
            if crate::exec_gate::take_append_failure(lua) {
                return Err(rt_err("injected journal append failure"));
            }
            let entries = list
                .sequence_values::<Value>()
                .map(|v| v.and_then(|v| lua_to_json(lua, v)))
                .collect::<mlua::Result<Vec<_>>>()?;
            this.write(entries, opts)
        });
        m.add_method("flush", |lua, this, ()| {
            host_only(lua, "flush")?;
            this.file.lock().map_err(rt_err)?.as_mut().ok_or_else(closed)?.flush().map_err(rt_err)
        });
        // Select this writable journal as the session whose tool starts gate execution.
        m.add_method("activate", |lua, this, ()| {
            host_only(lua, "activate")?;
            this.journal.activate()
        });
        // checkpoint(): fsync and record a resume checkpoint in the session index
        // (SPEC §3.6) — after a compaction; a clean close records one automatically
        m.add_async_method("checkpoint", |lua, this, ()| {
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
        m.add_method("close", |lua, this, ()| {
            host_only(lua, "close")?;
            #[cfg(debug_assertions)]
            if crate::exec_gate::take_close_failure(lua) {
                return Err(rt_err("injected journal close failure"));
            }
            this.journal.release();
            this.file.close(!this.journal.is_poisoned());
            Ok(())
        });
        // A prepared target never became the active journal; do not write its checkpoint.
        m.add_method("discard", |lua, this, ()| {
            host_only(lua, "close")?;
            #[cfg(debug_assertions)]
            if crate::exec_gate::take_discard_before_release_failure(lua) {
                return Err(rt_err("injected discard failure before release"));
            }
            this.journal.release();
            this.file.close(false);
            #[cfg(debug_assertions)]
            if crate::exec_gate::take_close_failure(lua) {
                return Err(rt_err("injected target discard failure"));
            }
            Ok(())
        });
        // Transfer prepared attachments into a newly-created session's exclusive directory.
        m.add_method("install_staged_attachments", |lua, this, stage: mlua::AnyUserData| {
            host_only(lua, "install_staged_attachments")?;
            if !this.created_new {
                return Err(rt_err("attachments can only be installed for a newly created session"));
            }
            let stage = stage.borrow::<AttachmentStage>()?.acquire()?;
            let guard = this.file.lock().map_err(rt_err)?;
            let path = guard.as_ref().ok_or_else(closed)?.path();
            let file = guard.as_ref().ok_or_else(closed)?;
            if !file.matches_path_checked(path).map_err(rt_err)? {
                return Err(rt_err("session attachment target changed before installation"));
            }
            install_staged_attachments(lua, &stage, path).map_err(rt_err)?;
            if !file.matches_path_checked(path).map_err(rt_err)? {
                return Err(rt_err("session attachment target changed during installation"));
            }
            Ok(())
        });
        // stats() -> {scanned_from, checkpoint_mismatch, torn_bytes}: how open validated the file
        m.add_method("stats", |lua, this, ()| {
            check_handle_read(lua, this)?;
            let st = this.file.lock().map_err(rt_err)?.as_ref().ok_or_else(closed)?.stats();
            let t = lua.create_table()?;
            t.set("scanned_from", st.scanned_from)?;
            t.set("checkpoint_mismatch", st.checkpoint_mismatch)?;
            t.set("torn_bytes", st.torn_bytes)?;
            Ok(t)
        });
        m.add_method("path", |lua, this, ()| {
            check_handle_read(lua, this)?;
            Ok(this.file.lock().map_err(rt_err)?.as_ref().ok_or_else(closed)?.path().to_string_lossy().into_owned())
        });
        m.add_method("matches_path", |lua, this, path: String| {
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

impl LuaSessionFile {
    fn write(&self, entries: Vec<serde_json::Value>, opts: Option<Table>) -> mlua::Result<()> {
        let opt = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<Value>>(k).ok().flatten());
        let ack = match opt("ack") {
            None => None,
            Some(Value::String(s)) => Some(s.to_string_lossy()),
            Some(v) => return Err(rt_err(format!("append: ack must be a call id string, got {}", v.type_name()))),
        };
        if let Some(id) = ack.as_deref() {
            self.journal.check_ack()?;
            let matching_start = entries.iter().any(|entry| {
                entry.get("type").and_then(serde_json::Value::as_str) == Some("tool_state")
                    && entry.get("state").and_then(serde_json::Value::as_str) == Some("started")
                    && entry.get("call_id").and_then(serde_json::Value::as_str) == Some(id)
            });
            if !matching_start {
                return Err(rt_err("ack requires a tool_state started record with the same call_id"));
            }
        }
        let sync = ack.is_some() || matches!(opt("sync"), Some(Value::Boolean(true)));
        #[cfg(debug_assertions)]
        if entries.iter().any(|e| {
            e.get("type").and_then(|v| v.as_str()) == Some("state")
                && e.get("state").and_then(|v| v.as_str()) == Some("closed")
        }) && let Some(hook) = BEFORE_CLOSE_MARKER.lock().unwrap().take()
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

fn sessions_root() -> PathBuf {
    mare_shared::paths::sessions_dir()
}

static WARNED_UNSUPPORTED_SESSIONS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn take_unwarned_unsupported(paths: Vec<String>) -> Vec<String> {
    let mut warned = WARNED_UNSUPPORTED_SESSIONS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    paths.into_iter().filter(|path| warned.insert(path.clone())).collect()
}

/// The session index, built from session files on first use.
#[cfg(test)]
static BEFORE_INDEX_WORK: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

fn ready_index(root: &Path) -> anyhow::Result<mare_store::index::Shared> {
    #[cfg(test)]
    if let Some(hook) = BEFORE_INDEX_WORK.lock().unwrap().take() {
        hook();
    }
    mare_store::index::ready(root)
}

/// The resume checkpoint of a session file (none when the index can't be read: a full scan).
fn read_checkpoint(path: &Path) -> Option<mare_store::Checkpoint> {
    let ix = mare_store::index::shared(&sessions_root()).ok()?;
    let ix = ix.lock().unwrap_or_else(|e| e.into_inner());
    ix.checkpoint(path).ok().flatten()
}

/// `index_read` options: scope = "all" | "cwd" | "project" (default "all"; `cwd` defaults to
/// `mare.cwd`), archived = false | true | "any" (default false), kind = "session" | "main" |
/// "fork" | "agent" | "any" (default "session": main sessions and forks), nonempty, id,
/// id_prefix, parent, limit, offset.
fn query_of(lua: &Lua, opts: Option<Table>) -> mlua::Result<Query> {
    let mut q = Query { archived: Some(false), ..Default::default() };
    let Some(o) = opts else { return Ok(q) };
    let s = |k: &str| o.get::<Option<String>>(k);
    let cwd = match s("cwd")? {
        Some(c) => c,
        None => lua.globals().get::<Table>("mare")?.get::<Option<String>>("cwd")?.unwrap_or_default(),
    };
    match s("scope")?.as_deref() {
        None | Some("all") => {}
        Some("cwd") => q.cwd = Some(cwd),
        Some("project") => q.project_root = Some(mare_store::index::project_root(&cwd)),
        Some(other) => return Err(mlua::Error::runtime(format!("index_read: unknown scope {other:?}"))),
    }
    q.archived = match o.get::<Value>("archived")? {
        Value::Nil | Value::Boolean(false) => Some(false),
        Value::Boolean(true) => Some(true),
        Value::String(x) if x.to_str()? == "any" => None,
        other => return Err(mlua::Error::runtime(format!("index_read: archived = {other:?}"))),
    };
    q.kinds = match s("kind")?.as_deref() {
        None | Some("session") => Kinds::Sessions,
        Some("main") => Kinds::Main,
        Some("fork") => Kinds::Fork,
        Some("agent") => Kinds::Agent,
        Some("any") => Kinds::Any,
        Some(other) => return Err(mlua::Error::runtime(format!("index_read: unknown kind {other:?}"))),
    };
    q.nonempty = o.get::<Option<bool>>("nonempty")?.unwrap_or(false);
    (q.id, q.id_prefix, q.parent) = (s("id")?, s("id_prefix")?, s("parent")?);
    q.limit = o.get::<Option<i64>>("limit")?;
    q.offset = o.get::<Option<i64>>("offset")?.unwrap_or(0);
    Ok(q)
}

fn rows_to_lua(lua: &Lua, rows: &[mare_store::index::Row]) -> mlua::Result<Value> {
    json_to_lua(lua, &serde_json::Value::Array(rows.iter().map(|r| r.to_json()).collect()))
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // open(path) -> handle: lock (`<path>.lock`, inode re-checked) → validate (from the last
    // checkpoint when it matches) → append (a torn tail is cut first). Unsupported versions
    // are rejected; the file and existing backups are left untouched.
    t.set(
        "open",
        // open(path, {existing = true}): resuming — a missing file is an error carrying
        // mare_store::NOT_FOUND instead of a new, headerless session (nothing is created)
        lua.create_function(|lua, (p, opts): (String, Option<Table>)| {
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
        })?,
    )?;
    // read(path, {lenient?}) -> entries, skipped, intact, stable (async: parsing runs on the
    // blocking pool). `stable = false`: the file still changed on the stat-checked re-read (a
    // writer appending or rolling back) — mark the read-only view "unstable", never fork from it.
    // `intact`: entries before the first bad line (what a fork of a damaged file may copy).
    // Lock-free with a frozen end; an unterminated final entry never counts. Strict by default: a damaged file (a bad line that isn't a torn tail) is an error carrying
    // mare_store::CORRUPT. `lenient = true` (read-only views of a damaged file) skips bad lines
    // and also returns how many. Never migrates or rewrites the file.
    t.set(
        "read",
        lua.create_async_function(|lua, (p, opts): (String, Option<Table>)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                let lenient = opts.and_then(|o| o.get::<Option<bool>>("lenient").ok().flatten()).unwrap_or(false);
                let (entries, skipped, intact, stable) = crate::blocking::spawn(&lua, move || {
                    if lenient {
                        mare_store::read_entries_lenient_stable(&p)
                    } else {
                        mare_store::read_entries_stable(&p).map(|(e, stable)| {
                            let n = e.len();
                            (e, 0, n, stable)
                        })
                    }
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                Ok((json_to_lua(&lua, &serde_json::Value::Array(entries))?, skipped, intact, stable))
            }
        })?,
    )?;
    t.set(
        "read_bound",
        lua.create_async_function(|lua, (p, lenient): (String, bool)| {
            let allowed = host_only(&lua, "read_snapshot");
            async move {
                allowed?;
                let (entries, skipped) =
                    crate::blocking::spawn(&lua, move || mare_store::read_entries_bound(Path::new(&p), lenient))?
                        .await
                        .map_err(rt_err)?
                        .map_err(rt_err)?;
                Ok((json_to_lua(&lua, &serde_json::Value::Array(entries))?, skipped))
            }
        })?,
    )?;
    // Fork observations are independent of the source writer and its lock.
    t.set(
        "read_fork_snapshot",
        lua.create_async_function(|lua, (path, id): (String, Option<String>)| {
            let allowed = host_only(&lua, "read_snapshot");
            async move {
                allowed?;
                let entries = crate::blocking::spawn(&lua, move || {
                    mare_store::read_fork_snapshot(Path::new(&path), id.as_deref())
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                json_to_lua(&lua, &serde_json::Value::Array(entries))
            }
        })?,
    )?;
    // Read via an independently opened handle verified against the locked writer.
    t.set(
        "read_snapshot",
        lua.create_async_function(|lua, (file, revision): (mlua::AnyUserData, Option<mlua::AnyUserData>)| {
            let allowed = host_only(&lua, "read_snapshot");
            let file = file.borrow::<LuaSessionFile>().map(|f| f.file.clone());
            let revision = revision
                .map(|r| r.borrow::<SnapshotRevision>().map(|r| (r.file.clone(), r.stamp, r.generation)))
                .transpose();
            async move {
                allowed?;
                let file = file?;
                let revision = revision?;
                if revision.as_ref().is_some_and(|(owner, _, _)| !Arc::ptr_eq(owner, &file)) {
                    return Err(rt_err("session snapshot belongs to another file"));
                }
                let (entries, _) = crate::blocking::spawn(&lua, move || {
                    read_session(&file, revision.as_ref().map(|(_, _, generation)| *generation), |f| {
                        f.read_snapshot(revision.map(|(_, stamp, _)| stamp))
                    })
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                json_to_lua(&lua, &serde_json::Value::Array(entries))
            }
        })?,
    )?;
    t.set(
        "read_tail_snapshot",
        lua.create_async_function(|lua, file: mlua::AnyUserData| {
            let allowed = host_only(&lua, "read_snapshot");
            let file = file.borrow::<LuaSessionFile>().map(|f| f.file.clone());
            async move {
                allowed?;
                let file = file?;
                let work_file = file.clone();
                let ((tail, header, stamp), generation) =
                    crate::blocking::spawn(&lua, move || read_session(&work_file, None, |f| f.read_tail_snapshot()))?
                        .await
                        .map_err(rt_err)?
                        .map_err(rt_err)?;
                let out = lua.create_table()?;
                out.set("header", json_to_lua(&lua, &header)?)?;
                out.set("entries", json_to_lua(&lua, &serde_json::Value::Array(tail.entries))?)?;
                out.set("partial", tail.partial)?;
                out.set("stable", true)?;
                out.set("revision", lua.create_userdata(SnapshotRevision { file, stamp, generation })?)?;
                Ok(out)
            }
        })?,
    )?;
    t.set(
        "snapshot_matches",
        lua.create_function(|lua, (file, revision): (mlua::AnyUserData, mlua::AnyUserData)| {
            host_only(lua, "read_snapshot")?;
            let file = file.borrow::<LuaSessionFile>()?;
            let revision = revision.borrow::<SnapshotRevision>()?;
            if !Arc::ptr_eq(&file.file, &revision.file) {
                return Ok(false);
            }
            let guard = file.file.lock().map_err(rt_err)?;
            Ok(file.file.generation.load(Ordering::Acquire) == revision.generation
                && guard.as_ref().is_some_and(|f| f.matches_snapshot(revision.stamp)))
        })?,
    )?;
    // A private, exclusively-created staging directory for a not-yet-published fork.
    t.set(
        "reserve_staging_attachments",
        lua.create_function(|lua, path: String| {
            host_only(lua, "reserve_staging_attachments")?;
            let path = attachment_dir(Path::new(&path));
            mare_shared::private::create_dir_new(&path).map_err(rt_err)?;
            lua.create_userdata(AttachmentStage {
                inner: Mutex::new(Some(Arc::new(StagingDir::capture(path).map_err(rt_err)?))),
            })
        })?,
    )?;
    // list(dir) -> { {path, header, mtime, size} } newest first
    // files(path) -> every file of a session (session, lock, migration backup) — for delete
    t.set(
        "files",
        lua.create_function(|lua, p: String| {
            host_only(lua, "files")?;
            Ok(mare_store::session_files(Path::new(&p))
                .into_iter()
                .map(|f| f.to_string_lossy().into_owned())
                .collect::<Vec<_>>())
        })?,
    )?;
    // delete(path) -> true | nil, err: the session and everything that belongs to it (lock,
    // backup, attachments, snapshots, sub-agent sessions), under its lock — refused (LOCKED /
    // OPEN_HERE) while open. The index is the caller's: append a tombstone {id, deleted = true}.
    t.set(
        "delete",
        lua.create_async_function(|lua, p: String| {
            let allowed = host_only(&lua, "delete");
            async move {
                allowed?;
                let r = crate::blocking::spawn(&lua, move || mare_store::delete_session(Path::new(&p)))?
                    .await
                    .map_err(rt_err)?;
                Ok(match r {
                    Ok(()) => (true, None),
                    Err(e) => (false, Some(format!("{e:#}"))),
                })
            }
        })?,
    )?;
    t.set(
        "list",
        // async: reads the header of every session file in the dir (SPEC §3.6 part five)
        lua.create_async_function(|lua, p: String| {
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
                    let ms =
                        s.modified.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0);
                    e.set("mtime", ms)?;
                    e.set("size", s.size)?;
                    out.set(i + 1, e)?;
                }
                Ok((out, unsupported))
            }
        })?,
    )?;
    // dir(cwd) -> sessions directory for a working directory
    t.set(
        "dir",
        lua.create_function(|_, cwd: String| {
            let d: PathBuf = mare_shared::paths::sessions_dir().join(mare_store::cwd_slug(Path::new(&cwd)));
            Ok(d.to_string_lossy().into_owned())
        })?,
    )?;
    // read_from_compaction(path) -> {entries, partial}: reverse read back to the latest
    // compaction (and the message it keeps from); `partial` = older history not loaded.
    // Strict (CORRUPT on a bad line in the region read), lock-free, frozen end, read-only.
    t.set(
        "read_from_compaction",
        lua.create_async_function(|lua, p: String| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                let (tail, header) = crate::blocking::spawn(&lua, move || {
                    let tail = mare_store::reverse::read_from_compaction(&p)?;
                    let header = mare_store::read_header(&p);
                    anyhow::Ok((tail, header))
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                let t = lua.create_table()?;
                if let Some(h) = header {
                    t.set("header", json_to_lua(&lua, &h)?)?;
                }
                t.set("entries", json_to_lua(&lua, &serde_json::Value::Array(tail.entries))?)?;
                t.set("partial", tail.partial)?;
                t.set("stable", tail.stable)?;
                Ok(t)
            }
        })?,
    )?;
    // read_tail(path, n) -> last n entries
    t.set(
        "read_tail",
        lua.create_async_function(|lua, (p, n): (String, usize)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                let v = crate::blocking::spawn(&lua, move || mare_store::reverse::read_tail(&p, n))?
                    .await
                    .map_err(rt_err)?
                    .map_err(rt_err)?;
                json_to_lua(&lua, &serde_json::Value::Array(v))
            }
        })?,
    )?;
    // index_append(entry) -> row | nil: after appending to a session file, bring its index row
    // up to date with the file ({path, cwd?}: every field comes from the file; `cwd` is the
    // directory a live writer runs in). {id, path, deleted = true}: the session's files were
    // deleted, drop its row (and its sub-agents'). Errors are the caller's to log: the session
    // file stays the source of truth and a reconcile repairs the row.
    t.set(
        "index_append",
        lua.create_async_function(|lua, entry: Table| {
            let allowed = host_only(&lua, "index_append");
            async move {
                allowed?;
                let path: Option<String> = entry.get("path")?;
                let id: Option<String> = entry.get("id")?;
                let cwd: Option<String> = entry.get("cwd")?;
                let deleted = entry.get::<Option<bool>>("deleted")?.unwrap_or(false);
                let root = sessions_root();
                let row = crate::blocking::spawn(&lua, move || {
                    let ix = mare_store::index::shared(&root)?;
                    let mut ix = ix.lock().unwrap_or_else(|e| e.into_inner());
                    if deleted {
                        ix.remove(id.as_deref(), path.as_deref().map(Path::new))?;
                        return anyhow::Ok(None);
                    }
                    let path = path.ok_or_else(|| anyhow::anyhow!("index_append: no path"))?;
                    ix.update(Path::new(&path), cwd.as_deref())
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                match row {
                    Some(r) => json_to_lua(&lua, &r.to_json()),
                    None => Ok(Value::Nil),
                }
            }
        })?,
    )?;
    // index_read(opts?) -> rows, total, unsupported paths. Check changed files on this page so
    // an unsupported session cannot remain selectable through a stale index row.
    t.set(
        "index_read",
        lua.create_async_function(|lua, opts: Option<Table>| {
            let allowed = host_only(&lua, "index_read");
            async move {
                allowed?;
                let q = query_of(&lua, opts)?;
                // The normal index read may build or repair the SQLite database. Diagnostics
                // after poison must scan files without initiating a new write.
                let scan_only = crate::exec_gate::poison_reason(&lua).is_some();
                let root = sessions_root();
                let (rows, total, unsupported) = crate::blocking::spawn(&lua, move || {
                    if scan_only {
                        return mare_store::index::scan_list_with_unsupported(&root, &q);
                    }
                    match ready_index(&root) {
                        Ok(ix) => {
                            let mut index = ix.lock().unwrap_or_else(|e| e.into_inner());
                            let (rows, total) = index.list_checked(&q)?;
                            Ok((rows, total, index.unsupported()))
                        }
                        Err(e) => {
                            let detail = format!("{e:#}");
                            if mare_store::index::must_report_error(&e) {
                                anyhow::bail!("{detail}");
                            }
                            tracing::warn!("session index unavailable, scanning session files: {detail}");
                            mare_store::index::scan_list_with_unsupported(&root, &q)
                        }
                    }
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                Ok((rows_to_lua(&lua, &rows)?, total, unsupported))
            }
        })?,
    )?;
    // index_warn_unsupported(paths) -> paths not yet warned in this process; list and refresh
    // share this set so the same unsupported session isn't announced twice through two routes.
    t.set(
        "index_warn_unsupported",
        lua.create_function(|lua, paths: Vec<String>| {
            host_only(lua, "index_warn_unsupported")?;
            Ok(take_unwarned_unsupported(paths))
        })?,
    )?;
    // index_reconcile() -> {files, updated, removed, failed, pending}: make the index agree with the
    // session files (stat only for unchanged ones); the session plugin runs it in the
    // background at startup
    t.set(
        "index_reconcile",
        lua.create_async_function(|lua, ()| {
            let allowed = host_only(&lua, "index_reconcile");
            async move {
                allowed?;
                let root = sessions_root();
                let r = crate::blocking::spawn(&lua, move || mare_store::index::reconcile(&ready_index(&root)?))?
                    .await
                    .map_err(rt_err)?
                    .map_err(rt_err)?;
                let t = lua.create_table()?;
                t.set("files", r.files)?;
                t.set("updated", r.updated)?;
                t.set("removed", r.removed)?;
                t.set("failed", r.failed)?;
                t.set("pending", r.pending)?;
                t.set("unsupported", r.unsupported)?;
                Ok(t)
            }
        })?,
    )?;
    // index_notice() -> reason | nil: why the index had to be rebuilt in this process (corrupt,
    // schema version change, file missing), handed out once — the caller shows one notice.
    // Opens the database if needed; reads no session file and builds nothing.
    t.set(
        "index_notice",
        lua.create_function(|lua, ()| {
            host_only(lua, "index_notice")?;
            if crate::exec_gate::poison_reason(lua).is_some() {
                return Ok(None);
            }
            let ix = mare_store::index::shared(&sessions_root()).map_err(rt_err)?;
            let why = ix.lock().unwrap_or_else(|e| e.into_inner()).take_notice();
            Ok(why)
        })?,
    )?;
    // index_rebuild() -> row count: every row re-derived from the session files (order and
    // checkpoints kept)
    t.set(
        "index_rebuild",
        lua.create_async_function(|lua, ()| {
            let allowed = host_only(&lua, "index_rebuild");
            async move {
                allowed?;
                let root = sessions_root();
                crate::blocking::spawn(&lua, move || {
                    ready_index(&root)?.lock().unwrap_or_else(|e| e.into_inner()).rebuild()
                })?
                .await
                .map_err(rt_err)?
                .map_err(rt_err)
            }
        })?,
    )?;
    // file_contains(path, query) -> bool (streamed; for cancellable content search)
    t.set(
        "file_contains",
        lua.create_async_function(|lua, (p, q): (String, String)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                crate::blocking::spawn(&lua, move || mare_store::index::file_contains(&p, &q))?.await.map_err(rt_err)
            }
        })?,
    )?;
    // search(path, query) -> snippet | nil: first match in message text (case-insensitive)
    t.set(
        "search",
        lua.create_async_function(|lua, (p, q): (String, String)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                crate::blocking::spawn(&lua, move || mare_store::index::content_snippet(&p, &q))?.await.map_err(rt_err)
            }
        })?,
    )?;
    t.set("root", mare_shared::paths::sessions_dir().to_string_lossy().into_owned())?;
    crate::session_query::install(lua, &t)?;
    mare.set("store", t)?;
    Ok(())
}

#[cfg(test)]
mod staged_attachment_tests {
    use super::*;

    /// Session close can finish on a worker thread and populate the process index cache.
    struct OwnedSessionDir {
        directory: Option<tempfile::TempDir>,
        blocking: crate::blocking::Scope,
    }

    impl OwnedSessionDir {
        fn new() -> Self {
            Self { directory: Some(tempfile::tempdir().unwrap()), blocking: crate::blocking::Scope::default() }
        }

        fn path(&self) -> &Path {
            self.directory.as_ref().unwrap().path()
        }
    }

    impl Drop for OwnedSessionDir {
        fn drop(&mut self) {
            tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(self.blocking.close_and_wait());
            let directory = self.directory.take().unwrap();
            let mut errors = Vec::new();
            if let Err(error) = mare_store::index::close_idle(directory.path()) {
                errors.push(format!("close binding test index {}: {error}", directory.path().display()));
            }
            let path = directory.path().to_path_buf();
            if let Err(error) = directory.close() {
                errors.push(format!("remove binding test directory {}: {error}", path.display()));
            }
            if !errors.is_empty() {
                let message = errors.join("\n");
                if std::thread::panicking() {
                    eprintln!("{message}");
                } else {
                    panic!("{message}");
                }
            }
        }
    }

    #[test]
    fn queued_index_work_keeps_its_submitted_home() {
        const CHILD: &str = "MARE_TEST_INDEX_HOME_SWITCH";
        if let Some(directory) = std::env::var_os(CHILD) {
            let directory = PathBuf::from(directory);
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
                tokio::task::LocalSet::new().run_until(async {
                    let lua = Lua::new();
                    let mare = lua.create_table().unwrap();
                    install(&lua, &mare).unwrap();
                    let store: Table = mare.get("store").unwrap();
                    let reconcile: mlua::Function = store.get("index_reconcile").unwrap();
                    let (started, start) = tokio::sync::oneshot::channel();
                    let (release, released) = std::sync::mpsc::channel();
                    *BEFORE_INDEX_WORK.lock().unwrap() = Some(Box::new(move || {
                        started.send(()).unwrap();
                        released.recv().unwrap();
                    }));
                    let pending = tokio::task::spawn_local(async move { reconcile.call_async::<Table>(()).await });
                    start.await.unwrap();
                    // SAFETY: this branch runs in an isolated child process; the worker has
                    // reached the barrier after capturing its submitted root.
                    unsafe { std::env::set_var("MARE_HOME", directory.join("other")) };
                    release.send(()).unwrap();
                    pending.await.unwrap().unwrap();
                    crate::blocking::close_and_wait(&lua).await;
                    let root = directory.join("original/state/sessions");
                    assert!(root.join("index.sqlite").is_file());
                    assert!(!directory.join("other").exists());
                    mare_store::index::close_idle(&root).unwrap();
                }),
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::staged_attachment_tests::queued_index_work_keeps_its_submitted_home",
                "--nocapture",
            ])
            .env(CHILD, directory.path())
            .env("MARE_HOME", directory.path().join("original"))
            .output()
            .unwrap();
        assert!(result.status.success(), "isolated index work failed: {result:?}");
        directory.close().unwrap();
    }

    #[test]
    fn active_read_does_not_block_close_marker_or_identity_check() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        let dir = OwnedSessionDir::new();
        let path = dir.path().join("session.jsonl");
        let mut writer = SessionFile::create_new(&path).unwrap();
        writer.append(&serde_json::json!({"type":"session", "version":2, "id":"old"}), true).unwrap();
        let file = Arc::new(SessionState::new(writer, dir.path().to_path_buf(), dir.blocking.clone()));
        let lua = Lua::new();
        let handle = lua
            .create_userdata(LuaSessionFile {
                file: file.clone(),
                journal: crate::exec_gate::JournalHold::new(&lua, true, false).unwrap(),
                created_new: true,
            })
            .unwrap();
        lua.globals().set("handle", handle).unwrap();
        lua.globals().set("path", path.to_string_lossy().to_string()).unwrap();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        let revision = lua
            .create_userdata(SnapshotRevision {
                file: file.clone(),
                stamp: mare_store::stamp(&path).unwrap(),
                generation: 0,
            })
            .unwrap();
        lua.globals().set("revision", revision).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let reader_file = file.clone();
        let reader = std::thread::spawn(move || {
            read_session(&reader_file, None, |f| {
                ready_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                f.read_snapshot(None)
            })
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        lua.load("assert(handle:matches_path(path)); assert(mare.store.snapshot_matches(handle, revision)); handle:append({type='state', state='closed'}, {sync=true}); assert(not mare.store.snapshot_matches(handle, revision)); handle:close()").exec().unwrap();
        let elapsed = start.elapsed();
        assert!(SessionFile::open_existing(&path, None).is_err(), "the reader must retain the session lock");
        let _ = release_tx.send(());
        let read_error = reader.join().unwrap().unwrap_err();
        assert!(read_error.to_string().contains("changed"), "{read_error}");
        assert!(elapsed < Duration::from_secs(1), "identity check and marker blocked for {elapsed:?}");
        assert!(SessionFile::open_existing(&path, None).is_ok(), "session must be released after reading");
        let bytes = std::fs::read_to_string(&path).unwrap();
        assert!(bytes.contains("\"state\":\"closed\""));
    }

    #[test]
    fn close_during_blocking_read_returns_before_read_releases_session() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = OwnedSessionDir::new();
        let path = dir.path().join("session.jsonl");
        let file = Arc::new(SessionState::new(
            SessionFile::create_new(&path).unwrap(),
            dir.path().to_path_buf(),
            dir.blocking.clone(),
        ));
        let lua = Lua::new();
        let handle = lua
            .create_userdata(LuaSessionFile {
                file: file.clone(),
                journal: crate::exec_gate::JournalHold::new(&lua, true, false).unwrap(),
                created_new: true,
            })
            .unwrap();
        lua.globals().set("handle", handle).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_file = file.clone();
        let worker = std::thread::spawn(move || {
            let _guard = worker_file.file.lock().unwrap();
            ready_tx.send(()).unwrap();
            // Bound the regression even if close incorrectly waits for this lock.
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        lua.load("handle:close()").exec().unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(1), "close blocked for {elapsed:?}");
        assert!(file.lock().is_err(), "closed handle must reject new work immediately");
        lua.load("assert(not pcall(function() handle:matches_path('unused') end)); handle:close()").exec().unwrap();
        assert!(SessionFile::open_with(&path, None).is_err(), "read still owns session lock");
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if SessionFile::open_with(&path, None).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "session was not released after read completed");
            std::thread::yield_now();
        }
    }

    #[cfg(unix)]
    #[test]
    fn staging_crash_child() {
        let Some(path) = std::env::var_os("MARE_TEST_STAGING_CRASH") else { return };
        let path = PathBuf::from(path);
        mare_shared::private::create_dir_new(&path).unwrap();
        let _stage = Arc::new(StagingDir::capture(path.clone()).unwrap());
        std::fs::write(path.join("image.png"), b"staged").unwrap();
        println!("STAGING_READY");
        std::io::stdout().flush().unwrap();
        std::thread::park();
    }

    #[cfg(unix)]
    #[test]
    fn hard_process_kill_can_leave_a_private_staging_directory() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("stage");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::staged_attachment_tests::staging_crash_child", "--nocapture"])
            .env("MARE_TEST_STAGING_CRASH", &path)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0, "child exited before staging");
            if line.contains("STAGING_READY") {
                break;
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(std::fs::read(path.join("image.png")).unwrap(), b"staged");
    }

    #[test]
    fn cancelled_owner_cleans_only_after_the_blocking_write_releases_its_reference() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("stage");
        mare_shared::private::create_dir_new(&path).unwrap();
        let stage = Arc::new(StagingDir::capture(path.clone()).unwrap());
        let worker = stage.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            write_staged_attachment(worker, "image.png".into(), b"image".to_vec()).unwrap();
        });
        ready_rx.recv().unwrap();
        drop(stage);
        assert!(path.exists(), "a running write still owns the directory");
        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert!(!path.exists(), "the last write must clean up after itself");
    }

    #[test]
    fn install_refuses_replaced_stage_and_target_directories() {
        let root = tempfile::tempdir().unwrap();
        let stage_path = root.path().join("stage.attachments");
        mare_shared::private::create_dir_new(&stage_path).unwrap();
        let stage = Arc::new(StagingDir::capture(stage_path.clone()).unwrap());
        write_staged_attachment(stage.clone(), "image.png".into(), b"image".to_vec()).unwrap();

        let journal = root.path().join("fork.jsonl");
        std::fs::write(&journal, b"").unwrap();
        let displaced_stage = root.path().join("stage-displaced");
        std::fs::rename(&stage_path, &displaced_stage).unwrap();
        mare_shared::private::create_dir_new(&stage_path).unwrap();
        let lua = Lua::new();
        assert!(
            install_staged_attachments(&lua, &stage, &journal).is_err(),
            "replacing the staging directory must be refused before installation"
        );
        assert!(!attachment_dir(&journal).exists(), "failed stage check must not create target attachments");

        // Restore a valid stage and replace the target parent during directory sync.
        let stage2_path = root.path().join("stage2.attachments");
        mare_shared::private::create_dir_new(&stage2_path).unwrap();
        let stage2 = Arc::new(StagingDir::capture(stage2_path).unwrap());
        write_staged_attachment(stage2.clone(), "image.png".into(), b"image".to_vec()).unwrap();

        let target_dir = root.path().join("session-dir");
        mare_shared::private::create_dir_new(&target_dir).unwrap();
        let target_journal = target_dir.join("fork.jsonl");
        std::fs::write(&target_journal, b"").unwrap();
        let displaced_target = root.path().join("session-dir-displaced");
        let target_dir_clone = target_dir.clone();
        let displaced_target_clone = displaced_target.clone();
        before_attachment_directory_sync(&lua, move |_| {
            std::fs::rename(&target_dir_clone, &displaced_target_clone)?;
            mare_shared::private::create_dir_new(&target_dir_clone)
        });
        assert!(
            install_staged_attachments(&lua, &stage2, &target_journal).is_err(),
            "replacing the target parent directory before sync must be refused"
        );
    }
}
