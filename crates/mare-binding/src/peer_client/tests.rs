use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn pair()
-> (PeerClient, BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>, tokio::io::WriteHalf<tokio::net::UnixStream>) {
    let path = tempfile::tempdir().unwrap();
    let socket = path.path().join("s");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (conn, accepted) =
        tokio::join!(crate::net_unix::connect(socket.to_str().unwrap(), Duration::from_secs(1)), listener.accept());
    let (read, write) = tokio::io::split(accepted.unwrap().0);
    let mut client = PeerClient::from_connection(conn.unwrap(), socket.to_string_lossy().into(), Default::default());
    client.info = json!({"allowed":["peer.idle_subscribe","peer.idle_unsubscribe"]});
    (client, BufReader::new(read), write)
}
async fn read(read: &mut BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>) -> Value {
    let mut line = String::new();
    read.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}
async fn write(write: &mut tokio::io::WriteHalf<tokio::net::UnixStream>, value: Value) {
    write.write_all(format!("{value}\n").as_bytes()).await.unwrap();
}

#[tokio::test]
async fn mux_handles_reversed_responses_and_early_receipt_without_consuming_it() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client, mut r, mut w) = pair().await;
            let calls = async {
                tokio::join!(
                    client.status(WaitOptions::default()),
                    client.send("hello".into(), false, false, WaitOptions::default())
                )
            };
            let server = async {
                let a = read(&mut r).await;
                let b = read(&mut r).await;
                let (status, send) = if a["method"] == "status.get" { (a, b) } else { (b, a) };
                write(
                    &mut w,
                    json!({"jsonrpc":"2.0","method":"peer.message_status","params":{"id":"m1","status":"delivered"}}),
                )
                .await;
                write(&mut w, json!({"jsonrpc":"2.0","id":send["id"],"result":{"id":"m1","status":"held"}})).await;
                write(&mut w, json!({"jsonrpc":"2.0","id":status["id"],"result":{"state":"working"}})).await;
            };
            let ((status, sent), ()) = tokio::join!(calls, server);
            assert_eq!(status.unwrap()["state"], "working");
            assert_eq!(sent.unwrap()["status"], "held");
            for _ in 0..2 {
                assert_eq!(client.wait_message("m1", WaitOptions::default()).await.unwrap()["status"], "delivered");
            }
            client.close().await;
        })
        .await;
}

#[tokio::test]
async fn cancelled_wait_preserves_receipt_and_late_send_is_unknown_without_retry() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client, mut r, mut w) = pair().await;
            let send = client.send("hello".into(), false, false, WaitOptions::default());
            let server = async {
                let call = read(&mut r).await;
                write(&mut w, json!({"jsonrpc":"2.0","id":call["id"],"result":{"id":"m","status":"held"}})).await;
            };
            let (result, ()) = tokio::join!(send, server);
            result.unwrap();
            let cancel = CancellationToken::new();
            cancel.cancel();
            let opts = WaitOptions { timeout: None, cancel };
            assert_eq!(client.wait_message("m", opts).await.unwrap_err().code, "cancelled");
            let opts = WaitOptions { timeout: Some(Duration::from_millis(5)), ..Default::default() };
            assert_eq!(client.wait_message("m", opts.clone()).await.unwrap_err().code, "timeout");
            let cancel = CancellationToken::new();
            let waiting = client.wait_message("m", WaitOptions { timeout: None, cancel: cancel.clone() });
            let stop = async {
                tokio::task::yield_now().await;
                cancel.cancel();
            };
            let (stopped, ()) = tokio::join!(waiting, stop);
            assert_eq!(stopped.unwrap_err().code, "cancelled");

            write(
                &mut w,
                json!({"jsonrpc":"2.0","method":"peer.message_status","params":{"id":"m","status":"rejected"}}),
            )
            .await;
            assert_eq!(client.wait_message("m", WaitOptions::default()).await.unwrap()["status"], "rejected");
            let send = client.send("second".into(), false, false, opts);
            let server = async {
                let call = read(&mut r).await;
                assert_eq!(call["params"]["text"], "second");
            };
            let (result, ()) = tokio::join!(send, server);
            assert_eq!(result.unwrap_err().code, "outcome_unknown");
            assert!(tokio::time::timeout(Duration::from_millis(5), read(&mut r)).await.is_err(), "must not retry");
            client.close().await;
        })
        .await;
}

#[tokio::test]
async fn idle_notification_before_ack_is_observed_and_close_wakes_waiters() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client, mut r, mut w) = pair().await;
            let idle = client.wait_idle(false, WaitOptions::default());
            let server = async {
                let call = read(&mut r).await;
                write(&mut w, json!({"jsonrpc":"2.0","method":"peer.idle","params":{"state":"exited","pid":42,"subscriptionId":call["params"]["subscriptionId"]}})).await;
                write(&mut w, json!({"jsonrpc":"2.0","id":call["id"],"result":{"subscriptionId":call["params"]["subscriptionId"],"existing":false,"active":false}})).await;
                let unsubscribe = read(&mut r).await;
                assert_eq!(unsubscribe["method"],"peer.idle_unsubscribe");
                write(&mut w,json!({"jsonrpc":"2.0","id":unsubscribe["id"],"result":{"subscriptionId":unsubscribe["params"]["subscriptionId"],"removed":false}})).await;
            };
            let (idle, ()) = tokio::join!(idle, server);
            assert_eq!(idle.unwrap()["state"], "exited");
            let pending = client.status(WaitOptions { timeout: None, ..Default::default() });
            let shutdown = async {
                let _ = read(&mut r).await;
                tokio::join!(client.close(), client.close());
                assert!(*client.inner.finished.borrow());
            };
            let (result, ()) = tokio::join!(pending, shutdown);
            assert_eq!(result.unwrap_err().code, "closed");
            client.close().await;
        })
        .await;
}

#[tokio::test]
async fn pending_limit_rejects_pressure_without_misrouting_other_replies() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client, mut r, mut w) = pair().await;
            let calls = async {
                let mut tasks = tokio::task::JoinSet::new();
                for _ in 0..MAX_PENDING + 1 {
                    let client = client.clone();
                    tasks.spawn_local(async move { client.status(WaitOptions::default()).await });
                }
                let mut results = Vec::new();
                while let Some(result) = tasks.join_next().await {
                    results.push(result.unwrap());
                }
                results
            };
            let server = async {
                let mut requests = Vec::new();
                for _ in 0..MAX_PENDING {
                    requests.push(read(&mut r).await);
                }
                for request in requests.into_iter().rev() {
                    write(&mut w, json!({"jsonrpc":"2.0","id":request["id"],"result":{"state":"idle"}})).await;
                }
            };
            let (results, ()) = tokio::join!(calls, server);
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), MAX_PENDING);
            assert_eq!(results.into_iter().find_map(|r| r.err()).unwrap().code, "capacity");
            client.close().await;
        })
        .await;
}

#[tokio::test]
async fn malformed_remote_frame_closes_and_wakes_pending_calls() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client, mut r, mut w) = pair().await;
            let call = client.status(WaitOptions { timeout: None, ..Default::default() });
            let server = async {
                let _ = read(&mut r).await;
                w.write_all(b"not-json\n").await.unwrap();
            };
            let (result, ()) = tokio::join!(call, server);
            assert_eq!(result.unwrap_err().code, "protocol_error");
            assert!(client.is_closed());
            client.close().await;
        })
        .await;
}

#[tokio::test]
async fn reused_message_ids_are_unknown_instead_of_reusing_an_old_receipt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client, mut r, mut w) = pair().await;
            for round in 0..2 {
                let send = client.send("message".into(), false, false, WaitOptions::default());
                let server = async {
                    let call = read(&mut r).await;
                    write(&mut w, json!({"jsonrpc":"2.0","id":call["id"],"result":{"id":"reused","status":"held"}}))
                        .await;
                };
                let (result, ()) = tokio::join!(send, server);
                if round == 0 {
                    assert!(result.is_ok());
                } else {
                    assert_eq!(result.unwrap_err().code, "outcome_unknown");
                }
            }
            client.close().await;
        })
        .await;
}

#[tokio::test]
async fn idle_cancel_unsubscribes_and_late_notification_cannot_satisfy_next_wait() {
    tokio::task::LocalSet::new().run_until(async {
        let (client,mut r,mut w) = pair().await;
        let cancel = CancellationToken::new();
        let first = client.wait_idle(false,WaitOptions { timeout:None,cancel:cancel.clone() });
        let server = async {
            let subscribe = read(&mut r).await;
            let id = subscribe["params"]["subscriptionId"].clone();
            write(&mut w,json!({"jsonrpc":"2.0","id":subscribe["id"],"result":{"subscriptionId":id,"existing":false,"active":true}})).await;
            cancel.cancel();
            let unsubscribe = read(&mut r).await;
            assert_eq!(unsubscribe["method"],"peer.idle_unsubscribe");
            assert_eq!(unsubscribe["params"]["subscriptionId"],id);
            write(&mut w,json!({"jsonrpc":"2.0","id":unsubscribe["id"],"result":{"subscriptionId":id,"removed":true}})).await;
            id
        };
        let (cancelled,old_id) = tokio::join!(first,server);
        assert_eq!(cancelled.unwrap_err().code,"cancelled");
        let next = client.wait_idle(false,WaitOptions::default());
        let server = async {
            let subscribe = read(&mut r).await;
            let id = subscribe["params"]["subscriptionId"].clone();
            assert_ne!(id,old_id);
            write(&mut w,json!({"jsonrpc":"2.0","method":"peer.idle","params":{"subscriptionId":old_id,"state":"idle","pid":1}})).await;
            write(&mut w,json!({"jsonrpc":"2.0","id":subscribe["id"],"result":{"subscriptionId":id,"existing":false,"active":true}})).await;
            write(&mut w,json!({"jsonrpc":"2.0","method":"peer.idle","params":{"subscriptionId":id,"state":"idle","pid":2}})).await;
            let unsubscribe = read(&mut r).await;
            write(&mut w,json!({"jsonrpc":"2.0","id":unsubscribe["id"],"result":{"subscriptionId":id,"removed":false}})).await;
        };
        let (next,()) = tokio::join!(next,server);
        assert_eq!(next.unwrap()["pid"],2);
        client.close().await;
    }).await;
}

#[tokio::test]
async fn dropped_idle_future_unsubscribes_and_cleanup_disconnect_closes_client() {
    tokio::task::LocalSet::new().run_until(async {
        let (client,mut r,mut w) = pair().await;
        let dropped = tokio::time::timeout(Duration::from_millis(20),client.wait_idle(false,WaitOptions {timeout:None,..Default::default()}));
        let server = async {
            let subscribe = read(&mut r).await;
            let id = subscribe["params"]["subscriptionId"].clone();
            write(&mut w,json!({"jsonrpc":"2.0","id":subscribe["id"],"result":{"subscriptionId":id,"existing":false,"active":true}})).await;
            let unsubscribe = read(&mut r).await;
            assert_eq!(unsubscribe["method"],"peer.idle_unsubscribe");
            drop(w);
        };
        let (dropped,()) = tokio::join!(dropped,server);
        assert!(dropped.is_err());
        client.close().await;
        assert!(client.is_closed());
        assert!(client.inner.state.lock().unwrap().idle.is_empty());
    }).await;
}

#[tokio::test]
async fn queue_only_requires_advertised_delivery_capability() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut client, mut r, mut w) = pair().await;
            let err = client.send("queued".into(), false, true, WaitOptions::default()).await.unwrap_err();
            assert_eq!(err.code, "unsupported");
            client.info["deliveryModes"] = json!(["trigger_turn", "queue_only"]);
            let send = client.send("queued".into(), false, true, WaitOptions::default());
            let server = async {
                let call = read(&mut r).await;
                assert_eq!(call["params"]["queueOnly"], true);
                write(&mut w, json!({"jsonrpc":"2.0","id":call["id"],"result":{"id":"q1","status":"held"}})).await;
            };
            let (result, ()) = tokio::join!(send, server);
            assert_eq!(result.unwrap()["status"], "held");
            client.close().await;
        })
        .await;
}
