use super::*;

#[test]
fn rpc_session_resume_index_work_does_not_block_options_get_on_real_rpc_path() {
    if std::env::var_os("MARE_ISOLATED_TEST").is_none() {
        let home = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rpc::dispatch::tests::rpc_session_resume_index_work_does_not_block_options_get_on_real_rpc_path",
            ])
            .env("MARE_HOME", home.path())
            .env("MARE_ISOLATED_TEST", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "isolated child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        return;
    }

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let mare_home = std::path::PathBuf::from(std::env::var_os("MARE_HOME").expect("MARE_HOME must be set"));
    let isolated_sessions = mare_shared::paths::sessions_dir();
    assert!(isolated_sessions.starts_with(&mare_home), "{}", isolated_sessions.display());

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    let ws = mare_home.join("ws");
    let proj_dir = isolated_sessions.join("proj");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();
    let iso_path = proj_dir.join("2026-01-01T00-00-00_iso.jsonl");
    let iso_id = "isolated-sess-0001";
    std::fs::write(
        &iso_path,
        format!(
            "{}\n{}\n",
            json!({"type": "session", "version": mare_store::CURRENT_VERSION, "session_id": iso_id, "cwd": &ws}),
            json!({"type": "name", "name": "isolated-target"}),
        ),
    )
    .unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));

    local.block_on(&rt, async move {
        let host = Host::new(mare_host::HostOptions {
            cwd: ws.clone(),
            mode: mare_plugin::Mode::Print,
            config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
            load_init: false,
            project_trusted: false,
            args: json!({}),
            no_user_plugins: true,
        })
        .await
        .unwrap();

        {
            let lua = host.lua();
            let store: mlua::Table = lua.globals().get::<mlua::Table>("mare").unwrap().get("store").unwrap();
            let orig_read: mlua::Function = store.get("index_read").unwrap();
            let gate_entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let wrapper = mare_shared::lua::reg::test_async_fn(lua, move |lua, args: mlua::MultiValue| {
                    let orig = orig_read.clone();
                    let entered_tx = entered_tx.clone();
                    let release_rx = release_rx.clone();
                    let first = !gate_entered.swap(true, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        let _ = &lua;
                        if first {
                            tokio::task::spawn_blocking(move || {
                                let _ = entered_tx.send(());
                                let _ = release_rx.lock().unwrap().recv();
                            })
                            .await
                            .unwrap();
                        }
                        orig.call_async::<mlua::MultiValue>(args).await
                    }
                })
                .unwrap();
            store.set("index_read", wrapper).unwrap();
        }

        let (crate::rpc::rpc_harness::TestRpc { server: server_task, mut cr, mut cw, .. }, shutdown_tx) =
            crate::rpc::rpc_harness::TestRpc::connect_with_shutdown(host.clone(), true);

        // Drive the client from a separate OS thread with bounded timeouts so a blocked
        // single-threaded server LocalSet fails promptly instead of hanging.
        let (client_done_tx, client_done_rx) = tokio::sync::oneshot::channel::<()>();
        let client_thread = std::thread::spawn(move || {
            let crt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            crt.block_on(async move {
                let mut line = String::new();

                cw.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version": "3.0", "capabilities":{}}}"#)
                    .await
                    .unwrap();
                cw.write_all(b"\n").await.unwrap();
                cw.flush().await.unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), cr.read_line(&mut line))
                    .await
                    .expect("initialize timeout")
                    .unwrap();
                let init_resp: J = serde_json::from_str(&line).unwrap();
                let init_sid = init_resp["result"]["session"]["session_id"].as_str().unwrap().to_owned();

                // Start session.load; it must enter spawn_blocking(load_index_for_query)
                // against the isolated session root.
                cw.write_all(
                    br#"{"jsonrpc":"2.0","id":2,"method":"session.load","params":{"session_id":"isolated-target"}}"#,
                )
                .await
                .unwrap();
                cw.write_all(b"\n").await.unwrap();
                cw.flush().await.unwrap();

                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("session.load did not enter index work");

                // While session.load's index work is held, options.get must still respond.
                let opt_req = json!({"jsonrpc":"2.0","id":3,"method":"options.get","params":{"session_id":init_sid}});
                cw.write_all(format!("{opt_req}\n").as_bytes()).await.unwrap();
                cw.flush().await.unwrap();

                line.clear();
                tokio::time::timeout(std::time::Duration::from_secs(5), cr.read_line(&mut line))
                    .await
                    .expect("options.get blocked while session.load index work was held")
                    .unwrap();
                let opt_resp: J = serde_json::from_str(&line).unwrap();
                assert_eq!(opt_resp["id"], 3, "{opt_resp}");
                assert!(opt_resp["result"].is_object(), "{opt_resp}");

                // Release session.load and verify it actually indexed and resolved the
                // isolated session (skipping any session/switch-completed event notifications).
                release_tx.send(()).unwrap();
                let res_resp: J = loop {
                    line.clear();
                    tokio::time::timeout(std::time::Duration::from_secs(5), cr.read_line(&mut line))
                        .await
                        .expect("session.load did not finish after release")
                        .unwrap();
                    let v: J = serde_json::from_str(&line).unwrap();
                    if v.get("id").is_some() {
                        break v;
                    }
                };
                assert_eq!(res_resp["id"], 2, "{res_resp}");
                assert_eq!(res_resp["result"]["session_id"], iso_id, "{res_resp}");
            });
            let _ = client_done_tx.send(());
        });

        let _ = client_done_rx.await;
        client_thread.join().unwrap();
        assert!(isolated_sessions.join(mare_store::index::DB_NAME).is_file());
        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        host.shutdown().await;
    });
}

/// Session-scoped RPC methods must require an explicit `session_id` and return `invalid_arguments`
/// when it is omitted rather than silently falling back to a default session.
#[tokio::test]
async fn session_scoped_methods_require_session_id() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = crate::HOST_TEST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({ "model": "faux/echo", "plugins": { "permissions": { "enabled": false } } }),
                load_init: false,
                project_trusted: true,
                args: json!({}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (crate::rpc::rpc_harness::TestRpc { server: server_task, mut cr, mut cw, .. }, shutdown_tx) =
                crate::rpc::rpc_harness::TestRpc::connect_with_shutdown(host.clone(), true);

            async fn send_and_read(
                cw: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
                cr: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
                id: i64,
                method: &str,
                params: J,
            ) -> J {
                let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
                cw.write_all(format!("{req}\n").as_bytes()).await.unwrap();
                cw.flush().await.unwrap();
                loop {
                    let mut line = String::new();
                    tokio::time::timeout(std::time::Duration::from_secs(5), cr.read_line(&mut line))
                        .await
                        .expect("rpc reply timeout")
                        .unwrap();
                    let v: J = serde_json::from_str(&line).unwrap();
                    if v["id"] == id {
                        return v;
                    }
                }
            }

            let init = send_and_read(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({ "protocol_version": mare_protocol::PROTOCOL_VERSION, "capabilities": { "callbacks": true, "ui": true } }),
            )
            .await;
            assert!(init["error"].is_null(), "{init}");
            let active_sid = init["result"]["session"]["session_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .expect("host must have an active default session to prove no fallback occurs")
                .to_owned();
            let ok_opts = send_and_read(&mut cw, &mut cr, 90, "options.get", json!({ "session_id": active_sid })).await;
            assert!(ok_opts["error"].is_null(), "explicit session_id must succeed on active host: {ok_opts}");

            // Protocol and contract methods that must reject missing `session_id` with `invalid_arguments`.
            let cases: &[(&str, J)] = &[
                ("options.get", json!({})),
                ("options.set", json!({ "values": { "model": "faux/echo" } })),
                ("ui.attach", json!({})),
                ("ui.detach", json!({})),
                ("session.rewind", json!({})),
                ("session.rewind", json!({ "before_item_id": "nonexistent" })),
                ("hooks.subscribe", json!({ "event": "status/changed", "callbacks": ["handle"] })),
                ("events.subscribe", json!({})),
            ];

            let mut failures = Vec::new();
            for (idx, (method, params)) in cases.iter().enumerate() {
                let resp = send_and_read(&mut cw, &mut cr, (idx + 2) as i64, method, params.clone()).await;
                let code = resp["error"]["data"]["code"].as_str();
                if code != Some("invalid_arguments") {
                    failures.push(format!("{method}: expected error.data.code == \"invalid_arguments\", got {resp}"));
                }
            }

            let _ = shutdown_tx.send(());
            let _ = server_task.await;
            host.shutdown().await;

            assert!(
                failures.is_empty(),
                "session-scoped methods accepted missing session_id:\n{}",
                failures.join("\n")
            );
        })
        .await;
}

#[tokio::test]
async fn workspace_host_methods_work_from_lua_and_wire_bridge() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = crate::rpc::rpc_harness::HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            // 1. Lua caller invokes `workspace:get()` and `workspace:set_trust(true, false)` via the host service.
            let ws_svc = host.kernel.service("workspace").expect("workspace service must be registered");
            let get_lua: mlua::Function = host
                .lua()
                .load(
                    r#"
                    local ws = ...
                    local before = ws:get()
                    assert(type(before.root) == "string" and #before.root > 0, "root missing")
                    assert(before.trusted == false, "expected initially untrusted")
                    assert(type(before.dirs) == "table", "dirs must be a table")
                    ws:set_trust(true, false)
                    local after = ws:get()
                    assert(after.trusted == true, "expected trusted after set_trust")
                    ws:set_trust(false, false)
                    return after.root
                    "#,
                )
                .into_function()
                .unwrap();
            let lua_root: String = get_lua.call_async(ws_svc).await.expect("Lua workspace host methods failed");

            // 2. Wire RPC caller invokes `workspace.get` and `workspace.set_trust` via the generic Scope::Workspace bridge.
            let mut rpc = crate::rpc::rpc_harness::TestRpc::connect(host.clone());
            let init = rpc.call_id(1, "initialize", json!({ "protocol_version": "3.0" })).await;
            assert!(init.get("error").is_none(), "{init}");
            let got = rpc.call_id(2, "workspace.get", json!({ "cwd": dir.path().to_string_lossy() })).await;
            assert!(got.get("error").is_none(), "{got}");
            assert_eq!(got["result"]["root"], lua_root, "{got}");
            assert_eq!(got["result"]["trusted"], false, "{got}");
            assert!(got["result"]["dirs"].is_array(), "{got}");

            let set = rpc
                .call_id(
                    3,
                    "workspace.set_trust",
                    json!({ "cwd": dir.path().to_string_lossy(), "trusted": true, "save": false }),
                )
                .await;
            assert!(set.get("error").is_none(), "{set}");
            let got2 = rpc.call_id(4, "workspace.get", json!({ "cwd": dir.path().to_string_lossy() })).await;
            assert_eq!(got2["result"]["trusted"], true, "{got2}");

            let server = rpc.disconnect();
            server.await.unwrap();
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn empty_params_methods_reject_invalid_params_without_shutting_down() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = crate::rpc::rpc_harness::HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            let mut rpc = crate::rpc::rpc_harness::TestRpc::connect(host.clone());
            let init = rpc.call_id(1, "initialize", json!({ "protocol_version": "3.0" })).await;
            assert!(init.get("error").is_none(), "{init}");

            let mut next_id = 2u64;
            for method in [methods::SHUTDOWN, methods::PEER_INFO, methods::FLAGS_LIST] {
                for bad_params in [json!({ "unexpected": 1 }), json!([1]), json!("bad")] {
                    let resp = rpc.call_id(next_id, method, bad_params).await;
                    next_id += 1;
                    assert_eq!(resp["error"]["code"], json!(-32602), "expected -32602 for {method}: {resp}");
                }
            }

            // Connection must remain open and healthy after failed `shutdown` attempts.
            let peer = rpc.call_id(next_id, methods::PEER_INFO, json!({})).await;
            next_id += 1;
            assert!(peer.get("error").is_none(), "peer.info should succeed with empty object: {peer}");
            let flags = rpc.call_id(next_id, methods::FLAGS_LIST, json!(null)).await;
            next_id += 1;
            assert!(flags.get("error").is_none(), "flags.list should succeed with null: {flags}");

            let shutdown = rpc.call_id(next_id, methods::SHUTDOWN, json!({})).await;
            assert!(shutdown.get("error").is_none(), "valid shutdown failed: {shutdown}");

            let server = rpc.disconnect();
            server.await.unwrap();
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_latency_p95_p99_stays_low_during_index_storage_and_trust_activity() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = crate::rpc::rpc_harness::HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": { "permissions": { "enabled": false } }
                }),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: false,
            })
            .await
            .unwrap();

            let mut rpc = crate::rpc::rpc_harness::TestRpc::connect(host.clone());
            let init = rpc.call_id(1, "initialize", json!({ "protocol_version": "3.0" })).await;
            assert!(init.get("error").is_none(), "{init}");

            // Drive continuous store open_async/append/close_async, index_notice_async,
            // state.set_async, and trust persistence on the host LocalSet while measuring
            // both RPC roundtrip latencies and LocalSet input-path responsiveness.
            let stop = std::rc::Rc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_lua = std::rc::Rc::clone(&stop);
            let bg_iters = std::rc::Rc::new(std::sync::atomic::AtomicUsize::new(0));
            let bg_iters_task = std::rc::Rc::clone(&bg_iters);
            let bg_host = host.clone();
            let bg_task = tokio::task::spawn_local(async move {
                let sess_path = mare_shared::paths::sessions_dir().join("lat-probe.jsonl");
                std::fs::create_dir_all(sess_path.parent().unwrap()).unwrap();
                {
                    let mut init_f = mare_store::SessionFile::create_new(&sess_path).unwrap();
                    init_f
                        .append(
                            &json!({
                                "type": "session",
                                "version": mare_store::CURRENT_VERSION,
                                "session_id": "lat-probe",
                                "cwd": dir.path().to_string_lossy(),
                                "created_at_ms": 1
                            }),
                            true,
                        )
                        .unwrap();
                }
                let ws_svc = bg_host.kernel.service("workspace").expect("workspace service");
                let script: mlua::Function = bg_host
                    .lua()
                    .load(
                        r#"
                        local path, ws, iter = ...
                        local _ = mare.store.index_notice_async()
                        mare.state.set_async('latency_iter', iter)
                        local f = mare.store.open_async(path, { auxiliary = true })
                        f:append_batch_async({ { type = 'custom', kind = 'probe', data = { i = iter } } }, { sync = true })
                        f:close_async()
                        -- Keep `trusted = true` so every iteration still exercises `save_trust_async`
                        -- (disk write + fsync on spawn_blocking) without triggering full Lua plugin reloads.
                        ws:set_trust(true, true)
                        "#,
                    )
                    .into_function()
                    .unwrap();
                let mut iter = 0usize;
                while !stop_lua.load(std::sync::atomic::Ordering::Relaxed) {
                    iter += 1;
                    script
                        .call_async::<()>((sess_path.to_string_lossy().into_owned(), ws_svc.clone(), iter))
                        .await
                        .expect("background Lua storage/index/trust iteration failed");
                    bg_iters_task.store(iter, std::sync::atomic::Ordering::Release);
                    tokio::task::yield_now().await;
                }
            });

            // Synchronize with the background loop so latency sampling strictly overlaps live load.
            let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while bg_iters.load(std::sync::atomic::Ordering::Acquire) < 1 {
                assert!(
                    std::time::Instant::now() < ready_deadline,
                    "background storage/index/trust loop never completed its warmup iteration"
                );
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let iters_before = bg_iters.load(std::sync::atomic::Ordering::Acquire);

            let input_dispatch_fn: mlua::Function = host
                .lua()
                .load("local seq = ...; return seq")
                .into_function()
                .unwrap();

            // Deterministic non-blocking proof (no wall-clock bound): hold `open_async` on a gate
            // and require RPC `flags.list` and LocalSet Lua dispatch to complete while it is held.
            #[cfg(debug_assertions)]
            {
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
                impl Drop for ReleaseOnDrop {
                    fn drop(&mut self) {
                        if let Some(tx) = self.0.take() {
                            let _ = tx.send(());
                        }
                    }
                }
                let mut _release = ReleaseOnDrop(Some(release_tx));
                mare_binding::store::before_open_async(move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                });
                tokio::time::timeout(std::time::Duration::from_secs(15), entered_rx)
                    .await
                    .expect("background loop never entered gated open_async")
                    .expect("open_async gate sender dropped");
                let gated_rpc = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    rpc.call_id(9, methods::FLAGS_LIST, json!({})),
                )
                .await
                .expect("flags.list blocked while open_async was held");
                assert!(gated_rpc.get("error").is_none(), "flags.list failed while gated: {gated_rpc}");
                let (wake_tx, wake_rx) = tokio::sync::oneshot::channel::<usize>();
                tokio::task::spawn_local(async move {
                    let _ = wake_tx.send(42);
                });
                let echoed: usize = tokio::time::timeout(std::time::Duration::from_secs(15), async {
                    let seq = wake_rx.await.unwrap();
                    input_dispatch_fn.call_async(seq).await.unwrap()
                })
                .await
                .expect("LocalSet dispatch blocked while open_async was held");
                assert_eq!(echoed, 42);
                drop(_release);
            }

            const SAMPLES: usize = 100;
            let mut rpc_latencies_us = Vec::with_capacity(SAMPLES);
            let mut local_latencies_us = Vec::with_capacity(SAMPLES);
            for i in 0..SAMPLES {
                let rpc_start = std::time::Instant::now();
                let resp = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    rpc.call_id(10 + i as u64, methods::FLAGS_LIST, json!({})),
                )
                .await
                .unwrap_or_else(|_| panic!("flags.list timed out during background load at sample {i}"));
                assert!(resp.get("error").is_none(), "flags.list failed: {resp}");
                rpc_latencies_us.push(rpc_start.elapsed().as_micros());

                // Measure LocalSet input-path responsiveness (local task wake + lightweight Lua dispatch).
                let local_start = std::time::Instant::now();
                let (wake_tx, wake_rx) = tokio::sync::oneshot::channel::<usize>();
                tokio::task::spawn_local(async move {
                    let _ = wake_tx.send(i);
                });
                let seq = wake_rx.await.unwrap();
                let echoed: usize = input_dispatch_fn.call_async(seq).await.unwrap();
                assert_eq!(echoed, i);
                local_latencies_us.push(local_start.elapsed().as_micros());

                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }

            let iters_after = bg_iters.load(std::sync::atomic::Ordering::Acquire);
            assert!(
                iters_after > iters_before,
                "expected background loop to progress during sampling (before={iters_before}, after={iters_after})"
            );

            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            bg_task.await.unwrap();

            rpc_latencies_us.sort_unstable();
            local_latencies_us.sort_unstable();
            let pct = |samples: &[u128], p: usize| -> u128 {
                let idx = (samples.len() * p / 100).min(samples.len() - 1);
                samples[idx]
            };
            let (rpc_p50, rpc_p95, rpc_p99, rpc_max) = (
                pct(&rpc_latencies_us, 50),
                pct(&rpc_latencies_us, 95),
                pct(&rpc_latencies_us, 99),
                *rpc_latencies_us.last().unwrap(),
            );
            let (loc_p50, loc_p95, loc_p99, loc_max) = (
                pct(&local_latencies_us, 50),
                pct(&local_latencies_us, 95),
                pct(&local_latencies_us, 99),
                *local_latencies_us.last().unwrap(),
            );
            eprintln!(
                "rpc latency under load (n={SAMPLES}, bg_iters={}..{}, us): p50={rpc_p50} p95={rpc_p95} p99={rpc_p99} max={rpc_max}",
                iters_before, iters_after
            );
            eprintln!(
                "localset input latency under load (n={SAMPLES}, us): p50={loc_p50} p95={loc_p95} p99={loc_p99} max={loc_max}"
            );

            let server = rpc.disconnect();
            server.await.unwrap();
            host.shutdown().await;
        })
        .await;
}
