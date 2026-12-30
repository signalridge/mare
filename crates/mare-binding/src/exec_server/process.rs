//! The exec server's commands: each the root of its own process group, its output streamed as it
//! comes, and its group ended with the connection.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use mare_exec::protocol::{self, ClosedNote, Empty, ExitedNote, OutputNote, RpcError, Signal, SignalParams};
use mare_exec::protocol::{StartParams, Stdin, Stream, WhichParams, WhichResult, code};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Semaphore;

use super::Outbound;
use crate::platform::{self, ProcessBackend};
use crate::proc::{RawProcess, spawn_confined};
use crate::trees::{Owner, TreeIdentity};

/// One `process/output` carries at most this much, and one process has at most this many of them
/// waiting to be written. With the queue full its pipes are left unread, so a command that
/// writes faster than the connection carries is slowed down by its own full pipe.
const OUTPUT_CHUNK_BYTES: usize = 64 * 1024;
const OUTPUT_QUEUE: usize = 16;
/// How often a finished command's group is checked for what it left running.
const LEFTOVER_POLL: Duration = Duration::from_secs(1);

type Running = Arc<Mutex<HashMap<String, TreeIdentity>>>;

pub(super) struct Processes {
    out: Outbound,
    /// Every group that may still have members, by the client's id for it.
    running: Running,
    owner: Owner,
}

fn lock(running: &Running) -> MutexGuard<'_, HashMap<String, TreeIdentity>> {
    running.lock().unwrap_or_else(|e| e.into_inner())
}

impl Processes {
    pub(super) fn new(out: Outbound) -> Self {
        Self { out, running: Running::default(), owner: Owner::default() }
    }

    /// Start a command and answer request `request`; its events follow the answer.
    pub(super) fn start(&self, request: u64, params: StartParams) {
        match self.spawn(&params) {
            Ok(process) => {
                self.out.respond(request, Ok(Empty {}), None);
                let StartParams { id, .. } = params;
                tokio::spawn(follow(id, process, self.out.clone(), self.running.clone()));
            }
            Err(error) => self.out.respond::<()>(request, Err(error), None),
        }
    }

    fn spawn(&self, params: &StartParams) -> Result<RawProcess, RpcError> {
        let invalid = |why: &str| Err(RpcError::new(code::INVALID_PARAMS, why));
        let StartParams { id, argv, cwd, env, stdin, tty } = params;
        let Some((program, args)) = argv.split_first() else {
            return invalid("argv is empty");
        };
        if *stdin != Stdin::Null || *tty {
            return invalid("this executor starts commands without stdin and without a terminal only");
        }
        if !Path::new(cwd).is_absolute() {
            return invalid("cwd must be absolute");
        }
        let mut running = lock(&self.running);
        if running.contains_key(id) {
            return invalid("the process id is in use");
        }
        // The spawn itself would blame the program.
        if !Path::new(cwd).is_dir() {
            return Err(RpcError::new(code::FAILED, format!("working directory {cwd} does not exist")));
        }
        let env: Vec<_> = env.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
        let process = spawn_confined(program, args, cwd, &env, false, None, Some(self.owner.clone()), None).map_err(
            |e| match e {
                mlua::Error::RuntimeError(message) => RpcError::new(code::FAILED, message),
                e => RpcError::new(code::FAILED, e.to_string()),
            },
        )?;
        if let Some(tree) = process.tree.identity() {
            running.insert(id.clone(), tree.clone());
        }
        Ok(process)
    }

    /// Signal a group. One that is already gone needs no signal, so that is a success too.
    pub(super) fn signal(&self, params: &SignalParams) -> Empty {
        let tree = lock(&self.running).get(&params.id).cloned();
        if let Some(tree) = tree {
            tree.signal_tree(match params.signal {
                Signal::Interrupt => platform::Signal::Int,
                Signal::Terminate => platform::Signal::Term,
                Signal::Kill => platform::Signal::Kill,
            });
        }
        Empty {}
    }

    /// End every group, politely first.
    pub(super) async fn end_all(&self) {
        self.owner.end_all_graceful().await;
    }
}

/// Report a command's output and end, and keep its group known until it is empty.
async fn follow(id: String, mut process: RawProcess, out: Outbound, running: Running) {
    let queue = Arc::new(Semaphore::new(OUTPUT_QUEUE));
    let seq = AtomicU64::new(0);
    let (stdout, stderr) = (process.stdout.take(), process.stderr.take());
    let exit = async {
        let status = process.child.wait().await.ok();
        let code = status.and_then(|status| status.code());
        let signal = status.and_then(|status| <platform::Process as ProcessBackend>::exit_signal(&status));
        out.notify(protocol::PROCESS_EXITED, ExitedNote { id: id.clone(), code, signal }, None);
    };
    tokio::join!(
        exit,
        pump(&id, Stream::Stdout, stdout, &queue, &seq, &out),
        pump(&id, Stream::Stderr, stderr, &queue, &seq, &out),
    );
    out.notify(protocol::PROCESS_CLOSED, ClosedNote { id: id.clone() }, None);
    while process.tree.is_alive() {
        tokio::time::sleep(LEFTOVER_POLL).await;
    }
    lock(&running).remove(&id);
}

async fn pump(
    id: &str,
    stream: Stream,
    pipe: Option<impl AsyncRead + Unpin>,
    queue: &Arc<Semaphore>,
    seq: &AtomicU64,
    out: &Outbound,
) {
    let Some(mut pipe) = pipe else { return };
    let mut chunk = vec![0; OUTPUT_CHUNK_BYTES];
    loop {
        let slot = queue.clone().acquire_owned().await.expect("the semaphore is never closed");
        let data = match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => chunk[..read].to_vec(),
        };
        let note = OutputNote { id: id.into(), seq: seq.fetch_add(1, Ordering::Relaxed), stream, data };
        out.notify(protocol::PROCESS_OUTPUT, note, Some(slot));
    }
}

pub(super) fn which(params: WhichParams) -> Result<WhichResult, RpcError> {
    let path = crate::proc::which_path(&params.name, std::env::var_os("PATH"), Path::new("."));
    Ok(WhichResult { path })
}
