//! The server's side of the protocol, spoken by hand.

use std::time::Duration;

use serde_json::json;
use tokio::io::{DuplexStream, ReadHalf, WriteHalf, split};
#[cfg(unix)]
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::*;

const WAIT: Duration = Duration::from_secs(60);

struct Client {
    reader: MessageReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    #[cfg(unix)]
    stop: oneshot::Sender<()>,
    served: JoinHandle<Result<(), CodecError>>,
}

impl Client {
    /// Not yet initialized.
    fn connect() -> Self {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (input, output) = split(theirs);
        #[cfg(unix)]
        let (stop, stopped) = oneshot::channel::<()>();
        #[cfg(unix)]
        let done = async {
            if stopped.await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(not(unix))]
        let done = std::future::pending::<()>();
        let served = tokio::spawn(serve(input, output, done));
        let (reader, writer) = split(ours);
        Self {
            reader: MessageReader::new(reader),
            writer,
            #[cfg(unix)]
            stop,
            served,
        }
    }

    async fn initialized() -> Self {
        let mut client = Self::connect();
        client.send(0, "initialize", json!({ "client_version": "1.0.0", "protocol": 1 })).await;
        client.answer(0).await.unwrap();
        client
    }

    async fn send(&mut self, id: u64, method: &str, params: Value) {
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.writer.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Message {
        tokio::time::timeout(WAIT, self.reader.next()).await.expect("nothing came").unwrap().expect("the server ended")
    }

    /// The next message, which must answer request `id`.
    async fn answer(&mut self, id: u64) -> Result<Value, RpcError> {
        match self.next().await {
            Message::Response { id: answered, result } if answered == id => result,
            other => panic!("expected the answer to {id}: {other:?}"),
        }
    }
}

// The refusal matters most for a restriction this version does not know: `sandbox` ignored would
// be a command run unconfined.
#[tokio::test]
async fn a_request_with_something_unknown_in_it_is_refused() {
    let mut client = Client::initialized().await;
    let marker = tempfile::tempdir().unwrap();
    let start = |extra: Value| {
        let mut params = json!({ "id": "p", "argv": ["touch", "ran"], "cwd": marker.path() });
        params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        params
    };
    for extra in [json!({ "sandbox": { "level": "read-only" } }), json!({ "tty": true }), json!({ "stdin": "pipe" })] {
        client.send(1, "process/start", start(extra.clone())).await;
        assert_eq!(client.answer(1).await.unwrap_err().code, code::INVALID_PARAMS, "{extra}");
    }
    client.send(2, "fs/stat", json!({ "path": "/", "sandbox": {} })).await;
    assert_eq!(client.answer(2).await.unwrap_err().code, code::INVALID_PARAMS);
    client.send(3, "fs/stat", json!({ "path": "relative" })).await;
    assert_eq!(client.answer(3).await.unwrap_err().code, code::INVALID_PARAMS);
    client.send(4, "fs/write", json!({})).await;
    assert_eq!(client.answer(4).await.unwrap_err().code, code::METHOD_NOT_FOUND);
    assert_eq!(std::fs::read_dir(marker.path()).unwrap().count(), 0);
}

// codex codex-rs/exec-server/tests/initialize.rs
#[tokio::test]
async fn nothing_is_served_before_the_handshake() {
    let mut client = Client::connect();
    client.send(1, "fs/stat", json!({ "path": "/" })).await;
    assert_eq!(client.answer(1).await.unwrap_err().code, code::INVALID_REQUEST);
    client.writer.write_all(b"garbage\n").await.unwrap();
    assert!(matches!(client.served.await.unwrap(), Err(CodecError::NotProtocol(_))));
}

// kimi-code packages/agent-core-v2/test/remote/process.test.ts:376
#[cfg(unix)]
#[tokio::test]
async fn output_nobody_reads_holds_the_command_back() {
    use mare_exec::protocol::{ClosedNote, ExitedNote, OutputNote};
    const BLOCK: usize = 64 * 1024;
    const BLOCKS: usize = 128;
    // The server's queue, its writer, the connection and the command's pipe hold about 20.
    const HELD: usize = 40;
    let mut client = Client::initialized().await;
    let dir = tempfile::tempdir().unwrap();
    let script =
        format!("i=0; while [ $i -lt {BLOCKS} ]; do head -c {BLOCK} /dev/zero; printf . >> progress; i=$((i+1)); done");
    client.send(1, "process/start", json!({ "id": "p", "argv": ["sh", "-c", script], "cwd": dir.path() })).await;
    client.answer(1).await.unwrap();
    // Until the command stands still, however slow the machine is.
    let progress = || std::fs::metadata(dir.path().join("progress")).map_or(0, |file| file.len() as usize);
    let mut before = None;
    while before != Some(progress()) || before == Some(0) {
        before = Some(progress());
        assert!(before < Some(HELD), "the server took in {before:?} blocks nobody read");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    let (mut read, mut seen) = (0, 0);
    loop {
        let Message::Notification { method, params } = client.next().await else { panic!("expected a notification") };
        match method.as_str() {
            "process/output" => {
                let OutputNote { seq, data, .. } = serde_json::from_value(params).unwrap();
                assert_eq!(seq, seen);
                seen += 1;
                read += data.len();
            }
            "process/exited" => {
                let ExitedNote { code, .. } = serde_json::from_value(params).unwrap();
                assert_eq!(code, Some(0));
            }
            "process/closed" => {
                let ClosedNote { id } = serde_json::from_value(params).unwrap();
                assert_eq!(id, "p");
                break;
            }
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!(read, BLOCK * BLOCKS);
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_the_server_ends_its_processes_first() {
    use mare_exec::protocol::ExitedNote;
    let mut client = Client::initialized().await;
    client.send(1, "process/start", json!({ "id": "p", "argv": ["sleep", "300"], "cwd": "/" })).await;
    client.answer(1).await.unwrap();
    client.send(2, "process/start", json!({ "id": "p", "argv": ["sleep", "300"], "cwd": "/" })).await;
    assert_eq!(client.answer(2).await.unwrap_err().code, code::INVALID_PARAMS, "an id in use is refused");
    client.stop.send(()).unwrap();
    client.served.await.unwrap().unwrap();
    let mut exited = None;
    while let Ok(Some(message)) = client.reader.next().await {
        if let Message::Notification { method, params } = message
            && method == "process/exited"
        {
            exited = Some(serde_json::from_value::<ExitedNote>(params).unwrap());
        }
    }
    assert_eq!(exited.expect("the process still runs").signal, Some(libc::SIGTERM));
}
