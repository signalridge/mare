//! Submission queueing, reconnect backoff, elicitation, and debounce behavior.

use super::*;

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
    use crate::mcp::conn_handler::DEBOUNCE;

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
    use crate::mcp::conn_handler::DEBOUNCE;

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
