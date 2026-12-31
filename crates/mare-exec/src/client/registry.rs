//! One executor per declared environment for the whole process, whoever uses it.
//!
//! A mare process runs many Lua VMs, each on its own thread and runtime. They reach an
//! environment through [`Handle`]s on a shared entry, keyed by the environment's id and the
//! fingerprint of its declaration, so two VMs with different declarations of one id never take
//! each other's executor. All connection I/O runs on one thread of its own (`mare-exec`), which
//! no VM can stall.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use tokio::runtime;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use super::conn::Connection;
use super::error::{EnvCode, ExecError};
use super::launch::Launch;
use crate::protocol::TargetInfo;

type Key = (String, String);
type Attempt = watch::Receiver<Option<Result<Connection, ExecError>>>;

static ENTRIES: LazyLock<Mutex<HashMap<Key, Arc<Entry>>>> = LazyLock::new(Mutex::default);

/// Temp files staged on a `(id, generation)` environment whose rename/remove never finished
/// (e.g. due to a dropped connection). Stored outside `Entry` so even a single-handle reconnect
/// cleans up orphans left behind by a killed executor.
static ORPHAN_TEMPS: LazyLock<Mutex<HashMap<Key, HashSet<String>>>> = LazyLock::new(Mutex::default);

/// Counts executor processes over all entries: an entry closed and declared again must not
/// reuse an epoch, or what belonged to its former executor would look current.
static EPOCHS: AtomicU64 = AtomicU64::new(0);

static RUNTIME: LazyLock<runtime::Handle> = LazyLock::new(|| {
    let runtime = runtime::Builder::new_current_thread().enable_all().build().expect("a runtime for executors");
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
        .name("mare-exec".into())
        .spawn(move || runtime.block_on(std::future::pending::<()>()))
        .expect("a thread for executors");
    handle
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    /// Never opened.
    Idle,
    Connecting,
    Ready,
    /// The last attempt failed or its connection ended; `error` says why. Opening tries again.
    Lost,
    Closed,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub kind: StatusKind,
    pub error: Option<ExecError>,
}

impl From<StatusKind> for Status {
    fn from(kind: StatusKind) -> Self {
        Self { kind, error: None }
    }
}

struct Entry {
    key: Key,
    launch: Launch,
    state: Mutex<State>,
    status: watch::Sender<Status>,
}

struct State {
    handles: usize,
    link: Link,
    epoch: u64,
}

enum Link {
    Down,
    Connecting(Attempt, AbortHandle),
    Up(Connection),
}

impl Entry {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn closed(&self) -> ExecError {
        ExecError::env(EnvCode::Closed, format!("environment {} was closed", self.key.0))
    }

    /// The attempt in progress, or a new one.
    fn attempt(self: &Arc<Self>, state: &mut State) -> Attempt {
        if let Link::Connecting(attempt, _) = &state.link {
            return attempt.clone();
        }
        let (done, attempt) = watch::channel(None);
        let entry = self.clone();
        let task = RUNTIME.spawn(async move {
            let epoch = EPOCHS.fetch_add(1, Ordering::Relaxed) + 1;
            let opened = Connection::open(&entry.key.0, &entry.launch, epoch).await;
            entry.settle(&opened);
            let _ = done.send(Some(opened.clone()));
            if let Ok(connection) = opened {
                entry.cleanup_orphans(&connection);
                let why = connection.ended().await;
                entry.drop_link(epoch, why);
            }
        });
        state.link = Link::Connecting(attempt.clone(), task.abort_handle());
        self.status.send_replace(StatusKind::Connecting.into());
        attempt
    }

    fn settle(&self, opened: &Result<Connection, ExecError>) {
        let mut state = self.state();
        match opened {
            // The last handle closed while the handshake was finishing.
            Ok(connection) if state.handles == 0 => connection.close(),
            Ok(connection) => {
                state.epoch = connection.epoch();
                state.link = Link::Up(connection.clone());
                self.status.send_replace(StatusKind::Ready.into());
            }
            Err(_) if state.handles == 0 => {}
            Err(error) => {
                state.link = Link::Down;
                self.status.send_replace(Status { kind: StatusKind::Lost, error: Some(error.clone()) });
            }
        }
    }

    fn drop_link(&self, epoch: u64, why: ExecError) {
        let mut state = self.state();
        if matches!(&state.link, Link::Up(connection) if connection.epoch() == epoch) {
            state.link = Link::Down;
            self.status.send_replace(Status { kind: StatusKind::Lost, error: Some(why) });
        }
    }

    fn cleanup_orphans(self: &Arc<Self>, connection: &Connection) {
        if !connection.has_method(crate::protocol::FS_REMOVE) {
            return;
        }
        let paths: Vec<String> = {
            let mut map = ORPHAN_TEMPS.lock().unwrap_or_else(|e| e.into_inner());
            let Some(set) = map.get_mut(&self.key) else { return };
            let drained: Vec<String> = set.drain().collect();
            if set.is_empty() {
                map.remove(&self.key);
            }
            drained
        };
        if paths.is_empty() {
            return;
        }
        let key = self.key.clone();
        let conn = connection.clone();
        RUNTIME.spawn(async move {
            for path in paths {
                if let Err(ExecError::Env { code: EnvCode::Lost, .. }) = conn.remove(&path, false, false).await {
                    ORPHAN_TEMPS.lock().unwrap_or_else(|e| e.into_inner()).entry(key.clone()).or_default().insert(path);
                }
            }
        });
    }
}

/// A caller's hold on an environment. The executor runs until the last handle of its entry is
/// closed or dropped; closing one handle does nothing to the others.
pub struct Handle {
    entry: Arc<Entry>,
    closed: AtomicBool,
}

/// A handle on the environment `id` as `launch` declares it. Starts nothing: see
/// [`Handle::open`].
pub fn connect(id: &str, launch: Launch) -> Handle {
    let key = (id.to_owned(), launch.generation());
    let mut entries = ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
    let entry = entries.entry(key).or_insert_with_key(|key| {
        Arc::new(Entry {
            key: key.clone(),
            launch,
            state: Mutex::new(State { handles: 0, link: Link::Down, epoch: 0 }),
            status: watch::Sender::new(StatusKind::Idle.into()),
        })
    });
    entry.state().handles += 1;
    Handle { entry: entry.clone(), closed: AtomicBool::new(false) }
}

impl Handle {
    pub fn id(&self) -> &str {
        &self.entry.key.0
    }

    /// The declaration's fingerprint, which reconnecting does not change.
    pub fn generation(&self) -> &str {
        &self.entry.key.1
    }

    /// Which executor process is, or was last, behind this environment; 0 before the first.
    /// It grows with every new one.
    pub fn epoch(&self) -> u64 {
        self.entry.state().epoch
    }

    /// The live connection, made now if there is none. Callers that ask at the same time share
    /// one attempt, and one that stops waiting does not cancel it for the others.
    pub async fn open(&self) -> Result<Connection, ExecError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(self.entry.closed());
        }
        let mut attempt = {
            let mut state = self.entry.state();
            match &state.link {
                Link::Up(connection) if connection.is_live() => return Ok(connection.clone()),
                _ => self.entry.attempt(&mut state),
            }
        };
        let opened = attempt.wait_for(Option::is_some).await.map(|opened| opened.clone());
        match opened {
            Ok(opened) => opened.expect("waited for it"),
            // Closing the last handle aborted the attempt.
            Err(_) => Err(self.entry.closed()),
        }
    }

    /// What the executor said about its machine, while connected.
    pub fn info(&self) -> Option<TargetInfo> {
        match &self.entry.state().link {
            Link::Up(connection) => Some(connection.info().clone()),
            _ => None,
        }
    }

    pub fn status(&self) -> Status {
        if self.closed.load(Ordering::Relaxed) {
            return StatusKind::Closed.into();
        }
        self.entry.status.borrow().clone()
    }

    pub fn record_orphan_temp(&self, path: String) {
        ORPHAN_TEMPS.lock().unwrap_or_else(|e| e.into_inner()).entry(self.entry.key.clone()).or_default().insert(path);
    }

    pub fn clear_orphan_temp(&self, path: &str) {
        let mut map = ORPHAN_TEMPS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = map.get_mut(&self.entry.key) {
            set.remove(path);
            if set.is_empty() {
                map.remove(&self.entry.key);
            }
        }
    }

    /// Best-effort cleanup of temp files staged on an earlier dropped connection.
    pub async fn cleanup_orphans_now(&self, connection: &Connection) {
        if !connection.has_method(crate::protocol::FS_REMOVE) {
            return;
        }
        let paths: Vec<String> = {
            let mut map = ORPHAN_TEMPS.lock().unwrap_or_else(|e| e.into_inner());
            let Some(set) = map.get_mut(&self.entry.key) else { return };
            let drained: Vec<String> = set.drain().collect();
            if set.is_empty() {
                map.remove(&self.entry.key);
            }
            drained
        };
        for path in paths {
            if let Err(ExecError::Env { code: EnvCode::Lost, .. }) = connection.remove(&path, false, false).await {
                self.record_orphan_temp(path);
            }
        }
    }

    /// Follows the environment's status. A slow reader sees the latest one, not every one.
    pub fn watch_status(&self) -> watch::Receiver<Status> {
        self.entry.status.subscribe()
    }

    /// Let go of the environment. The last handle's close stops the executor, which ends every
    /// command it still runs.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        let link = {
            let mut entries = ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
            let mut state = self.entry.state();
            state.handles -= 1;
            if state.handles > 0 {
                return;
            }
            entries.remove(&self.entry.key);
            std::mem::replace(&mut state.link, Link::Down)
        };
        match link {
            Link::Down => {}
            Link::Connecting(_, attempt) => attempt.abort(),
            Link::Up(connection) => connection.close(),
        }
        self.entry.status.send_replace(StatusKind::Closed.into());
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.close();
    }
}
