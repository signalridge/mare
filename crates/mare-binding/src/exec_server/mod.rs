//! `mare exec-server`: carries out another mare's file and command requests on this machine.
//!
//! It speaks the exec protocol ([`mare_exec::protocol`]) on its stdio and runs without a Lua
//! state: no configuration, plugins, credentials or sessions are loaded. The operations are the
//! same code `mare.fs` and `mare.proc` run, so an answer from here reads like a local one.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mare_exec::codec::{CodecError, Message, MessageReader, encode_notification, encode_response};
use mare_exec::protocol::{self, InitializeParams, InitializeResult, PROTOCOL, PathClass, RpcError, ShellInfo};
use mare_exec::protocol::{TargetInfo, code};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};

mod fs;
mod process;

use fs::TempFiles;
use process::Processes;

/// File requests carried out at once; the rest wait their turn. A request keeps its place until
/// its answer is written, so a slow reader cannot make answers pile up here.
const FILE_SLOTS: usize = 16;
const SHUTDOWN_FILE_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
struct InFlightFiles {
    count: Arc<AtomicUsize>,
    idle: Arc<Notify>,
}

impl InFlightFiles {
    fn track(&self) -> InFlightGuard {
        self.count.fetch_add(1, Ordering::AcqRel);
        InFlightGuard(self.clone())
    }

    async fn wait_idle(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, async {
            loop {
                let notified = self.idle.notified();
                if self.count.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }
}

struct InFlightGuard(InFlightFiles);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// Serve one client until `input` ends, `output` breaks, the client breaks the protocol (the
/// error) or `stop` resolves. Every process the client started is gone when this returns.
pub async fn serve(
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin + Send + 'static,
    stop: impl Future<Output = ()>,
) -> Result<(), CodecError> {
    crate::pgroups::spawn_stale_sweep();
    let (queue, lines) = mpsc::unbounded_channel();
    let out = Outbound(queue);
    let temps = TempFiles::default();
    let in_flight = InFlightFiles::default();
    let mut server = Server {
        processes: Processes::new(out.clone()),
        temps: temps.clone(),
        in_flight: in_flight.clone(),
        out,
        file_slots: Arc::new(Semaphore::new(FILE_SLOTS)),
        initialized: false,
    };
    let served = tokio::select! {
        served = server.read_requests(MessageReader::new(input)) => served,
        _ = tokio::spawn(write_lines(output, lines)) => Ok(()),
        () = stop => Ok(()),
    };
    server.processes.end_all().await;
    in_flight.wait_idle(SHUTDOWN_FILE_WAIT).await;
    temps.cleanup_all();
    served
}

type Line = (Vec<u8>, Option<OwnedSemaphorePermit>);

/// The way to the client. The queue itself has no limit; what fills it does: a line holds the
/// slot it was made under until it is written.
#[derive(Clone)]
struct Outbound(mpsc::UnboundedSender<Line>);

impl Outbound {
    fn respond<T: Serialize>(&self, id: u64, result: Result<T, RpcError>, slot: Option<OwnedSemaphorePermit>) {
        let line = encode_response(id, result.as_ref()).unwrap_or_else(|| {
            let error = RpcError::fs("too_large", "the answer is larger than one message may be (too_large)");
            encode_response::<T>(id, Err(&error)).expect("a short message")
        });
        self.send(line, slot);
    }

    fn notify<T: Serialize>(&self, method: &str, params: T, slot: Option<OwnedSemaphorePermit>) {
        self.send(encode_notification(method, params).expect("notifications are far below the limit"), slot);
    }

    fn send(&self, line: Vec<u8>, slot: Option<OwnedSemaphorePermit>) {
        // Fails only when the writer stopped, which stops the server.
        let _ = self.0.send((line, slot));
    }
}

async fn write_lines(mut output: impl AsyncWrite + Unpin, mut lines: mpsc::UnboundedReceiver<Line>) {
    while let Some((line, _slot)) = lines.recv().await {
        if output.write_all(&line).await.is_err() || output.flush().await.is_err() {
            return;
        }
    }
}

struct Server {
    out: Outbound,
    processes: Processes,
    temps: TempFiles,
    in_flight: InFlightFiles,
    file_slots: Arc<Semaphore>,
    initialized: bool,
}

impl Server {
    async fn read_requests(&mut self, mut reader: MessageReader<impl AsyncRead + Unpin>) -> Result<(), CodecError> {
        while let Some(message) = reader.next().await? {
            if let Message::Request { id, method, params } = message {
                self.request(id, &method, params);
            }
        }
        Ok(())
    }

    fn request(&mut self, id: u64, method: &str, params: Value) {
        if self.initialized != (method != protocol::INITIALIZE) {
            let why = if self.initialized { "initialize was already called" } else { "initialize has not been called" };
            return self.out.respond::<()>(id, Err(RpcError::new(code::INVALID_REQUEST, why)), None);
        }
        match method {
            protocol::INITIALIZE => {
                let result = parse::<InitializeParams>(params).map(|_| initialize());
                self.initialized = result.is_ok();
                self.out.respond(id, result, None);
            }
            protocol::FS_STAT => self.file(id, params, fs::stat),
            protocol::FS_LIST => self.file(id, params, fs::list),
            protocol::FS_READ => self.file(id, params, fs::read),
            protocol::FS_READ_WINDOW => self.file(id, params, fs::read_window),
            protocol::FS_SNIFF => self.file(id, params, fs::sniff),
            protocol::FS_REALPATH => self.file(id, params, fs::realpath),
            protocol::FS_WRITE => {
                let temps = self.temps.clone();
                self.file_with(id, params, move |p| fs::write(p, &temps))
            }
            protocol::FS_MKDIR => self.file(id, params, fs::mkdir),
            protocol::FS_REMOVE => {
                let temps = self.temps.clone();
                self.file_with(id, params, move |p| fs::remove(p, &temps))
            }
            protocol::FS_RENAME => {
                let temps = self.temps.clone();
                self.file_with(id, params, move |p| fs::rename(p, &temps))
            }
            protocol::PROC_WHICH => self.file(id, params, process::which),
            // Carried out here, one after the other: a signal must find the process started just
            // before it, and must not wait behind slow file requests.
            protocol::PROCESS_START => match parse(params) {
                Ok(params) => self.processes.start(id, params),
                Err(error) => self.out.respond::<()>(id, Err(error), None),
            },
            protocol::PROCESS_SIGNAL => {
                let result = parse(params).map(|params| self.processes.signal(&params));
                self.out.respond(id, result, None);
            }
            _ => {
                let error = RpcError::new(code::METHOD_NOT_FOUND, format!("this executor has no method {method}"));
                self.out.respond::<()>(id, Err(error), None);
            }
        }
    }

    fn file<P, R>(&self, id: u64, params: Value, run: fn(P) -> Result<R, RpcError>)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + Send + 'static,
    {
        self.file_with(id, params, run);
    }

    fn file_with<P, R, F>(&self, id: u64, params: Value, run: F)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + Send + 'static,
        F: FnOnce(P) -> Result<R, RpcError> + Send + 'static,
    {
        let params = match parse::<P>(params) {
            Ok(params) => params,
            Err(error) => return self.out.respond::<()>(id, Err(error), None),
        };
        let (out, slots, in_flight) = (self.out.clone(), self.file_slots.clone(), self.in_flight.clone());
        let active = in_flight.track();
        tokio::spawn(async move {
            let slot = slots.acquire_owned().await.expect("the semaphore is never closed");
            let result = tokio::task::spawn_blocking(move || {
                let _active = active;
                run(params)
            })
            .await
            .unwrap_or_else(|e| Err(RpcError::new(code::FAILED, e.to_string())));
            out.respond(id, result, Some(slot));
        });
    }
}

fn parse<P: DeserializeOwned>(params: Value) -> Result<P, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))
}

/// Build [`TargetInfo`] describing this machine.
pub(crate) fn local_target_info() -> TargetInfo {
    let version = env!("CARGO_PKG_VERSION");
    let text = |path: std::path::PathBuf| path.to_string_lossy().into_owned();
    let shell = crate::shell::find_shell(None, &crate::shell::Env::system()).ok();
    TargetInfo {
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        home: dirs::home_dir().map(text).unwrap_or_default(),
        tmp_dir: text(std::env::temp_dir()),
        path_class: if cfg!(windows) { PathClass::Windows } else { PathClass::Posix },
        shell: shell.map(|shell| ShellInfo { path: shell.path, kind: shell.kind.into() }),
        executor_version: version.into(),
        protocol: PROTOCOL,
        methods: protocol::METHODS.map(String::from).to_vec(),
        sandbox: serde_json::to_value(crate::ossandbox::Capabilities::probe(None)).expect("plain data"),
    }
}

/// The client compares the protocol versions: only it knows how to tell its user.
fn initialize() -> InitializeResult {
    let version = env!("CARGO_PKG_VERSION");
    InitializeResult { executor_version: version.into(), protocol: PROTOCOL, info: local_target_info() }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[tokio::test]
    async fn wait_idle_waits_for_in_flight_guard_and_times_out() {
        let flight = InFlightFiles::default();
        let guard = flight.track();
        let flight2 = flight.clone();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(guard);
        });
        let start = std::time::Instant::now();
        flight2.wait_idle(Duration::from_secs(2)).await;
        assert!(start.elapsed() >= Duration::from_millis(30));
        releaser.await.unwrap();

        let _stuck = flight.track();
        let start2 = std::time::Instant::now();
        flight.wait_idle(Duration::from_millis(50)).await;
        assert!(start2.elapsed() >= Duration::from_millis(40));
    }
}
