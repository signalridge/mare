//! Streaming (SSE) response tests.

use super::*;

#[tokio::test]
async fn streaming_sse_response() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(_req)
                            local i = 0
                            return {
                                status = 200,
                                body = function()
                                    i = i + 1
                                    if i == 1 then
                                        return { id = "1", event = "tick", data = "alpha" }
                                    elseif i == 2 then
                                        return { event = "multi", data = "line1\nline2" }
                                    elseif i == 3 then
                                        return "data: raw\n\n"
                                    end
                                    return nil
                                end
                            }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::new();
            let resp = client.get(format!("http://{addr}/events")).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            assert!(resp.headers().get("content-type").unwrap().to_str().unwrap().starts_with("text/event-stream"));
            let body = resp.text().await.unwrap();
            assert_eq!(
                body,
                "id: 1\nevent: tick\ndata: alpha\n\nevent: multi\ndata: line1\ndata: line2\n\ndata: raw\n\n"
            );

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn sse_client_disconnect_cancels_request_token() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
            let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
            lua.globals()
                .set(
                    "watch_cancel",
                    lua.create_function(move |_, tok: mlua::AnyUserData| {
                        let t = tok.borrow::<crate::task::Token>()?.0.clone();
                        let tx_arc = cancelled_tx.clone();
                        tokio::task::spawn_local(async move {
                            t.cancelled().await;
                            if let Some(tx) = tx_arc.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        });
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();

            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            watch_cancel(req.cancel)
                            local sent = false
                            return {
                                status = 200,
                                body = function()
                                    if not sent then
                                        sent = true
                                        return { data = "first" }
                                    end
                                    req.cancel:wait()
                                    return nil
                                end
                            }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let client = reqwest::Client::new();
            let mut resp = client.get(format!("http://{addr}/events")).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let first = resp.chunk().await.unwrap();
            assert!(first.is_some());
            drop(resp);

            tokio::time::timeout(Duration::from_secs(3), cancelled_rx)
                .await
                .expect("SSE req.cancel should be cancelled on client disconnect")
                .unwrap();

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn sse_error_after_full_queue_is_not_swallowed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let lua = setup_lua();
            let srv: mlua::AnyUserData = lua
                .load(
                    r#"
                    return mare.http.serve {
                        handler = function(req)
                            local i = 0
                            return {
                                status = 200,
                                body = function()
                                    i = i + 1
                                    if i <= 20 then
                                        return "data: chunk-" .. i .. "\n\n"
                                    end
                                    error("boom-after-full")
                                end
                            }
                        end
                    }
                "#,
                )
                .eval_async()
                .await
                .unwrap();

            let addr: String = srv.call_method("addr", ()).unwrap();
            let resp = reqwest::get(format!("http://{addr}/sse")).await.unwrap();
            assert_eq!(resp.status(), 200);
            let body_res = tokio::time::timeout(Duration::from_secs(3), resp.text()).await.unwrap();
            assert!(body_res.is_err(), "SSE stream error after full queue must propagate to client, not clean EOF");

            srv.call_async_method::<()>("close", ()).await.unwrap();
        })
        .await;
}
