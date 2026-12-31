//! One connection to one executor process: the handshake, calls and their answers, and the end.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch};

use super::error::{EnvCode, ExecError};
use super::launch::Launch;
use super::launcher::Launcher;
use super::process::Processes;
use crate::codec::{CodecError, Message, MessageReader, encode_request};
use crate::protocol::{self, InitializeParams, InitializeResult, PROTOCOL, TargetInfo};

const INITIALIZE_ID: u64 = 0;

/// A live connection, shared by whoever holds a clone. Calls may come from any thread and any
/// runtime; the I/O stays on the registry's own thread.
#[derive(Clone)]
pub struct Connection(Arc<Inner>);

struct Inner {
    info: TargetInfo,
    epoch: u64,
    wire: Arc<Wire>,
}

type Answer = oneshot::Sender<Result<Value, ExecError>>;

/// What the connection's tasks and its callers share.
pub(super) struct Wire {
    /// The environment's id, for messages.
    id: String,
    next_id: AtomicU64,
    calls: Mutex<Calls>,
    pub(super) processes: Processes,
    /// Why the connection ended, once it did.
    ended: watch::Sender<Option<ExecError>>,
}

struct Calls {
    /// Dropped when the connection ends; the writer then closes the launcher's stdin.
    out: Option<mpsc::UnboundedSender<Vec<u8>>>,
    waiting: HashMap<u64, (&'static str, Answer)>,
}

impl Connection {
    /// Start the launcher and shake hands. Must run on the registry's runtime.
    pub(super) async fn open(id: &str, launch: &Launch, epoch: u64) -> Result<Self, ExecError> {
        let offline = |why: String| ExecError::env(EnvCode::Offline, format!("environment {id} is offline: {why}"));
        let (mut launcher, mut stdin, stdout) = Launcher::spawn(id, launch).map_err(offline)?;
        let mut reader = MessageReader::new(stdout);
        let shaken = tokio::time::timeout(launch.connect_timeout, handshake(&mut stdin, &mut reader)).await;
        let answer = match shaken {
            Ok(Ok(answer)) => answer,
            Ok(Err(HandshakeError::Ended)) => {
                let (code, why) = launcher.failure().await;
                return Err(match code {
                    Some(126 | 127) => {
                        let message = format!("environment {id} has no mare executor: {why}");
                        ExecError::env(EnvCode::ExecutorMissing, message)
                    }
                    _ => offline(why),
                });
            }
            Ok(Err(HandshakeError::Broken(why))) => return Err(offline(launcher.with_stderr(why))),
            Err(_) => {
                let waited = launch.connect_timeout.as_secs_f64();
                return Err(offline(launcher.with_stderr(format!("no answer from an executor within {waited} s"))));
            }
        };
        let info = check_answer(id, answer)?;

        let (out, lines) = mpsc::unbounded_channel();
        let wire = Arc::new(Wire {
            id: id.to_owned(),
            next_id: AtomicU64::new(INITIALIZE_ID + 1),
            calls: Mutex::new(Calls { out: Some(out), waiting: HashMap::new() }),
            processes: Processes::default(),
            ended: watch::Sender::new(None),
        });
        tokio::spawn(write_lines(stdin, lines));
        tokio::spawn(run(wire.clone(), reader, launcher));
        Ok(Self(Arc::new(Inner { info, epoch, wire })))
    }

    pub fn id(&self) -> &str {
        &self.0.wire.id
    }

    pub fn info(&self) -> &TargetInfo {
        &self.0.info
    }

    pub fn has_method(&self, method: &str) -> bool {
        self.0.info.methods.iter().any(|m| m == method)
    }

    pub(super) fn require_method(&self, method: &str) -> Result<(), ExecError> {
        if self.has_method(method) {
            return Ok(());
        }
        Err(ExecError::env(
            EnvCode::Unsupported,
            format!(
                "environment {} runs an older mare executor without {method}; upgrade mare on {}",
                self.0.wire.id, self.0.wire.id
            ),
        ))
    }

    /// Which executor process this is; see [`super::Handle::epoch`].
    pub fn epoch(&self) -> u64 {
        self.0.epoch
    }

    pub(super) fn wire(&self) -> &Arc<Wire> {
        &self.0.wire
    }

    /// Resolves with the reason when the connection ends.
    pub(super) async fn ended(&self) -> ExecError {
        let mut ended = self.0.wire.ended.subscribe();
        let end = ended.wait_for(Option::is_some).await.expect("the wire holds the sender");
        end.clone().expect("waited for it")
    }

    pub(super) fn is_live(&self) -> bool {
        self.0.wire.ended.borrow().is_none()
    }

    /// End the connection on purpose: the executor sees its stdin end and stops its processes.
    pub(super) fn close(&self) {
        let wire = &self.0.wire;
        wire.end(ExecError::env(EnvCode::Closed, format!("environment {} was closed", wire.id)));
    }

    /// Send a request and wait for its answer. Dropping the future stops waiting; the executor
    /// still carries the request out.
    pub(super) async fn call<R: DeserializeOwned>(
        &self,
        method: &'static str,
        params: impl Serialize,
    ) -> Result<R, ExecError> {
        let wire = &self.0.wire;
        let (answer, answered) = oneshot::channel();
        let id = wire.send(method, params, Some(answer))?;
        let _waiting = Waiting { wire, id };
        let value = answered.await.expect("the wire answers every waiting call when it ends")?;
        serde_json::from_value(value)
            .map_err(|e| ExecError::refused(format!("environment {} answered {method} unexpectedly: {e}", wire.id)))
    }
}

struct Waiting<'a> {
    wire: &'a Wire,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.wire.calls().waiting.remove(&self.id);
    }
}

impl Wire {
    fn calls(&self) -> MutexGuard<'_, Calls> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a request. Without `answer` nobody hears whether it worked.
    pub(super) fn send(
        &self,
        method: &'static str,
        params: impl Serialize,
        answer: Option<Answer>,
    ) -> Result<u64, ExecError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let line = encode_request(id, method, params)
            .ok_or_else(|| ExecError::refused(format!("the {method} request is too long to send")))?;
        let mut calls = self.calls();
        let Some(out) = &calls.out else {
            drop(calls);
            return Err(self.ended.borrow().clone().expect("the queue is dropped after the reason is set"));
        };
        // The writer is gone only when stdin broke, and then the reader is about to say why.
        let _ = out.send(line);
        if let Some(answer) = answer {
            calls.waiting.insert(id, (method, answer));
        }
        Ok(id)
    }

    fn answer(&self, id: u64, result: Result<Value, protocol::RpcError>) {
        // An id nobody waits for belongs to a call whose caller gave up.
        let waiting = self.calls().waiting.remove(&id);
        if let Some((_, waiting)) = waiting {
            let _ = waiting.send(result.map_err(ExecError::from));
        }
    }

    /// End the connection, for the first reason given.
    fn end(&self, why: ExecError) {
        let first = self.ended.send_if_modified(|end| {
            let first = end.is_none();
            if first {
                *end = Some(why.clone());
            }
            first
        });
        if !first {
            return;
        }
        let waiting = {
            let mut calls = self.calls();
            calls.out = None;
            std::mem::take(&mut calls.waiting)
        };
        for (method, waiting) in waiting.into_values() {
            let error = match &why {
                ExecError::Env { code: EnvCode::Lost, message } => ExecError::env(
                    EnvCode::Lost,
                    format!("{message}; {method} was in flight, so whether it took effect is unknown"),
                ),
                other => other.clone(),
            };
            let _ = waiting.send(Err(error));
        }
    }
}

enum HandshakeError {
    /// The launcher's output ended.
    Ended,
    Broken(String),
}

async fn handshake(stdin: &mut ChildStdin, reader: &mut MessageReader<ChildStdout>) -> Result<Value, HandshakeError> {
    let params = InitializeParams { client_version: env!("CARGO_PKG_VERSION").into(), protocol: PROTOCOL };
    let line = encode_request(INITIALIZE_ID, protocol::INITIALIZE, params).expect("a short message");
    // A launcher that already ended says why through its exit code, not through this error.
    let _ = stdin.write_all(&line).await;
    match reader.next().await {
        Ok(Some(Message::Response { id: INITIALIZE_ID, result: Ok(answer) })) => Ok(answer),
        Ok(Some(Message::Response { id: INITIALIZE_ID, result: Err(error) })) => {
            Err(HandshakeError::Broken(format!("the executor refused the handshake: {}", error.message)))
        }
        Ok(Some(_)) => Err(HandshakeError::Broken("the executor did not start with the handshake".into())),
        Ok(None) => Err(HandshakeError::Ended),
        Err(CodecError::NotProtocol(printed)) => Err(HandshakeError::Broken(format!(
            "it printed {printed:?} instead of the exec protocol (nothing else may write to the launcher's stdout)"
        ))),
        Err(e) => Err(HandshakeError::Broken(e.to_string())),
    }
}

fn check_answer(id: &str, answer: Value) -> Result<TargetInfo, ExecError> {
    // The major first: another one may not share the rest of the answer's shape.
    if let Some(theirs) = answer.get("protocol").and_then(Value::as_u64)
        && theirs != u64::from(PROTOCOL)
    {
        let version = answer.get("executor_version").and_then(Value::as_str).unwrap_or("of an unknown version");
        let ours = env!("CARGO_PKG_VERSION");
        return Err(ExecError::env(
            EnvCode::ExecutorVersion,
            format!(
                "environment {id} runs mare {version} with exec protocol {theirs}, and this is mare {ours} with \
                 exec protocol {PROTOCOL}: install the same version on both"
            ),
        ));
    }
    let answer: InitializeResult = serde_json::from_value(answer).map_err(|e| {
        ExecError::env(EnvCode::Offline, format!("environment {id} is offline: a malformed handshake answer: {e}"))
    })?;
    Ok(answer.info)
}

async fn write_lines(mut stdin: ChildStdin, mut lines: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(line) = lines.recv().await {
        if stdin.write_all(&line).await.is_err() {
            return;
        }
    }
}

/// Reads until the connection ends, then sees the launcher off.
async fn run(wire: Arc<Wire>, reader: MessageReader<ChildStdout>, launcher: Launcher) {
    let mut ended = wire.ended.subscribe();
    tokio::select! {
        why = read_messages(&wire, reader) => {
            let message = launcher.with_stderr(format!("the connection to environment {} was lost: {why}", wire.id));
            wire.end(ExecError::env(EnvCode::Lost, message));
        }
        _ = ended.wait_for(Option::is_some) => {}
    }
    // From here, after the last notification: this is every process's last event.
    let why = wire.ended.borrow().clone().expect("the connection ended");
    wire.processes.lose(&why);
    launcher.stop().await;
}

async fn read_messages(wire: &Wire, mut reader: MessageReader<ChildStdout>) -> String {
    loop {
        match reader.next().await {
            Ok(Some(Message::Response { id, result })) => wire.answer(id, result),
            Ok(Some(Message::Notification { method, params })) => {
                if let Err(e) = wire.processes.deliver(&method, params) {
                    return format!("a malformed {method} notification: {e}");
                }
            }
            Ok(Some(Message::Request { method, .. })) => return format!("the executor sent a request ({method})"),
            Ok(None) => return "the launcher closed its output".into(),
            Err(e) => return e.to_string(),
        }
    }
}
