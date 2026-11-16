use super::*;

// The backpressure regression runs alone under nextest. Track live bytes rather than RSS so
// repeated canceled submissions reveal retained SDK allocations without depending on the OS.
struct CountingAllocator;
static LIVE_BYTES: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { std::alloc::System.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        let next = unsafe { std::alloc::System.realloc(ptr, layout, size) };
        if !next.is_null() {
            LIVE_BYTES.fetch_add(size as isize - layout.size() as isize, Ordering::Relaxed);
        }
        next
    }
}

fn progress_test_client() -> (
    Arc<Inner>,
    Service,
    tokio::io::DuplexStream,
    tokio::io::BufReader<tokio::io::DuplexStream>,
    mpsc::UnboundedReceiver<ProgressToken>,
) {
    use rmcp::service::serve_directly_with_ct;
    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (remote_write, client_read) = tokio::io::duplex(65536);
    let (client_write, remote_read) = tokio::io::duplex(65536);
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    let mut handler = inner.handler();
    handler.progress_seen = Some(seen_tx);
    let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
        handler.progress_tracker.clone(),
    );
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(handler, tracked, None, CancellationToken::new());
    (inner, service, remote_write, tokio::io::BufReader::new(remote_read), seen_rx)
}

async fn start_progress_test_call(
    inner: &Arc<Inner>,
    service: &Service,
    reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
) -> (tokio::task::JoinHandle<Result<serde_json::Value, String>>, serde_json::Value) {
    use tokio::io::AsyncBufReadExt;
    let peer = service.peer().clone();
    let sender = inner.clone();
    let task = tokio::spawn(async move {
        call_tool(peer, "echo".into(), serde_json::Map::new(), Duration::from_millis(100), &sender, Some(0)).await
    });
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let request = serde_json::from_str(&line).unwrap();
    (task, request)
}

async fn send_test_progress(
    writer: &mut tokio::io::DuplexStream,
    seen: &mut mpsc::UnboundedReceiver<ProgressToken>,
    token: serde_json::Value,
) {
    use tokio::io::AsyncWriteExt;
    let event = serde_json::json!({ "jsonrpc":"2.0", "method":"notifications/progress", "params":{"progressToken":token,"progress":1} });
    writer.write_all(format!("{event}\n").as_bytes()).await.unwrap();
    seen.recv().await.unwrap();
    tokio::task::yield_now().await;
}

#[tokio::test(start_paused = true)]
async fn matching_progress_resets_only_its_call_idle_timeout() {
    use tokio::io::AsyncWriteExt;
    let (inner, service, mut writer, mut reader, mut seen) = progress_test_client();
    let (task, request) = start_progress_test_call(&inner, &service, &mut reader).await;
    tokio::time::advance(Duration::from_millis(60)).await;
    send_test_progress(&mut writer, &mut seen, request["params"]["_meta"]["progressToken"].clone()).await;
    tokio::time::advance(Duration::from_millis(60)).await;
    assert!(!task.is_finished(), "matching progress did not extend the idle deadline");
    let response =
        serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"ok"}]}});
    writer.write_all(format!("{response}\n").as_bytes()).await.unwrap();
    assert!(task.await.unwrap().is_ok());
    assert_eq!(inner.progress.receiver_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn human_callback_pauses_idle_and_total_then_restores_remaining_budget() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (inner, service, mut writer, mut reader, _seen) = progress_test_client();
    let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
    tokio::time::advance(Duration::from_millis(40)).await;
    let request = serde_json::json!({"jsonrpc":"2.0", "id":900, "method":"elicitation/create",
        "params":{"mode":"form", "message":"name", "requestedSchema":{"type":"object","properties":{}}}});
    writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    let id = match inner.rx.lock().await.recv().await.unwrap() {
        Event::Elicit { id, .. } => id,
        other => panic!("unexpected event: {other:?}"),
    };
    // Longer than both the 100ms idle and 1000ms total budgets.
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(!task.is_finished());
    inner.pending.lock().unwrap().remove(&id).unwrap().send(serde_json::json!({"action":"cancel"})).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(answer["result"]["action"], "cancel");
    tokio::time::advance(Duration::from_millis(59)).await;
    tokio::task::yield_now().await;
    assert!(!task.is_finished(), "remaining idle budget was lost");
    tokio::time::advance(Duration::from_millis(2)).await;
    assert!(task.await.unwrap().unwrap_err().contains("timed out after 100ms"));
    assert_eq!(inner.progress.receiver_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn cancelled_elicitation_context_clears_pending_and_resumes_active_time() {
    use tokio::io::AsyncWriteExt;
    let (inner, service, mut writer, mut reader, _seen) = progress_test_client();
    let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
    let request = serde_json::json!({"jsonrpc":"2.0", "id":900, "method":"elicitation/create",
        "params":{"mode":"form", "message":"name", "requestedSchema":{"type":"object","properties":{}}}});
    writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    let (id, cancel) = match inner.rx.lock().await.recv().await.unwrap() {
        Event::Elicit { id, cancel, .. } => (id, cancel),
        other => panic!("unexpected event: {other:?}"),
    };
    assert!(inner.pending.lock().unwrap().contains_key(&id));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(!task.is_finished());
    let notification =
        serde_json::json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":900}});
    writer.write_all(format!("{notification}\n").as_bytes()).await.unwrap();
    // rmcp suppresses a response for a cancelled incoming request. Its token still
    // closes the callback and releases the clock rather than waiting for an answer.
    let resumed_at = tokio::time::Instant::now();
    cancel.cancelled().await;
    tokio::time::advance(Duration::from_millis(101)).await;
    assert!(task.await.unwrap().unwrap_err().contains("timed out after 100ms"));
    assert!(resumed_at.elapsed() < Duration::from_secs(1), "cancelled request retained the paused clock");
    assert!(inner.pending.lock().unwrap().is_empty(), "cancelled context retained its answer sender");
}

#[tokio::test(start_paused = true)]
async fn unrelated_progress_does_not_extend_idle_timeout() {
    use tokio::io::AsyncBufReadExt;
    let (inner, service, mut writer, mut reader, mut seen) = progress_test_client();
    let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
    tokio::time::advance(Duration::from_millis(60)).await;
    send_test_progress(&mut writer, &mut seen, serde_json::json!("unrelated")).await;
    tokio::time::advance(Duration::from_millis(41)).await;
    assert!(task.await.unwrap().unwrap_err().contains("timed out"));
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let cancel: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(inner.progress.receiver_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn continuous_progress_cannot_extend_total_timeout() {
    let (inner, service, mut writer, mut reader, mut seen) = progress_test_client();
    let (task, request) = start_progress_test_call(&inner, &service, &mut reader).await;
    let token = request["params"]["_meta"]["progressToken"].clone();
    for _ in 0..11 {
        tokio::time::advance(Duration::from_millis(90)).await;
        send_test_progress(&mut writer, &mut seen, token.clone()).await;
    }
    tokio::time::advance(Duration::from_millis(11)).await;
    assert!(task.await.unwrap().unwrap_err().contains("total timeout"));
    assert_eq!(inner.progress.receiver_count(), 0);
}

#[tokio::test]
async fn canceled_tool_call_releases_progress_receiver_and_notifies_server() {
    use tokio::io::AsyncBufReadExt;
    let (inner, service, _writer, mut reader, _seen) = progress_test_client();
    let (task, _request) = start_progress_test_call(&inner, &service, &mut reader).await;
    assert_eq!(inner.progress.receiver_count(), 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let cancel: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(inner.progress.receiver_count(), 0);
}

#[tokio::test]
async fn progress_overrun_fails_and_releases_receiver() {
    use tokio::io::AsyncBufReadExt;
    let (inner, service, _writer, mut reader, _seen) = progress_test_client();
    let peer = service.peer().clone();
    let sender = inner.clone();
    let (checked_tx, checked_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        call_tool_with_before_submit(
            peer,
            "echo".into(),
            serde_json::Map::new(),
            Duration::from_secs(3),
            &sender,
            Some(0),
            None,
            async move {
                let _ = checked_tx.send(());
                let _ = release_rx.await;
            },
        )
        .await
    });
    checked_rx.await.unwrap();
    for n in 0..=PROGRESS_CAPACITY {
        let _ = inner.progress.send(ProgressUpdate {
            token: ProgressToken(rmcp::model::NumberOrString::Number(n as i64)),
            progress: n as f64,
            total: None,
            message: None,
        });
    }
    release_tx.send(()).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(task.await.unwrap().unwrap_err().contains("overrun"));
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let cancel: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(inner.progress.receiver_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canceled_backpressured_submissions_do_not_accumulate_progress_watchers() {
    // Isolate allocation accounting even when `cargo test` runs other tests concurrently.
    const CHILD: &str = "MARE_TEST_MCP_BACKPRESSURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp::conn::tests::canceled_backpressured_submissions_do_not_accumulate_progress_watchers",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage, serve_directly_with_ct};
    use rmcp::transport::Transport;
    use std::sync::{Condvar, Mutex as ThreadMutex};
    struct FrozenTransport {
        entered: Option<oneshot::Sender<()>>,
        latch: Arc<(ThreadMutex<bool>, Condvar)>,
    }
    impl Transport<RoleClient> for FrozenTransport {
        type Error = std::io::Error;
        fn send(
            &mut self,
            _: TxJsonRpcMessage<RoleClient>,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
            std::future::ready(Ok(()))
        }
        async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            let (lock, cond) = &*self.latch;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cond.wait(released).unwrap();
            }
            None
        }
        async fn close(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }
    struct Release(Arc<(ThreadMutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            let (lock, cond) = &*self.0;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
    }
    let latch = Arc::new((ThreadMutex::new(false), Condvar::new()));
    let _release = Release(latch.clone());
    let (entered_tx, entered_rx) = oneshot::channel();
    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
        inner.handler(),
        FrozenTransport { entered: Some(entered_tx), latch },
        None,
        CancellationToken::new(),
    );
    entered_rx.await.unwrap();
    let peer = service.peer().clone();
    // rmcp's Peer channel holds 1024 messages; its service loop is paused in receive.
    for _ in 0..1024 {
        let params = CallToolRequestParams::new("filler").with_arguments(serde_json::Map::new());
        peer.send_request_with_option(
            ClientRequest::CallToolRequest(CallToolRequest::new(params)),
            PeerRequestOptions::no_options(),
        )
        .await
        .unwrap();
    }
    let before = LIVE_BYTES.load(Ordering::SeqCst);
    for _ in 0..4000 {
        let pending = tokio::task::unconstrained(call_tool(
            peer.clone(),
            "echo".into(),
            serde_json::Map::new(),
            Duration::from_secs(30),
            &inner,
            Some(0),
        ));
        tokio::pin!(pending);
        assert!(futures_util::poll!(pending.as_mut()).is_pending(), "submission did not experience queue backpressure");
    }
    assert_eq!(inner.progress.receiver_count(), 0, "canceled submissions retained subscribers");
    let result =
        call_tool(peer.clone(), "timeout".into(), serde_json::Map::new(), Duration::from_millis(1), &inner, Some(0))
            .await;
    assert!(result.unwrap_err().contains("could not be submitted"));
    assert!(inner.dispatch_gate.try_lock().is_ok(), "submission timeout retained the gate");
    assert_eq!(inner.progress.receiver_count(), 0, "timed-out submission retained its subscriber");
    let after = LIVE_BYTES.load(Ordering::SeqCst);
    let growth = after - before;
    eprintln!("retained bytes after canceled submissions: {growth}");
    assert!(growth < 64 * 1024, "canceled submissions retained {growth} bytes");
}

#[tokio::test]
async fn notification_between_final_check_and_send_never_enqueues_stale_call() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut remote_write, client_read) = tokio::io::duplex(4096);
    let (client_write, remote_read) = tokio::io::duplex(4096);
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
        inner.handler(),
        (client_read, client_write),
        None,
        CancellationToken::new(),
    );
    let peer = service.peer().clone();
    let expected = inner.tools_generation();
    // The outer MCP binding has checked `expected` and is paused immediately before
    // submitting the real rmcp request. A notification wins during that pause.
    remote_write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while inner.tools_generation() == expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let sender = inner.clone();
    let task = tokio::spawn(async move {
        call_tool(peer, "echo".into(), serde_json::Map::new(), Duration::from_secs(3), &sender, Some(expected)).await
    });
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_millis(200), BufReader::new(remote_read).read_line(&mut line)).await;
    assert!(read.is_err(), "stale call was enqueued after notification: {line}");
    assert!(task.await.unwrap().unwrap_err().contains("definition changed"));
}

#[tokio::test]
async fn notification_overlapping_a_paused_submission_is_ordered_after_enqueue() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut remote_write, client_read) = tokio::io::duplex(4096);
    let (client_write, remote_read) = tokio::io::duplex(4096);
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let mut handler = inner.handler();
    handler.notification_seen = Some(seen_tx);
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
        handler,
        (client_read, client_write),
        None,
        CancellationToken::new(),
    );
    let peer = service.peer().clone();
    let sender = inner.clone();
    let (checked_tx, checked_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        call_tool_with_before_submit(
            peer,
            "echo".into(),
            serde_json::Map::new(),
            Duration::from_secs(3),
            &sender,
            Some(0),
            None,
            async move {
                let _ = checked_tx.send(());
                let _ = release_rx.await;
            },
        )
        .await
    });
    checked_rx.await.unwrap();
    remote_write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), seen_rx.recv()).await.unwrap().unwrap();
    assert_eq!(inner.tools_generation(), 0, "notification must wait for the checked submission");
    release_tx.send(()).unwrap();
    let mut reader = BufReader::new(remote_read);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(request["method"], "tools/call");
    tokio::time::timeout(Duration::from_secs(2), async {
        while inner.tools_generation() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("notification did not proceed after enqueue");
    assert!(!task.is_finished(), "the remote tool has not replied yet");
    let response =
        serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"ok"}]}});
    remote_write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
    assert!(task.await.unwrap().is_ok());
}

#[tokio::test]
async fn tool_submission_releases_gate_before_waiting_for_remote_response() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut remote_write, client_read) = tokio::io::duplex(4096);
    let (client_write, remote_read) = tokio::io::duplex(4096);
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(
        inner.handler(),
        (client_read, client_write),
        None,
        CancellationToken::new(),
    );
    let peer = service.peer().clone();
    let sender = inner.clone();
    let task = tokio::spawn(async move {
        call_tool(peer, "echo".into(), serde_json::Map::new(), Duration::from_secs(3), &sender, Some(0)).await
    });
    let mut line = String::new();
    let mut reader = BufReader::new(remote_read);
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(request["method"], "tools/call");
    remote_write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while inner.tools_generation() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("notification blocked while waiting for the tool response");
    assert!(!task.is_finished(), "the remote tool has not replied yet");
    let response =
        serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"ok"}]}});
    remote_write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
    assert!(task.await.unwrap().is_ok());
}

#[test]
fn mcp_env_values_convert_scalars_and_reject_tables() {
    assert_eq!(env_value("A", &serde_json::json!("x")).unwrap(), "x");
    assert_eq!(env_value("A", &serde_json::json!(3)).unwrap(), "3");
    assert_eq!(env_value("A", &serde_json::json!(true)).unwrap(), "true");
    assert!(env_value("A", &serde_json::json!({ "x": 1 })).unwrap_err().contains("env.A"));
}

#[test]
fn mcp_sse_type_is_a_clear_error_and_timeouts_are_capped() {
    let e = Spec::parse(serde_json::json!({ "url": "http://x/sse", "type": "sse" })).err().unwrap();
    assert!(e.contains("SSE") && e.contains("/mcp"), "{e}");
    let s = Spec::parse(serde_json::json!({ "command": "x", "timeout_ms": 10_000_000 })).ok().unwrap();
    assert_eq!(s.startup, MAX_STARTUP);
    let s = Spec::parse(serde_json::json!({ "command": "x" })).ok().unwrap();
    assert_eq!(s.startup, DEFAULT_STARTUP);
}

#[test]
fn mcp_retryable_http_errors() {
    for e in ["HTTP 503", "Transport send error: HTTP 429 Too Many", "HTTP 408: slow", "error sending request for url"]
    {
        assert!(is_retryable_http(e), "{e}");
    }
    for e in ["HTTP 401", "HTTP 404", "JSON-RPC error: bad"] {
        assert!(!is_retryable_http(e), "{e}");
    }
}

/// Item 7 (self-written): a progress notification sent immediately before the tool response
/// (0ms gap) must not be dropped by `biased` select.
#[tokio::test]
async fn back_to_back_progress_before_response_is_not_dropped() {
    use tokio::io::AsyncBufReadExt;
    let (inner, service, mut writer, mut reader, _seen) = progress_test_client();
    let peer = service.peer().clone();
    let (ptx, mut prx) = tokio::sync::mpsc::channel(PROGRESS_CAPACITY);
    let sender = inner.clone();
    let task = tokio::spawn(async move {
        call_tool_with_progress(
            peer,
            "echo".into(),
            serde_json::Map::new(),
            Duration::from_secs(3),
            &sender,
            Some(0),
            Some(ptx),
        )
        .await
    });
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
    let id = req["id"].clone();
    let token = req["params"]["_meta"]["progressToken"].clone();
    // Send progress notification and response back-to-back with no delay.
    let notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token, "progress": 1, "total": 1, "message": "instant" }
    });
    let resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "content": [{ "type": "text", "text": "done" }] }
    });
    use tokio::io::AsyncWriteExt;
    writer.write_all(format!("{notif}\n{resp}\n").as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    let res = task.await.unwrap().unwrap();
    assert_eq!(res["content"][0]["text"], "done");
    let mut received = Vec::new();
    while let Ok(p) = prx.try_recv() {
        received.push(p);
    }
    assert_eq!(received.len(), 1, "back-to-back progress notification must not be dropped");
    assert_eq!(received[0].message.as_deref(), Some("instant"));
}

#[tokio::test]
async fn delayed_progress_task_after_response_is_still_delivered_before_return() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut writer, client_read) = tokio::io::duplex(65536);
    let (client_write, remote_read) = tokio::io::duplex(65536);
    let mut reader = tokio::io::BufReader::new(remote_read);
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (hold_tx, hold_rx) = tokio::sync::watch::channel(false);
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel();
    *inner.response_received.lock().unwrap() = Some(resp_tx);
    let mut handler = inner.handler();
    handler.progress_hold = Some((entered_tx, hold_rx));
    let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
        handler.progress_tracker.clone(),
    );
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(handler, tracked, None, CancellationToken::new());

    let peer = service.peer().clone();
    let (ptx, mut prx) = tokio::sync::mpsc::channel(PROGRESS_CAPACITY);
    let sender = inner.clone();
    let call_task = tokio::spawn(async move {
        call_tool_with_progress(
            peer,
            "echo".into(),
            serde_json::Map::new(),
            Duration::from_secs(3),
            &sender,
            Some(0),
            Some(ptx),
        )
        .await
    });

    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
    let id = req["id"].clone();
    let token = req["params"]["_meta"]["progressToken"].clone();

    let notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token, "progress": 1, "total": 1, "message": "delayed" }
    });
    let resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "content": [{ "type": "text", "text": "done" }] }
    });
    writer.write_all(format!("{notif}\n{resp}\n").as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    // Wait until the spawned on_progress task is paused AND call_tool has received the response
    // and entered the post-response completion barrier.
    entered_rx.recv().await.unwrap();
    resp_rx.recv().await.unwrap();
    assert!(!call_task.is_finished(), "call_tool must wait for in-flight progress task before returning");

    hold_tx.send(true).unwrap();
    let res = call_task.await.unwrap().unwrap();
    assert_eq!(res["content"][0]["text"], "done");
    let mut received = Vec::new();
    while let Ok(p) = prx.try_recv() {
        received.push(p);
    }
    assert_eq!(received.len(), 1, "delayed progress notification must be delivered before return");
    assert_eq!(received[0].message.as_deref(), Some("delayed"));
}

#[tokio::test]
async fn post_response_progress_overrun_returns_error_instead_of_silent_drop() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut writer, client_read) = tokio::io::duplex(65536);
    let (client_write, remote_read) = tokio::io::duplex(65536);
    let mut reader = tokio::io::BufReader::new(remote_read);
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (hold_tx, hold_rx) = tokio::sync::watch::channel(false);
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel();
    *inner.response_received.lock().unwrap() = Some(resp_tx);
    let mut handler = inner.handler();
    handler.progress_hold = Some((entered_tx, hold_rx));
    let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
        handler.progress_tracker.clone(),
    );
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(handler, tracked, None, CancellationToken::new());

    let peer = service.peer().clone();
    let (ptx, _prx) = tokio::sync::mpsc::channel(PROGRESS_CAPACITY);
    let sender = inner.clone();
    let call_task = tokio::spawn(async move {
        call_tool_with_progress(
            peer,
            "echo".into(),
            serde_json::Map::new(),
            Duration::from_secs(3),
            &sender,
            Some(0),
            Some(ptx),
        )
        .await
    });

    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
    let id = req["id"].clone();
    let token_val = req["params"]["_meta"]["progressToken"].clone();

    let notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token_val, "progress": 1, "total": 1, "message": "delayed" }
    });
    let resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "content": [{ "type": "text", "text": "done" }] }
    });
    writer.write_all(format!("{notif}\n{resp}\n").as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    entered_rx.recv().await.unwrap();
    resp_rx.recv().await.unwrap();

    // Overflow the broadcast queue while call_tool is waiting at the post-response barrier.
    let other_token = rmcp::model::ProgressToken(rmcp::model::NumberOrString::String("other".into()));
    for i in 0..=PROGRESS_CAPACITY {
        let _ = inner.progress.send(ProgressUpdate {
            token: other_token.clone(),
            progress: i as f64,
            total: None,
            message: None,
        });
    }

    hold_tx.send(true).unwrap();
    let err = call_task.await.unwrap().unwrap_err();
    assert!(err.contains("overrun"), "expected overrun error, got: {err}");
}

#[tokio::test(start_paused = true)]
async fn post_response_progress_wait_respects_total_timeout() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut writer, client_read) = tokio::io::duplex(65536);
    let (client_write, remote_read) = tokio::io::duplex(65536);
    let mut reader = tokio::io::BufReader::new(remote_read);
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (hold_tx, hold_rx) = tokio::sync::watch::channel(false);
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel();
    *inner.response_received.lock().unwrap() = Some(resp_tx);
    let mut handler = inner.handler();
    handler.progress_hold = Some((entered_tx, hold_rx));
    let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
        handler.progress_tracker.clone(),
    );
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(handler, tracked, None, CancellationToken::new());

    let peer = service.peer().clone();
    let (ptx, _prx) = tokio::sync::mpsc::channel(PROGRESS_CAPACITY);
    let sender = inner.clone();
    let timeout = Duration::from_millis(100);
    let call_task = tokio::spawn(async move {
        call_tool_with_progress(peer, "echo".into(), serde_json::Map::new(), timeout, &sender, Some(0), Some(ptx)).await
    });

    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
    let id = req["id"].clone();
    let token = req["params"]["_meta"]["progressToken"].clone();

    let notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token, "progress": 1, "total": 1, "message": "stalled" }
    });
    let resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "content": [{ "type": "text", "text": "done" }] }
    });
    writer.write_all(format!("{notif}\n{resp}\n").as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    entered_rx.recv().await.unwrap();
    resp_rx.recv().await.unwrap();

    // Advance past total_deadline (10 * timeout = 1000ms) while on_progress remains paused.
    tokio::time::advance(Duration::from_millis(1001)).await;
    let err = call_task.await.unwrap().unwrap_err();
    assert!(err.contains("exceeded its total timeout"), "expected total timeout error, got: {err}");
    let _ = hold_tx.send(true);
}

#[tokio::test]
async fn interleaved_progress_wait_before_waits_for_pre_response_notification_even_if_later_completes_first() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut writer, client_read) = tokio::io::duplex(65536);
    let (client_write, remote_read) = tokio::io::duplex(65536);
    let mut reader = tokio::io::BufReader::new(remote_read);
    let (gate_tx, mut gate_rx) = mpsc::unbounded_channel();
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel();
    *inner.response_received.lock().unwrap() = Some(resp_tx);
    let mut handler = inner.handler();
    handler.progress_hold_per_notif = Some(gate_tx);
    handler.progress_seen = Some(seen_tx);
    let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
        handler.progress_tracker.clone(),
    );
    let service = serve_directly_with_ct::<RoleClient, _, _, _, _>(handler, tracked, None, CancellationToken::new());

    let peer = service.peer().clone();
    let (ptx, mut prx) = tokio::sync::mpsc::channel(PROGRESS_CAPACITY);
    let sender = inner.clone();
    let call_task = tokio::spawn(async move {
        call_tool_with_progress(
            peer,
            "echo".into(),
            serde_json::Map::new(),
            Duration::from_secs(3),
            &sender,
            Some(0),
            Some(ptx),
        )
        .await
    });

    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
    let id = req["id"].clone();
    let token = req["params"]["_meta"]["progressToken"].clone();

    // Send notification A before the response and hold it in on_progress.
    let notif_a = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token, "progress": 1, "total": 2, "message": "A" }
    });
    let resp = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "content": [{ "type": "text", "text": "done" }] }
    });
    writer.write_all(format!("{notif_a}\n{resp}\n").as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    let (msg_a, release_a) = gate_rx.recv().await.unwrap();
    assert_eq!(msg_a.as_deref(), Some("A"));
    resp_rx.recv().await.unwrap();
    assert!(!call_task.is_finished(), "call_tool must wait while A is in-flight");

    // Send notification B (same token) after the response and let B complete before A.
    let notif_b = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token, "progress": 2, "total": 2, "message": "B" }
    });
    writer.write_all(format!("{notif_b}\n").as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    let (msg_b, release_b) = gate_rx.recv().await.unwrap();
    assert_eq!(msg_b.as_deref(), Some("B"));
    release_b.send(()).unwrap();
    seen_rx.recv().await.unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }

    assert!(
        !call_task.is_finished(),
        "call_tool must NOT return when post-response B finishes while pre-response A is still held"
    );

    release_a.send(()).unwrap();
    let res = call_task.await.unwrap().unwrap();
    assert_eq!(res["content"][0]["text"], "done");

    let mut msgs = Vec::new();
    while let Ok(p) = prx.try_recv() {
        if let Some(m) = p.message {
            msgs.push(m);
        }
    }
    assert!(msgs.contains(&"A".to_string()), "pre-response notification A must be delivered: {msgs:?}");
    assert!(msgs.contains(&"B".to_string()), "notification B must be delivered: {msgs:?}");
}

#[tokio::test]
async fn progress_tracker_reclaims_completed_tokens() {
    use rmcp::service::serve_directly_with_ct;
    use tokio::io::AsyncWriteExt;

    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut writer, client_read) = tokio::io::duplex(65536);
    let (client_write, _remote_read) = tokio::io::duplex(65536);
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let mut handler = inner.handler();
    handler.progress_seen = Some(seen_tx);
    let tracker = handler.progress_tracker.clone();
    let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
        tracker.clone(),
    );
    let _service = serve_directly_with_ct::<RoleClient, _, _, _, _>(handler, tracked, None, CancellationToken::new());

    let count = 200;
    for i in 0..count {
        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": { "progressToken": format!("tok-{i}"), "progress": 1, "total": 1 }
        });
        writer.write_all(format!("{notif}\n").as_bytes()).await.unwrap();
    }
    writer.flush().await.unwrap();

    for _ in 0..count {
        seen_rx.recv().await.unwrap();
    }
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }

    assert_eq!(tracker.token_count(), 0, "completed progress tokens must be reclaimed from tracker");
}

async fn send_progress_notifications(writer: &mut tokio::io::DuplexStream, prefix: &str, count: usize) {
    use tokio::io::AsyncWriteExt;
    for i in 0..count {
        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": { "progressToken": format!("{prefix}-{i}"), "progress": 1, "total": 1 }
        });
        writer.write_all(format!("{notif}\n").as_bytes()).await.unwrap();
    }
    writer.flush().await.unwrap();
}

#[tokio::test]
async fn initialize_dropped_progress_notifications_do_not_leak_tracker() {
    use rmcp::ServiceExt as _;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
    let inner = Inner::new(spec, None);
    let (mut writer, client_read) = tokio::io::duplex(65536);
    let (client_write, remote_read) = tokio::io::duplex(65536);
    let handler = inner.handler();
    let tracker = handler.progress_tracker.clone();
    let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
        rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
        tracker.clone(),
    );

    let server = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(remote_read);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(req["method"], "initialize");

        send_progress_notifications(&mut writer, "init-tok", 5).await;

        let resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "serverInfo": { "name": "test-server", "version": "1.0.0" }
            }
        });
        writer.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
        writer.flush().await.unwrap();

        let mut initialized = String::new();
        reader.read_line(&mut initialized).await.unwrap();
        writer
    });

    let svc = handler.serve(tracked).await.expect("initialize should succeed");
    let _writer = server.await.unwrap();

    assert_eq!(tracker.token_count(), 0, "progress tokens sent during initialize must not leak");
    let _ = svc.cancel().await;
}

#[tokio::test]
async fn initialize_failure_and_cancel_reclaim_progress_tokens() {
    use rmcp::ServiceExt as _;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    // Case 1: initialize returns JSON-RPC error after sending progress notifications.
    {
        let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
        let inner = Inner::new(spec, None);
        let (mut writer, client_read) = tokio::io::duplex(65536);
        let (client_write, remote_read) = tokio::io::duplex(65536);
        let handler = inner.handler();
        let tracker = handler.progress_tracker.clone();
        let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::new(
            rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
            tracker.clone(),
        );

        let server = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(remote_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();

            send_progress_notifications(&mut writer, "fail-tok", 3).await;

            let err = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "error": { "code": -32600, "message": "init failed" }
            });
            writer.write_all(format!("{err}\n").as_bytes()).await.unwrap();
            writer.flush().await.unwrap();
        });

        let res = handler.serve(tracked).await;
        assert!(res.is_err(), "initialize should fail on error response");
        server.await.unwrap();
        assert_eq!(tracker.token_count(), 0, "progress tokens sent before initialize failure must not leak");
    }

    // Case 2: initialize is cancelled after server sends progress notifications.
    {
        let spec = Spec::parse(serde_json::json!({ "command": "unused" })).unwrap();
        let inner = Inner::new(spec, None);
        let (mut writer, client_read) = tokio::io::duplex(65536);
        let (client_write, remote_read) = tokio::io::duplex(65536);
        let handler = inner.handler();
        let tracker = handler.progress_tracker.clone();
        let (recv_tx, mut recv_rx) = tokio::sync::mpsc::unbounded_channel();
        let tracked = crate::mcp::conn_handler::ProgressTrackingTransport::with_progress_received_tx(
            rmcp::transport::IntoTransport::into_transport((client_read, client_write)),
            tracker.clone(),
            recv_tx,
        );

        let _server = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(remote_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            send_progress_notifications(&mut writer, "cancel-tok", 3).await;
            std::future::pending::<()>().await;
            drop(writer);
        });

        let ct = CancellationToken::new();
        let ct_cancel = ct.clone();
        let cancel_task = tokio::spawn(async move {
            let _cancel = ct_cancel.drop_guard();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                for i in 0..3 {
                    let tok = recv_rx.recv().await.expect("transport must receive progress notification");
                    assert_eq!(
                        tok,
                        ProgressToken(rmcp::model::NumberOrString::String(format!("cancel-tok-{i}").into()))
                    );
                }
            })
            .await
            .expect("timed out waiting for 3 progress notifications before initialize cancel");
        });

        let res = handler.serve_with_ct(tracked, ct).await;
        assert!(res.is_err(), "initialize should fail when cancelled");
        cancel_task.await.unwrap();
        assert_eq!(tracker.token_count(), 0, "progress tokens sent before initialize cancel must not leak");
    }
}

#[tokio::test]
async fn reconnect_resets_progress_tracker_state() {
    let spec = Spec::parse(serde_json::json!({ "command": "nonexistent-mcp-server-for-test" })).unwrap();
    let inner = Inner::new(spec, None);
    let tok = ProgressToken(rmcp::model::NumberOrString::String("stale-reconnect-tok".into()));
    let _seq = inner.progress_tracker.begin(&tok);
    assert_eq!(inner.progress_tracker.token_count(), 1);

    let _ = inner.reconnect().await;
    assert_eq!(inner.progress_tracker.token_count(), 0, "reconnect must reset/reclaim prior tracker state");
}

#[tokio::test(start_paused = true)]
async fn http_initialize_retry_backoff_sequence_is_pinned() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let times = Arc::new(std::sync::Mutex::new(Vec::<tokio::time::Instant>::new()));
    let times_srv = times.clone();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            times_srv.lock().unwrap().push(tokio::time::Instant::now());
            let _ = stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });

    let raw = serde_json::json!({ "url": format!("http://{addr}/mcp") });
    let spec = Spec::parse(raw.clone()).unwrap();
    let inner = Inner::new(Spec::parse(raw).unwrap(), None);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let err = crate::mcp::conn_transport::connect_http(&spec, inner.handler(), deadline).await.err().unwrap();
    server.abort();

    let seen = times.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "1 initial + 2 retries ([250, 1000]ms), err={err}");
    let d1 = seen[1].duration_since(seen[0]);
    let d2 = seen[2].duration_since(seen[1]);
    assert!(d1 >= Duration::from_millis(250) && d1 < Duration::from_millis(500), "first retry delay ~250ms: {d1:?}");
    assert!(
        d2 >= Duration::from_millis(1000) && d2 < Duration::from_millis(1500),
        "second retry delay ~1000ms: {d2:?}"
    );
}

#[tokio::test]
async fn event_queue_full_reconnect_and_close_finish_without_deadlock() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
                    let content_len = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if buf.len() < hdr_end + 4 + content_len {
                        continue;
                    }
                    let body = &buf[hdr_end + 4..hdr_end + 4 + content_len];
                    let first_line = headers.lines().next().unwrap_or("");
                    let (status, resp_body) = if first_line.starts_with("GET ") {
                        ("405 Method Not Allowed", String::new())
                    } else if first_line.starts_with("DELETE ") {
                        ("200 OK", String::new())
                    } else {
                        let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
                        let method = req["method"].as_str().unwrap_or("");
                        if req.get("id").is_none() {
                            ("202 Accepted", String::new())
                        } else {
                            let result = match method {
                                "initialize" => serde_json::json!({
                                    "protocolVersion": "2025-03-26",
                                    "capabilities": {},
                                    "serverInfo": { "name": "test", "version": "1.0" }
                                }),
                                "tools/list" => serde_json::json!({ "tools": [] }),
                                "prompts/list" => serde_json::json!({ "prompts": [] }),
                                "resources/list" => serde_json::json!({ "resources": [] }),
                                "resources/templates/list" => serde_json::json!({ "resourceTemplates": [] }),
                                _ => serde_json::json!({}),
                            };
                            let resp = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": result,
                            });
                            ("200 OK", resp.to_string())
                        }
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    break;
                }
            });
        }
    });

    let raw = serde_json::json!({ "url": format!("http://{addr}/mcp") });
    let inner = Inner::new(Spec::parse(raw).unwrap(), None);
    inner.start().await.unwrap();

    // Simulate transport drop so the next refresh() triggers reconnect with had == true.
    inner.conn.lock().await.svc.take();

    // Fill the bounded event queue completely before the consumer calls refresh().
    for _ in 0..EVENT_CAPACITY {
        inner.tx.try_send(Event::ToolsChanged).unwrap();
    }

    // Trigger many debounced notifications while the queue is full; waiting tasks must stay bounded.
    let handler = inner.handler();
    for _ in 0..50 {
        handler.debounced(0);
    }

    let refresh_res = tokio::time::timeout(Duration::from_secs(2), inner.refresh()).await;
    assert!(refresh_res.is_ok(), "refresh() deadlocked on full event queue during reconnect");
    refresh_res.unwrap().unwrap();

    let close_res = tokio::time::timeout(Duration::from_secs(2), inner.close()).await;
    assert!(close_res.is_ok(), "close() deadlocked after reconnect on full event queue");
    assert!(inner.next_event().await.is_none(), "closed client must return None from next_event()");

    server.abort();
}

#[tokio::test(start_paused = true)]
async fn event_queue_full_preserves_coalesced_list_changed_notifications() {
    use super::super::conn_handler::DEBOUNCE;

    let raw = serde_json::json!({ "url": "http://127.0.0.1:1/mcp" });
    let inner = Inner::new(Spec::parse(raw).unwrap(), None);

    // Fill the bounded event queue completely with elicitations.
    for i in 0..EVENT_CAPACITY {
        inner
            .tx
            .try_send(Event::Elicit { id: i as u64, params: serde_json::json!({}), cancel: CancellationToken::new() })
            .unwrap();
    }

    // Fire tools/prompts/resources_changed (with duplicate tools_changed) while the queue is full.
    let handler = inner.handler();
    handler.debounced(0);
    handler.debounced(0);
    handler.debounced(1);
    handler.debounced(2);

    // Wait for debounce timers to fire while the queue is still full.
    // sleep-ok: virtual time (start_paused) — steps past the debounce deadline deterministically
    tokio::time::sleep(DEBOUNCE + Duration::from_millis(100)).await;

    // Drain all queued elicitations plus the 3 coalesced change notifications.
    let mut elicit_count = 0usize;
    let mut tools_changed = 0usize;
    let mut prompts_changed = 0usize;
    let mut resources_changed = 0usize;

    for _ in 0..(EVENT_CAPACITY + 3) {
        let ev = tokio::time::timeout(Duration::from_secs(1), inner.next_event())
            .await
            .expect("timed out waiting for event after full-queue list_changed")
            .expect("unexpected None from next_event()");
        match ev {
            Event::Elicit { .. } => elicit_count += 1,
            Event::ToolsChanged => tools_changed += 1,
            Event::PromptsChanged => prompts_changed += 1,
            Event::ResourcesChanged => resources_changed += 1,
            Event::Reconnected => panic!("unexpected Reconnected event"),
        }
    }

    assert_eq!(elicit_count, EVENT_CAPACITY);
    assert_eq!(tools_changed, 1, "coalesced ToolsChanged must be delivered once");
    assert_eq!(prompts_changed, 1, "coalesced PromptsChanged must be delivered once");
    assert_eq!(resources_changed, 1, "coalesced ResourcesChanged must be delivered once");

    // No extra duplicate events should remain.
    let extra = tokio::time::timeout(Duration::from_millis(50), inner.next_event()).await;
    assert!(extra.is_err(), "unexpected extra event after draining coalesced notifications: {extra:?}");

    // Also verify next_event() wakes up when a debounced notification arrives while waiting.
    let waiter = tokio::spawn({
        let inner = inner.clone();
        async move { tokio::time::timeout(Duration::from_secs(2), inner.next_event()).await }
    });
    tokio::task::yield_now().await;
    handler.debounced(0);
    let woken = waiter.await.unwrap().expect("next_event() did not wake on list_changed");
    assert!(matches!(woken, Some(Event::ToolsChanged)));

    inner.close().await;
}

#[tokio::test]
async fn continuous_list_changed_does_not_starve_queued_elicitations() {
    let raw = serde_json::json!({ "url": "http://127.0.0.1:1/mcp" });
    let inner = Inner::new(Spec::parse(raw).unwrap(), None);

    // Enqueue several elicitations in the bounded queue.
    for i in 0..4u64 {
        inner
            .tx
            .try_send(Event::Elicit { id: i, params: serde_json::json!({}), cancel: CancellationToken::new() })
            .unwrap();
    }

    // Re-arm tools_changed before every next_event() poll (simulating continuous remote churn).
    let mut elicit_seen = 0usize;
    for _ in 0..16 {
        inner.pending_changed[0].store(true, std::sync::atomic::Ordering::SeqCst);
        inner.changed_notify.notify_one();
        let ev = tokio::time::timeout(Duration::from_secs(1), inner.next_event())
            .await
            .expect("next_event timed out")
            .expect("next_event returned None");
        if matches!(ev, Event::Elicit { .. }) {
            elicit_seen += 1;
        }
    }

    assert_eq!(elicit_seen, 4, "continuous ToolsChanged starved queued elicitations (saw {elicit_seen}/4)");
    inner.close().await;
}

#[tokio::test(start_paused = true)]
async fn elicitation_timeout_covers_full_queue_wait() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (inner, service, mut writer, mut reader, _seen) = progress_test_client();

    // Fill the bounded event queue so create_elicitation blocks trying to enqueue.
    for i in 0..EVENT_CAPACITY {
        inner
            .tx
            .try_send(Event::Elicit { id: i as u64, params: serde_json::json!({}), cancel: CancellationToken::new() })
            .unwrap();
    }

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 901,
        "method": "elicitation/create",
        "params": { "mode": "form", "message": "blocked", "requestedSchema": { "type": "object", "properties": {} } }
    });
    writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    tokio::task::yield_now().await;

    // Advance past ELICIT_TIMEOUT (600s); deadline must cover the full-queue send wait.
    tokio::time::advance(Duration::from_secs(601)).await;
    tokio::task::yield_now().await;

    let mut line = String::new();
    let read_res = tokio::time::timeout(Duration::from_millis(200), reader.read_line(&mut line)).await;
    assert!(read_res.is_ok(), "elicitation stuck in full queue did not time out within 600s");
    read_res.unwrap().unwrap();
    let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(answer["result"]["action"], "cancel", "{answer}");

    drop(service);
    inner.close().await;
}

#[tokio::test(start_paused = true)]
async fn debounce_reuses_single_task_per_kind_under_burst() {
    use super::super::conn_handler::DEBOUNCE;

    let raw = serde_json::json!({ "url": "http://127.0.0.1:1/mcp" });
    let inner = Inner::new(Spec::parse(raw).unwrap(), None);
    let handler = inner.handler();

    for _ in 0..500 {
        handler.debounced(0);
    }
    assert_eq!(
        inner.active_debounce_tasks.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "burst of 500 notifications must reuse a single debounce task"
    );

    for _ in 0..100 {
        handler.debounced(1);
        handler.debounced(2);
    }
    assert!(
        inner.active_debounce_tasks.load(std::sync::atomic::Ordering::SeqCst) <= 3,
        "at most 1 debounce task per notification kind"
    );

    // sleep-ok: virtual time (start_paused) — steps past the debounce deadline deterministically
    tokio::time::sleep(DEBOUNCE + Duration::from_millis(100)).await;
    assert_eq!(
        inner.active_debounce_tasks.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "debounce tasks must exit after firing"
    );

    inner.close().await;
}
