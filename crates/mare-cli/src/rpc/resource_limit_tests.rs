use super::fs_rpc::{MAX_WATCHES_PER_CONN, active_watch_count};
use super::proc_rpc::{MAX_PROCS_PER_CONN, active_proc_count};
use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

async fn call_rpc(
    cw: &mut (impl AsyncWrite + Unpin),
    cr: &mut (impl AsyncBufReadExt + Unpin),
    id: u64,
    method: &str,
    params: J,
) -> J {
    rpc_send(cw, json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await;
    loop {
        let msg = rpc_read(cr).await;
        if msg.get("id").and_then(J::as_u64) == Some(id) {
            return msg;
        }
    }
}

async fn next_notification(cr: &mut (impl AsyncBufReadExt + Unpin), method: &str) -> J {
    loop {
        let msg = rpc_read(cr).await;
        if msg.get("method").and_then(J::as_str) == Some(method) {
            return msg["params"].clone();
        }
    }
}

#[tokio::test]
async fn rpc_process_spawn_enforces_per_conn_limit_and_cleans_up_on_exit_and_disconnect() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host, sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);

            // Spawn up to MAX_PROCS_PER_CONN processes that block on stdin.
            let mut req_id = 2u64;
            for i in 0..MAX_PROCS_PER_CONN {
                let res = call_rpc(
                    &mut cw,
                    &mut cr,
                    req_id,
                    "process.spawn",
                    json!({
                        "processHandle": format!("p-{i}"),
                        "command": ["cat"],
                    }),
                )
                .await;
                req_id += 1;
                assert_eq!(res["result"]["processHandle"], format!("p-{i}"), "{res}");
            }
            assert_eq!(active_proc_count(), MAX_PROCS_PER_CONN);

            // One more must be rejected with BUSY.
            let over = call_rpc(
                &mut cw,
                &mut cr,
                req_id,
                "process.spawn",
                json!({
                    "processHandle": "p-over",
                    "command": ["cat"],
                }),
            )
            .await;
            req_id += 1;
            assert_eq!(over["error"]["data"]["code"], "busy", "{over}");
            assert_eq!(active_proc_count(), MAX_PROCS_PER_CONN);

            // Kill one process and wait for its `process/exited` notification; slot must be freed.
            let kill = call_rpc(&mut cw, &mut cr, req_id, "process.kill", json!({"processHandle": "p-0"})).await;
            req_id += 1;
            assert!(kill.get("result").is_some(), "{kill}");
            loop {
                let exited = next_notification(&mut cr, methods::PROCESS_EXITED).await;
                if exited["processHandle"] == "p-0" {
                    break;
                }
            }
            // Yield once so the spawned process task completes its cleanup after emit_exited.
            tokio::task::yield_now().await;

            // Now spawning a replacement process must succeed.
            let replacement = call_rpc(
                &mut cw,
                &mut cr,
                req_id,
                "process.spawn",
                json!({
                    "processHandle": "p-replacement",
                    "command": ["cat"],
                }),
            )
            .await;
            assert_eq!(replacement["result"]["processHandle"], "p-replacement", "{replacement}");
            assert_eq!(active_proc_count(), MAX_PROCS_PER_CONN);

            // Disconnect must kill and clean up all remaining processes.
            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(active_proc_count(), 0);
        })
        .await;
}

#[tokio::test]
async fn rpc_fs_watch_enforces_per_conn_limit_and_cleans_up_on_unwatch_and_disconnect() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host, sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);

            let mut req_id = 2u64;
            let mut watch_ids = Vec::with_capacity(MAX_WATCHES_PER_CONN);
            for _ in 0..MAX_WATCHES_PER_CONN {
                let res = call_rpc(&mut cw, &mut cr, req_id, "fs.watch", json!({"path": "."})).await;
                req_id += 1;
                let id = res["result"]["watchId"].as_str().expect("watchId").to_string();
                watch_ids.push(id);
            }
            assert_eq!(active_watch_count(), MAX_WATCHES_PER_CONN);

            // Exceeding the per-connection limit must be rejected with BUSY.
            let over = call_rpc(&mut cw, &mut cr, req_id, "fs.watch", json!({"path": "."})).await;
            req_id += 1;
            assert_eq!(over["error"]["data"]["code"], "busy", "{over}");
            assert_eq!(active_watch_count(), MAX_WATCHES_PER_CONN);

            // Unwatching one releases its slot so a new watch succeeds.
            let unwatch = call_rpc(&mut cw, &mut cr, req_id, "fs.unwatch", json!({"watchId": watch_ids[0]})).await;
            req_id += 1;
            assert!(unwatch.get("result").is_some(), "{unwatch}");
            assert_eq!(active_watch_count(), MAX_WATCHES_PER_CONN - 1);

            let replacement = call_rpc(&mut cw, &mut cr, req_id, "fs.watch", json!({"path": "."})).await;
            assert!(replacement["result"]["watchId"].as_str().is_some(), "{replacement}");
            assert_eq!(active_watch_count(), MAX_WATCHES_PER_CONN);

            // Disconnect must abort and clean up all remaining watches.
            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(active_watch_count(), 0);
        })
        .await;
}
