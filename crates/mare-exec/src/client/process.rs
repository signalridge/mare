//! Commands on the target.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;

use super::conn::{Connection, Wire};
use super::error::ExecError;
use crate::protocol::{self, ClosedNote, Empty, ExitedNote, OutputNote, Signal, SignalParams, StartParams};
use crate::protocol::{Stdin, Stream};

#[derive(Clone, Debug)]
pub struct ProcessSpec {
    pub argv: Vec<String>,
    pub cwd: String,
    /// Added to the environment the executor gives its commands.
    pub env: BTreeMap<String, String>,
}

#[derive(Debug)]
pub enum ProcessEvent {
    Output {
        stream: Stream,
        data: Vec<u8>,
    },
    /// `code` is absent when `signal` ended the process.
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// The process exited and its output ended. The last event.
    Closed,
    /// The connection ended first. The last event; how the process ended is unknown.
    Lost(ExecError),
}

type Sink = Box<dyn FnMut(ProcessEvent) + Send>;

struct Watched {
    sink: Mutex<Sink>,
    exited: AtomicBool,
}

impl Watched {
    fn tell(&self, event: ProcessEvent) {
        (self.sink.lock().unwrap_or_else(|e| e.into_inner()))(event);
    }
}

/// The processes of one connection whose events somebody wants.
#[derive(Default)]
pub(super) struct Processes {
    next_id: AtomicU64,
    watched: Mutex<HashMap<String, Arc<Watched>>>,
}

impl Processes {
    fn watched(&self) -> MutexGuard<'_, HashMap<String, Arc<Watched>>> {
        self.watched.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn deliver(&self, method: &str, params: Value) -> serde_json::Result<()> {
        match method {
            protocol::PROCESS_OUTPUT => {
                let OutputNote { id, stream, data, .. } = serde_json::from_value(params)?;
                let watched = self.watched().get(&id).cloned();
                if let Some(watched) = watched {
                    watched.tell(ProcessEvent::Output { stream, data });
                }
            }
            protocol::PROCESS_EXITED => {
                let ExitedNote { id, code, signal } = serde_json::from_value(params)?;
                let watched = self.watched().get(&id).cloned();
                if let Some(watched) = watched {
                    watched.exited.store(true, Ordering::Relaxed);
                    watched.tell(ProcessEvent::Exited { code, signal });
                }
            }
            protocol::PROCESS_CLOSED => {
                let ClosedNote { id } = serde_json::from_value(params)?;
                let watched = self.watched().remove(&id);
                if let Some(watched) = watched {
                    watched.tell(ProcessEvent::Closed);
                }
            }
            // From a newer executor.
            _ => tracing::debug!("ignored the notification {method}"),
        }
        Ok(())
    }

    pub(super) fn lose(&self, why: &ExecError) {
        let watched = std::mem::take(&mut *self.watched());
        for watched in watched.into_values() {
            watched.tell(ProcessEvent::Lost(why.clone()));
        }
    }
}

/// A command started on the target. Dropped before the command exited, it kills the command's
/// whole group; dropped after, it leaves what the command put in the background alone.
pub struct RemoteProcess {
    connection: Connection,
    id: String,
    watched: Arc<Watched>,
}

impl Connection {
    /// Start a command with its stdin closed. `sink` gets its events in order, on the thread
    /// that reads the connection: it must take each one without waiting, because every other
    /// answer on this connection comes after it.
    pub async fn start(
        &self,
        spec: ProcessSpec,
        sink: impl FnMut(ProcessEvent) + Send + 'static,
    ) -> Result<RemoteProcess, ExecError> {
        let processes = &self.wire().processes;
        let id = format!("p{}", processes.next_id.fetch_add(1, Ordering::Relaxed));
        let watched = Arc::new(Watched { sink: Mutex::new(Box::new(sink)), exited: AtomicBool::new(false) });
        processes.watched().insert(id.clone(), watched.clone());
        // Owned before the request goes out: a caller that gives up on the answer ends the
        // process it may have started.
        let process = RemoteProcess { connection: self.clone(), id: id.clone(), watched };
        let ProcessSpec { argv, cwd, env } = spec;
        let params = StartParams { id, argv, cwd, env, stdin: Stdin::Null, tty: false };
        let _: Empty = self.call(protocol::PROCESS_START, params).await?;
        Ok(process)
    }

    /// The path of the program `name` on the target's `PATH`.
    pub async fn which(&self, name: &str) -> Result<Option<String>, ExecError> {
        let params = protocol::WhichParams { name: name.into() };
        let found: protocol::WhichResult = self.call(protocol::PROC_WHICH, params).await?;
        Ok(found.path)
    }
}

impl RemoteProcess {
    /// Signal the process and everything in its group, whether or not the process itself is
    /// still there.
    pub async fn signal(&self, signal: Signal) -> Result<(), ExecError> {
        let params = SignalParams { id: self.id.clone(), signal };
        let _: Empty = self.connection.call(protocol::PROCESS_SIGNAL, params).await?;
        Ok(())
    }
}

impl Drop for RemoteProcess {
    fn drop(&mut self) {
        let wire: &Wire = self.connection.wire();
        wire.processes.watched().remove(&self.id);
        if !self.watched.exited.load(Ordering::Relaxed) {
            let params = SignalParams { id: self.id.clone(), signal: Signal::Kill };
            // Fails only when the connection ended, which ended the process too.
            let _ = wire.send(protocol::PROCESS_SIGNAL, params, None);
        }
    }
}
