use super::*;

#[tokio::test]
async fn rpc_process_spawn_non_pty_exits_and_frees_slot_when_descendant_inherits_pipes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("child.pid");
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
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init =
                call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);

            // Spawn a non-PTY process that starts a long-lived background child inheriting
            // stdout/stderr and exits immediately.
            let cmd = format!("sleep 30 & echo $! > '{}'; echo complete", marker.display());
            let sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({"processHandle": "p-bg", "command": ["sh", "-c", cmd], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");

            let mut out = String::new();
            let exited = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let msg = next_msg(&mut cr, &mut pending).await;
                    match msg.get("method").and_then(J::as_str) {
                        Some("process/outputDelta") if msg["params"]["processHandle"] == "p-bg" => {
                            let bytes = STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap();
                            out.push_str(&String::from_utf8_lossy(&bytes));
                        }
                        Some("process/exited") if msg["params"]["processHandle"] == "p-bg" => {
                            return msg["params"].clone();
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("process/exited must arrive promptly even when a descendant keeps pipes open");

            assert_eq!(exited["exitCode"], 0, "{exited}");
            assert_eq!(exited["outputDrainTimedOut"], true, "{exited}");
            assert!(out.contains("complete"), "stdout: {out:?}");

            // Handle and slot must be released so reusing the handle succeeds.
            tokio::task::yield_now().await;
            assert_eq!(proc_rpc::active_proc_count(), 0);
            let reuse = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                3,
                "process.spawn",
                json!({"processHandle": "p-bg", "command": ["sh", "-c", "echo reused"], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(reuse.get("error").is_none(), "slot/handle must be released: {reuse}");
            loop {
                let msg = next_msg(&mut cr, &mut pending).await;
                if msg.get("method").and_then(J::as_str) == Some("process/exited")
                    && msg["params"]["processHandle"] == "p-bg"
                {
                    assert_eq!(msg["params"]["exitCode"], 0);
                    assert!(msg["params"].get("outputDrainTimedOut").is_none(), "{msg}");
                    break;
                }
            }

            // Background child should still be alive until host shutdown, and cleaned up on shutdown.
            let child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            #[cfg(unix)]
            assert!(
                std::process::Command::new("kill").args(["-0", &child_pid.to_string()]).status().unwrap().success(),
                "background child {child_pid} should still be alive before host shutdown"
            );

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(proc_rpc::active_proc_count(), 0);
            host.shutdown().await;

            #[cfg(unix)]
            assert_pid_terminated(child_pid, "background child must be cleaned up on host shutdown").await;
        })
        .await;
}

#[tokio::test]
async fn rpc_peer_disconnect_cleans_up_lingering_non_pty_descendants() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("peer_child.pid");
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {"permissions": {"enabled": false}},
                    "peer": {"allow": ["process.spawn"]}
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init =
                call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);

            // Peer spawns a non-PTY process that starts a long-lived background child inheriting
            // stdout/stderr and exits immediately.
            let cmd = format!("sleep 30 & echo $! > '{}'; echo complete", marker.display());
            let sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({"processHandle": "p-peer-bg", "command": ["sh", "-c", cmd], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");

            let mut out = String::new();
            let exited = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let msg = next_msg(&mut cr, &mut pending).await;
                    match msg.get("method").and_then(J::as_str) {
                        Some("process/outputDelta") if msg["params"]["processHandle"] == "p-peer-bg" => {
                            let bytes = STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap();
                            out.push_str(&String::from_utf8_lossy(&bytes));
                        }
                        Some("process/exited") if msg["params"]["processHandle"] == "p-peer-bg" => {
                            return msg["params"].clone();
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("process/exited must arrive promptly even when a descendant keeps pipes open");

            assert_eq!(exited["exitCode"], 0, "{exited}");
            assert_eq!(exited["outputDrainTimedOut"], true, "{exited}");
            assert!(out.contains("complete"), "stdout: {out:?}");

            // Handle and slot must be released so reusing the handle succeeds.
            tokio::task::yield_now().await;
            assert_eq!(proc_rpc::active_proc_count(), 0);
            let reuse = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                3,
                "process.spawn",
                json!({"processHandle": "p-peer-bg", "command": ["sh", "-c", "echo reused"], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(reuse.get("error").is_none(), "slot/handle must be released: {reuse}");
            loop {
                let msg = next_msg(&mut cr, &mut pending).await;
                if msg.get("method").and_then(J::as_str) == Some("process/exited")
                    && msg["params"]["processHandle"] == "p-peer-bg"
                {
                    assert_eq!(msg["params"]["exitCode"], 0);
                    assert!(msg["params"].get("outputDrainTimedOut").is_none(), "{msg}");
                    break;
                }
            }

            // Background child is still alive while peer stays connected.
            let child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            #[cfg(unix)]
            assert!(
                std::process::Command::new("kill").args(["-0", &child_pid.to_string()]).status().unwrap().success(),
                "background child {child_pid} should still be alive while peer is connected"
            );

            // Disconnect the peer (host stays alive): lingering background child must be terminated.
            drop(cr);
            drop(cw);
            peer_task.await.unwrap();
            assert_eq!(proc_rpc::active_proc_count(), 0);

            #[cfg(unix)]
            assert_pid_terminated(child_pid, "lingering background child must be terminated on peer disconnect").await;

            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_process_spawn_non_pty_single_open_pipe_times_out_within_single_deadline() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("single_pipe.pid");
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {"permissions": {"enabled": false}},
                    "peer": {"allow": ["process.spawn"]}
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init =
                call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);

            // Short-lived descendant holds stdout open for ~160ms (> half of the 250ms drain
            // timeout) before exiting, while the lingering child redirects stdout to /dev/null
            // and keeps stderr open past the deadline. Measured from the shell's exit (the drain
            // starts when it exits; it writes the marker just before), two sequential 250ms
            // deadlines take >= 410ms, a single shared deadline ~250ms.
            let cmd = format!("sleep 0.16 & sleep 30 >/dev/null & echo $! > '{}'; echo complete", marker.display());
            let sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({"processHandle": "p-single-pipe", "command": ["sh", "-c", cmd], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");

            let mut out = String::new();
            let exited = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let msg = next_msg(&mut cr, &mut pending).await;
                    match msg.get("method").and_then(J::as_str) {
                        Some("process/outputDelta") if msg["params"]["processHandle"] == "p-single-pipe" => {
                            let bytes = STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap();
                            out.push_str(&String::from_utf8_lossy(&bytes));
                        }
                        Some("process/exited") if msg["params"]["processHandle"] == "p-single-pipe" => {
                            return msg["params"].clone();
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("process/exited must arrive promptly");
            let exited_at = std::time::SystemTime::now();

            assert_eq!(exited["exitCode"], 0, "{exited}");
            assert_eq!(exited["outputDrainTimedOut"], true, "{exited}");
            assert!(out.contains("complete"), "stdout: {out:?}");
            // timed from the shell's exit, not from the request: the spawn and the reply can be slow
            // on a loaded runner without saying anything about the drain (a hang is caught by the
            // 5s bound above, like Codex's IO_DRAIN_TIMEOUT_MS * 3 guard, exec_tests.rs:308)
            let shell_exit = std::fs::metadata(&marker).unwrap().modified().unwrap();
            // the marker is written before the shell exits, so process/exited cannot come earlier: a
            // reversed order is an error, not a zero (which would pass the bound below)
            let drained = exited_at.duration_since(shell_exit).unwrap_or_else(|e| {
                panic!("process/exited ({exited_at:?}) is earlier than the shell's exit marker ({shell_exit:?}): {e}")
            });
            assert!(
                drained < std::time::Duration::from_millis(400),
                "process/exited must share a single ~250ms deadline across stdout/stderr (two take >= 410ms \
                 from the shell's exit), took {drained:?}"
            );

            let child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            drop(cr);
            drop(cw);
            peer_task.await.unwrap();
            assert_eq!(proc_rpc::active_proc_count(), 0);

            #[cfg(unix)]
            assert_pid_terminated(child_pid, "lingering child must be terminated on peer disconnect").await;

            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_peer_disconnect_during_pipe_drain_terminates_lingering_descendant() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("in_flight_drain.pid");
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {"permissions": {"enabled": false}},
                    "peer": {"allow": ["process.spawn"]}
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init =
                call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);

            let cmd = format!("sleep 30 & echo $! > '{}'; echo complete", marker.display());
            let sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({"processHandle": "p-drain-dc", "command": ["sh", "-c", cmd], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");

            // Wait only for stdout delta ("complete") and disconnect immediately while pipe drain
            // (250ms) is still in flight, before process/exited arrives.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut out = String::new();
                loop {
                    let msg = next_msg(&mut cr, &mut pending).await;
                    if msg.get("method").and_then(J::as_str) == Some("process/outputDelta")
                        && msg["params"]["processHandle"] == "p-drain-dc"
                    {
                        let bytes = STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap();
                        out.push_str(&String::from_utf8_lossy(&bytes));
                        if out.contains("complete") {
                            break;
                        }
                    }
                }
            })
            .await
            .expect("expected stdout delta from spawned process");

            let child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            drop(cr);
            drop(cw);
            peer_task.await.unwrap();
            assert_eq!(proc_rpc::active_proc_count(), 0);

            #[cfg(unix)]
            assert_pid_terminated(
                child_pid,
                "lingering child must be terminated when peer disconnects during pipe drain",
            )
            .await;

            host.shutdown().await;
        })
        .await;
}

/// Regression test (cf. Codex `local_process.rs:2058`): when a lingering descendant exits
/// naturally while the peer remains connected and issues no further `process.*` RPC calls,
/// the connection-scoped background reaper must drop the `LingeringProcess` (both its `Tree`
/// and `_sandbox` / proxy guard) promptly rather than leaking until disconnect.
#[tokio::test]
async fn rpc_lingering_tree_reaped_naturally_without_further_rpc_calls() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("natural_exit.pid");
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {"permissions": {"enabled": false}},
                    "peer": {"allow": ["process.spawn"]}
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let peer_task = tokio::task::spawn_local(serve_peer(host.clone(), sr, sw, None));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init =
                call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);

            // Descendant outlives the root shell by ~800ms, then exits naturally.
            let cmd = format!("sleep 0.8 >/dev/null 2>&1 & echo $! > '{}'; echo complete", marker.display());
            let sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({"processHandle": "p-natural-reap", "command": ["sh", "-c", cmd], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");

            let exited = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let msg = next_msg(&mut cr, &mut pending).await;
                    if msg.get("method").and_then(J::as_str) == Some("process/exited")
                        && msg["params"]["processHandle"] == "p-natural-reap"
                    {
                        return msg["params"].clone();
                    }
                }
            })
            .await
            .expect("process/exited must arrive promptly");
            assert_eq!(exited["exitCode"], 0, "{exited}");
            assert_eq!(proc_rpc::active_proc_count(), 0);
            assert!(
                proc_rpc::active_lingering_tree_count() >= 1,
                "lingering tree + sandbox guard must be tracked while descendant is alive"
            );

            // Keep peer connected with zero further `process.*` calls; background reaper must
            // drop the lingering tree + sandbox guard shortly after the child exits.
            let reaped = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while proc_rpc::active_lingering_tree_count() > 0 {
                    // sleep-ok: poll until background lingering reaper drops exited tree
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await;
            assert!(reaped.is_ok(), "background reaper must drop lingering tree without further RPC calls");

            let child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            #[cfg(unix)]
            assert_pid_terminated(child_pid, "natural-exit lingering child must be terminated").await;

            drop(cr);
            drop(cw);
            peer_task.await.unwrap();
            host.shutdown().await;
        })
        .await;
}
