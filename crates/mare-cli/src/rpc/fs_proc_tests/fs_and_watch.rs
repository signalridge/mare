use super::*;

#[tokio::test]
async fn rpc_initialize_advertises_watch_and_process_capabilities() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let host = make_rpc_host(
                ws.path(),
                json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                false,
                true,
            )
            .await;

            let (mut cw, mut cr, server_task, init) = open_rpc_session(&host, true, json!({})).await;
            assert_eq!(init["result"]["protocol_version"], proto::PROTOCOL_VERSION);
            let methods: Vec<&str> =
                init["result"]["capabilities"]["methods"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            for m in ["fs.read", "fs.write", "fs.list", "fs.stat", "fs.watch"] {
                assert!(methods.contains(&m), "missing {m} in {methods:?}");
            }
            for removed in [
                "fs.unwatch",
                "services.call",
                "services.unregister",
                "providers.unregister",
                "tools.unregister",
                "web.unregister",
                "peer.idle_subscribe",
                "peer.idle_unsubscribe",
            ] {
                assert!(!methods.contains(&removed), "{removed} must not be advertised in RPC capabilities");
                let rej = call_rpc(&mut cw, &mut cr, 91, removed, json!({})).await;
                assert_eq!(rej["error"]["code"], codes::METHOD_NOT_FOUND, "{removed}: {rej}");
            }
            // proc.* and legacy process.* must never be exposed over remote RPC (expose = "lua" only).
            for denied in ["proc.spawn", "proc.write", "proc.resize", "proc.kill", "process.spawn"] {
                assert!(!methods.contains(&denied), "{denied} must not be advertised in RPC capabilities");
                let rej = call_rpc(&mut cw, &mut cr, 90, denied, json!({})).await;
                assert_eq!(rej["error"]["code"], codes::METHOD_NOT_FOUND, "{denied}: {rej}");
            }

            close_rpc_session(cw, cr, server_task).await;
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_fs_write_preserves_snapshot_journal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let journal = tempfile::tempdir().unwrap();
            let target = ws.path().join("tracked.txt");
            let tool_target = ws.path().join("tool-tracked.txt");
            std::fs::write(&target, "before-v1").unwrap();
            std::fs::write(&tool_target, "tool-before").unwrap();

            let host = test_host(ws.path()).await;
            set_lua_sandbox(
                &host,
                r#"{ level = "workspace-write", exclude_slash_tmp = true, exclude_tmpdir_env_var = true }"#,
            );

            let j_path = journal.path().to_string_lossy().into_owned();
            host.lua()
                .load(
                    r#"local dir = ...
                    mare.snapshot.configure({ dir = dir })
                    assert(mare.snapshot.begin_turn("turn-rpc-1"))"#,
                )
                .call::<()>(j_path)
                .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                .await;
            let wr = call_rpc(
                &mut cw,
                &mut cr,
                2,
                "fs.write",
                json!({"path": "tracked.txt", "data_base64": STANDARD.encode(b"after-v2"), "atomic": true}),
            )
            .await;
            assert!(wr.get("error").is_none(), "{wr}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "after-v2");

            let written: bool = host
                .lua()
                .load(
                    r#"return mare.exec.run({ tool = "snapshot-probe", tool_call_id = "tool-call-1" }, function()
                        return mare.fs.write("tool-tracked.txt", "tool-after", { capture_snapshot = true })
                    end)"#,
                )
                .eval_async()
                .await
                .unwrap();
            assert!(written);
            let index = std::fs::read_to_string(journal.path().join("index.jsonl")).unwrap();
            let records: Vec<J> = index.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            for (path, call) in [(&target, "rpc.fs.write"), (&tool_target, "tool-call-1")] {
                let entry = records
                    .iter()
                    .find(|entry| entry["path"] == path.to_string_lossy().as_ref() && entry.get("before").is_some())
                    .unwrap_or_else(|| panic!("missing snapshot for {}: {records:?}", path.display()));
                assert_eq!(entry["call"], call, "snapshot attribution: {entry}");
            }

            let restored: Vec<String> = host
                .lua()
                .load(
                    r#"local res = mare.snapshot.restore("turn-rpc-1")
                    mare.snapshot.configure(nil)
                    return res.restored"#,
                )
                .call_async(())
                .await
                .unwrap();
            assert!(!restored.is_empty(), "snapshot restore did not restore tracked file");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "before-v1");
            assert_eq!(std::fs::read_to_string(&tool_target).unwrap(), "tool-before");

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_fs_watch_emits_filtered_changes_and_unwatch_stops_them() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            std::fs::write(ws.path().join("visible.txt"), "init").unwrap();
            std::fs::write(ws.path().join("secret.txt"), "hidden").unwrap();

            let host = test_host(ws.path()).await;
            set_lua_sandbox(
                &host,
                r#"{ level = "workspace-write", deny_read = { "secret.txt" }, accept_partial = { "fs_deny_read" } }"#,
            );

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                .await;
            let watch = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "."})).await;
            let watch_id = watch["result"]["registration_id"].as_str().unwrap().to_string();

            // Write a denied file on disk + a visible file via RPC; only visible.txt may be reported.
            std::fs::write(ws.path().join("secret.txt"), "changed-secret").unwrap();
            let mut buf = Vec::new();
            let wr = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                3,
                "fs.write",
                json!({"path": "visible.txt", "data_base64": STANDARD.encode(b"updated")}),
                &mut buf,
            )
            .await;
            assert!(wr.get("error").is_none(), "{wr}");

            let changed = next_notification_with_buf(&mut cr, "fs/changed", &mut buf).await;
            assert_eq!(changed["watch_id"], watch_id);
            let paths: Vec<&str> = changed["changed_paths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| p.ends_with("visible.txt")), "{paths:?}");
            assert!(!paths.iter().any(|p| p.ends_with("secret.txt")), "deny_read leaked in fs/changed: {paths:?}");

            let unwatch =
                call_rpc(&mut cw, &mut cr, 4, "registrations.release", json!({"registration_id": watch_id})).await;
            assert_eq!(unwatch["result"], json!({}), "{unwatch}");

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_fs_watch_tracks_git_and_dynamic_policy_changes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(ws.path().join(".git")).unwrap();
            std::fs::write(ws.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(ws.path().join(".git/secret"), "token").unwrap();
            std::fs::write(ws.path().join("guarded.txt"), "initial").unwrap();
            std::fs::write(ws.path().join("trigger.txt"), "initial").unwrap();

            let host = test_host(ws.path()).await;
            set_lua_sandbox(&host, r#"{ level = "workspace-write", deny_read = { ".git/secret", "guarded.txt" }, accept_partial = { "fs_deny_read" } }"#);

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}})).await;
            let watch = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "."})).await;
            let watch_id = watch["result"]["registration_id"].as_str().unwrap().to_string();

            // 1. Readable .git/HEAD changes are reported; denied .git/secret is filtered.
            std::fs::write(ws.path().join(".git/secret"), "changed-token").unwrap();
            std::fs::write(ws.path().join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
            let changed = next_notification(&mut cr, "fs/changed").await;
            assert_eq!(changed["watch_id"], watch_id);
            let paths: Vec<&str> = changed["changed_paths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| std::path::Path::new(p).ends_with(".git/HEAD")), "{paths:?}");
            assert!(!paths.iter().any(|p| std::path::Path::new(p).ends_with(".git/secret")), "{paths:?}");

            // 2. Relaxing policy reveals guarded.txt on next poll.
            set_lua_sandbox(&host, r#"{ level = "workspace-write", deny_read = { ".git/secret" }, accept_partial = { "fs_deny_read" } }"#);
            let revealed = next_notification(&mut cr, "fs/changed").await;
            let paths: Vec<&str> = revealed["changed_paths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| p.ends_with("guarded.txt")), "{paths:?}");

            // 3. Tightening policy suppresses subsequent edits to trigger.txt without emitting
            // newly forbidden paths as `"removed"` diff events.
            set_lua_sandbox(&host, r#"{ level = "workspace-write", deny_read = { ".git/secret", "trigger.txt" }, accept_partial = { "fs_deny_read" } }"#);
            tokio::time::sleep(Duration::from_millis(150)).await;

            std::fs::write(ws.path().join("trigger.txt"), "edited-while-denied").unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut buf = Vec::new();
            let wr = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                3,
                "fs.write",
                json!({"path": "guarded.txt", "data_base64": STANDARD.encode(b"after-deny")}),
                &mut buf,
            )
            .await;
            assert!(wr.get("error").is_none(), "{wr}");
            loop {
                let after_deny = next_notification_with_buf(&mut cr, "fs/changed", &mut buf).await;
                let paths: Vec<&str> =
                    after_deny["changed_paths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
                assert!(!paths.iter().any(|p| p.ends_with("trigger.txt")), "denied edit or removal leaked: {paths:?}");
                if paths.iter().any(|p| p.ends_with("guarded.txt")) {
                    break;
                }
            }

            let _ = call_rpc(&mut cw, &mut cr, 4, "registrations.release", json!({"registration_id": watch_id})).await;
            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_fs_watch_signals_truncation_over_max_entries() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let big = ws.path().join("big");
            let growing = ws.path().join("growing");
            std::fs::create_dir_all(&big).unwrap();
            std::fs::create_dir_all(&growing).unwrap();
            for i in 0..8200 {
                std::fs::write(big.join(format!("f_{i:04}.txt")), "").unwrap();
            }
            for i in 0..8190 {
                std::fs::write(growing.join(format!("g_{i:04}.txt")), "").unwrap();
            }

            let host = test_host(ws.path()).await;

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                .await;

            // 1. Initial snapshot >8192 entries reports truncated: true via fs/changed.
            let watch_big = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "big"})).await;
            let big_id = watch_big["result"]["registration_id"].as_str().unwrap().to_string();
            loop {
                let note = next_notification(&mut cr, "fs/changed").await;
                if note["watch_id"] == big_id && note.get("truncated").and_then(J::as_bool) == Some(true) {
                    break;
                }
            }
            let _ = call_rpc(&mut cw, &mut cr, 3, "registrations.release", json!({"registration_id": big_id})).await;

            // 2. Growing past 8192 entries during watch signals truncated: true on fs/changed.
            let watch_grow = call_rpc(&mut cw, &mut cr, 4, "fs.watch", json!({"path": "growing"})).await;
            let grow_id = watch_grow["result"]["registration_id"].as_str().unwrap().to_string();
            for i in 8190..8200 {
                std::fs::write(growing.join(format!("g_{i:04}.txt")), "").unwrap();
            }
            loop {
                let note = next_notification(&mut cr, "fs/changed").await;
                if note["watch_id"] == grow_id && note.get("truncated").and_then(J::as_bool) == Some(true) {
                    break;
                }
            }
            let _ = call_rpc(&mut cw, &mut cr, 5, "registrations.release", json!({"registration_id": grow_id})).await;

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_fs_watch_cleans_up_on_disconnect() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            std::fs::write(ws.path().join("a.txt"), "1").unwrap();

            let host = test_host(ws.path()).await;

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                .await;
            let watch = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "."})).await;
            assert!(watch.get("error").is_none(), "{watch}");
            assert_eq!(mare_binding::fs::active_watch_count(), 1);

            std::fs::write(ws.path().join("a.txt"), "2").unwrap();
            let changed = next_notification(&mut cr, "fs/changed").await;
            assert_eq!(changed["watch_id"], watch["result"]["registration_id"]);

            // Disconnect without calling registrations.release; watch task must be aborted and reaped.
            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(mare_binding::fs::active_watch_count(), 0, "watch task must be gone after disconnect");
            host.shutdown().await;
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn rpc_fs_watch_reports_unreadable_dir_and_does_not_claim_untruncated() {
    use std::os::unix::fs::PermissionsExt as _;

    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let unreadable = ws.path().join("unreadable");
            std::fs::create_dir_all(&unreadable).unwrap();
            std::fs::write(unreadable.join("hidden.txt"), "secret").unwrap();
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o111)).unwrap();

            let parent = ws.path().join("parent");
            let sub = parent.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("ok.txt"), "ok").unwrap();

            let host = test_host(ws.path()).await;

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                .await;

            // 1. Direct fs.watch on an unreadable 0111 directory must fail with an error.
            let direct = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "unreadable"})).await;
            assert!(direct.get("error").is_some(), "unreadable root must not succeed: {direct}");

            // 2. Watching "." containing a 0111 subdirectory must emit fs/changed with truncated: true.
            let root_watch = call_rpc(&mut cw, &mut cr, 3, "fs.watch", json!({"path": "."})).await;
            assert!(root_watch.get("error").is_none(), "{root_watch}");
            let root_id = root_watch["result"]["registration_id"].as_str().unwrap().to_string();
            loop {
                let note = next_notification(&mut cr, "fs/changed").await;
                if note["watch_id"] == root_id && note.get("truncated").and_then(J::as_bool) == Some(true) {
                    break;
                }
            }
            let _ = call_rpc(&mut cw, &mut cr, 4, "registrations.release", json!({"registration_id": root_id})).await;

            // 3. A subdirectory becoming 0111 during watch emits fs/changed with truncated: true.
            let parent_watch = call_rpc(&mut cw, &mut cr, 5, "fs.watch", json!({"path": "parent"})).await;
            assert!(parent_watch["result"].get("truncated").is_none(), "{parent_watch}");
            let parent_id = parent_watch["result"]["registration_id"].as_str().unwrap().to_string();
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o111)).unwrap();
            loop {
                let note = next_notification(&mut cr, "fs/changed").await;
                if note["watch_id"] == parent_id && note.get("truncated").and_then(J::as_bool) == Some(true) {
                    break;
                }
            }

            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(mare_binding::fs::active_watch_count(), 0);
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_fs_watch_on_second_session_works_after_prior_connection_shifts_fiber_uid() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws1 = tempfile::tempdir().unwrap();
            let ws2 = tempfile::tempdir().unwrap();
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let rpc = RpcRuntime::new(manager, opts, rt1.host.clone(), Some(rt1.session_id.clone()), false);

            // 1. Connection C1 connects to S1 (consuming S1's initial fiber uid) and disconnects.
            let (c1, s1_srv) = tokio::io::duplex(65536);
            let (sr1, sw1) = tokio::io::split(s1_srv);
            let t1 = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr1,
                sw1,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr1, mut cw1) = tokio::io::split(c1);
            let mut cr1 = BufReader::new(cr1);
            let init1 =
                call_rpc(&mut cw1, &mut cr1, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                    .await;
            assert!(init1.get("error").is_none(), "{init1}");
            drop((cw1, cr1));
            tokio::time::timeout(Duration::from_secs(5), t1).await.unwrap().unwrap();

            // 2. Connection C2 connects to S1 (getting shifted fiber uid U+1 on S1), then creates
            //    a fresh session S2 (new Lua VM where C2 gets fiber uid U) and watches S2's cwd.
            let (c2, s2_srv) = tokio::io::duplex(65536);
            let (sr2, sw2) = tokio::io::split(s2_srv);
            let t2 = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(c2);
            let mut cr2 = BufReader::new(cr2);
            let init2 =
                call_rpc(&mut cw2, &mut cr2, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                    .await;
            assert!(init2.get("error").is_none(), "{init2}");

            let created =
                call_rpc(&mut cw2, &mut cr2, 2, "session.create", json!({"cwd": ws2.path().to_string_lossy()})).await;
            assert!(created.get("error").is_none(), "{created}");
            let _s2 = created["result"]["session_id"].as_str().unwrap().to_string();

            let watch = call_rpc(&mut cw2, &mut cr2, 3, "fs.watch", json!({"path": "."})).await;
            assert!(watch.get("error").is_none(), "{watch}");
            let watch_id = watch["result"]["registration_id"].as_str().unwrap().to_string();

            std::fs::write(ws2.path().join("hello.txt"), "changed").unwrap();
            let note = tokio::time::timeout(Duration::from_secs(3), next_notification(&mut cr2, "fs/changed"))
                .await
                .expect("fs/changed on second session must not be dropped due to stale Conn.fiber_uid");
            assert_eq!(note["watch_id"], watch_id, "{note}");

            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), t2).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn fs_watch_truncated_initial_notification_follows_reply_and_lua_receives_registration_id() {
    let ws = tempfile::tempdir().unwrap();
    for i in 0..8200 {
        std::fs::write(ws.path().join(format!("f_{i:04}.txt")), "").unwrap();
    }
    std::fs::create_dir_all(ws.path().join(".mare/plugins/fs_watch_probe")).unwrap();
    std::fs::write(
        ws.path().join(".mare/plugins/fs_watch_probe/init.lua"),
        r#"return {
            name = "fs_watch_probe",
            inject = { "fs", "bus" },
            apply = function(c)
                mare._watch_probe = function()
                    local seen = nil
                    local unsub = c:on("fs/watch-event", function(ev)
                        if ev and ev.watch_id then seen = ev end
                    end)
                    local dispose, reg_id = c.fs:watch(".")
                    assert(type(dispose) == "function", "expected disposer function")
                    assert(type(reg_id) == "string" and #reg_id > 0, "expected registration_id string")
                    mare._watch_poll = function()
                        if not seen then return nil end
                        return seen.watch_id, seen.truncated == true
                    end
                    mare._watch_cleanup = function()
                        dispose()
                        unsub()
                    end
                    return reg_id
                end
            end,
        }"#,
    )
    .unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: true,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: false,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let host = rt.host.clone();

            // 1. In-process Lua caller `ctx.fs:watch(path)` receives `(dispose, registration_id)`
            // matching `fs/watch-event` (`watch_id == registration_id`).
            let lua = host.lua();
            let lua_reg_id: String = lua.load("return mare._watch_probe()").eval_async().await.unwrap();
            let mut seen_pair: Option<(String, bool)> = None;
            for _ in 0..50 {
                let (w_id, trunc): (Option<String>, Option<bool>) =
                    lua.load("return mare._watch_poll()").eval().unwrap();
                if let (Some(w_id), Some(trunc)) = (w_id, trunc) {
                    seen_pair = Some((w_id, trunc));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            lua.load("mare._watch_cleanup()").eval_async::<()>().await.unwrap();
            let (event_watch_id, event_truncated) = seen_pair.expect("expected initial truncated fs/watch-event");
            assert!(event_truncated, "expected truncated=true");
            assert_eq!(lua_reg_id, event_watch_id);

            // 2. RPC `fs.watch` on truncated tree must deliver reply FIRST, then `fs/changed`
            // carrying `watch_id == registration_id` and `truncated == true`.
            let rpc = RpcRuntime::new(manager, opts, host, Some(rt.session_id.clone()), false);
            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init =
                call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                    .await;
            assert!(init.get("error").is_none(), "{init}");

            let req = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "fs.watch",
                "params": { "path": "." },
            }))
            .unwrap();
            cw.write_all(format!("{req}\n").as_bytes()).await.unwrap();
            cw.flush().await.unwrap();

            let mut reply_id: Option<String> = None;
            let mut saw_note: Option<J> = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let mut line = String::new();
                let n = tokio::time::timeout(Duration::from_secs(2), cr.read_line(&mut line)).await.unwrap().unwrap();
                assert!(n > 0, "unexpected EOF waiting for fs.watch reply and notification");
                let msg: J = serde_json::from_str(line.trim()).unwrap();
                if msg.get("id") == Some(&json!(2)) {
                    assert!(saw_note.is_none(), "fs/changed notification arrived before fs.watch reply: {saw_note:?}");
                    assert!(msg.get("error").is_none(), "{msg}");
                    reply_id = msg["result"]["registration_id"].as_str().map(str::to_string);
                } else if msg.get("method") == Some(&json!("fs/changed")) {
                    saw_note = Some(msg["params"].clone());
                    break;
                }
            }
            let reply_id = reply_id.expect("missing fs.watch reply");
            let saw_note = saw_note.expect("missing initial truncated fs/changed notification");
            assert_eq!(saw_note["watch_id"], reply_id);
            assert_eq!(saw_note["truncated"], json!(true));

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn fs_watch_lifecycle_barriers_init_cancellation_and_undelivered_cleanup() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("probe.txt"), "").unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let host = rt.host.clone();
            let rpc = RpcRuntime::new(manager, opts, host.clone(), Some(rt.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init =
                call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                    .await;
            assert!(init.get("error").is_none(), "{init}");

            let baseline_watches = mare_binding::fs::active_watch_count();

            // 1. Deterministic post-create/pre-commit barrier + init abort:
            // Wrap `mare.fs.watch` to emit a pre-commit change BEFORE `Fs:watch` returns/commits,
            // notify on `handle.stop`, AND wrap `fs_impl.watch` so `Fs:watch` finishes opening the
            // real OS watcher (`active_watch_count() == baseline + 1`), emits & buffers the pre-commit
            // event (`precommit_events == 0`), binds `on_abort` / `on_commit`, and ONLY THEN suspends
            // at `barrier()` before returning `dispose` to `PendingRegistration::commit`.
            let watch_created = Rc::new(tokio::sync::Notify::new());
            let release_scan = Rc::new(tokio::sync::Notify::new());
            let release_gate = Rc::new(std::cell::Cell::new(false));
            let hold_next_watch = Rc::new(std::cell::Cell::new(true));
            let emit_precommit_ev = Rc::new(std::cell::Cell::new(true));
            let stop_notify = Rc::new(tokio::sync::Notify::new());
            let stop_count = Rc::new(std::cell::Cell::new(0usize));
            let precommit_events = Rc::new(std::cell::Cell::new(0usize));
            {
                let lua = host.lua();
                let watch_created_fn = watch_created.clone();
                let release_scan_fn = release_scan.clone();
                let release_gate_fn = release_gate.clone();
                let hold_flag = hold_next_watch.clone();
                let precommit_flag = emit_precommit_ev.clone();
                let stop_notify_fn = stop_notify.clone();
                let stop_count_fn = stop_count.clone();
                let mare_tbl: mlua::Table = lua.globals().get("mare").unwrap();
                let fs_tbl: mlua::Table = mare_tbl.get("fs").unwrap();
                let orig_watch: mlua::Function = fs_tbl.get("watch").unwrap();
                let precommit_events_lua = precommit_events.clone();
                let bus_watch_listener = mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                    precommit_events_lua.set(precommit_events_lua.get() + 1);
                    Ok(())
                })
                .unwrap();
                let (host_ctx, host_owner) = (host.kernel.host_ctx().unwrap(), host.kernel.host_owner().unwrap());
                let _bus_off = host
                    .kernel
                    .host_on(
                        &host_ctx,
                        host_owner,
                        "fs/watch-event",
                        bus_watch_listener,
                        mare_kernel::HostOn::default(),
                    )
                    .unwrap();
                let notify_entered = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                    let wc = watch_created_fn.clone();
                    let rs = release_scan_fn.clone();
                    let rg = release_gate_fn.clone();
                    let hold = hold_flag.get();
                    async move {
                        if hold {
                            wc.notify_one();
                            while !rg.get() {
                                rs.notified().await;
                            }
                        }
                        Ok(())
                    }
                })
                .unwrap();
                let should_emit_precommit =
                    mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| Ok(precommit_flag.get())).unwrap();
                let notify_stopped = mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                    stop_count_fn.set(stop_count_fn.get() + 1);
                    stop_notify_fn.notify_waiters();
                    Ok(())
                })
                .unwrap();
                fs_tbl.set("_orig_watch_test", orig_watch).unwrap();
                fs_tbl.set("_test_notify_entered", notify_entered).unwrap();
                fs_tbl.set("_test_should_emit_precommit", should_emit_precommit).unwrap();
                fs_tbl.set("_test_notify_stopped", notify_stopped).unwrap();
                lua.globals().set("_test_host_ctx", host_ctx).unwrap();
                lua.load(
                    r#"
                    local orig = mare.fs._orig_watch_test
                    local barrier = mare.fs._test_notify_entered
                    local want_pre = mare.fs._test_should_emit_precommit
                    local on_stop = mare.fs._test_notify_stopped
                    mare.fs.watch = function(path, cb)
                        local handle = orig(path, cb)
                        if want_pre() then
                            cb({ truncated = false, changed_paths = { "precommit-probe.txt" } })
                        end
                        local orig_stop = handle.stop
                        handle.stop = function(...)
                            local r = orig_stop(...)
                            on_stop()
                            return r
                        end
                        return handle
                    end
                    local fs_impl = assert(_test_host_ctx.reflect:getImpl("fs")).value
                    local orig_fs_watch = assert(fs_impl.watch)
                    fs_impl.watch = function(self_fs, path, registration)
                        local dispose = orig_fs_watch(self_fs, path, registration)
                        barrier()
                        return dispose
                    end
                    "#,
                )
                .exec()
                .unwrap();

                let cancel_tok = tokio_util::sync::CancellationToken::new();
                let caller_ctx = host.kernel.open_owner("fs-cancel-probe", "user").unwrap();
                let fut = host.kernel.call_service_export_with_id(
                    caller_ctx,
                    None,
                    "fs",
                    "watch",
                    json!({ "path": "." }),
                    cancel_tok.clone(),
                    Some(mare_kernel::next_registration_id()),
                );
                tokio::pin!(fut);
                let res_cancel = tokio::select! {
                    r = &mut fut => r,
                    _ = async {
                        watch_created.notified().await;
                        assert_eq!(
                            mare_binding::fs::active_watch_count(),
                            baseline_watches + 1,
                            "real OS watch handle must already be active at pre-commit barrier"
                        );
                        assert_eq!(
                            precommit_events.get(),
                            0,
                            "pre-commit watch event must remain buffered before commit"
                        );
                        cancel_tok.cancel();
                        std::future::pending::<()>().await
                    } => unreachable!(),
                };
                assert!(matches!(res_cancel, Err(mare_kernel::ServiceCallError::Cancelled)), "{res_cancel:?}");
                tokio::time::timeout(Duration::from_secs(5), async {
                    while stop_count.get() == 0 {
                        stop_notify.notified().await;
                    }
                })
                .await
                .expect("on_abort cleanup must invoke handle.stop deterministically");
                assert_eq!(
                    mare_binding::fs::active_watch_count(),
                    baseline_watches,
                    "active_watch_count must return to baseline after pre-commit abort"
                );
                assert!(host.kernel.owner_registrations_matching(caller_ctx, "").is_empty());
                assert_eq!(precommit_events.get(), 0, "aborted watch must discard pre-commit buffered event");

                // Restore plain fast path for subsequent watches.
                hold_next_watch.set(false);
                emit_precommit_ev.set(false);
                release_gate.set(true);
                release_scan.notify_waiters();

                // Verify watch count for `caller_ctx` returned to 0 by opening 32 watches via Lua/kernel.
                let mut held_ids = Vec::new();
                for _ in 0..32 {
                    let res = host
                        .kernel
                        .call_service_export_with_id(
                            caller_ctx,
                            None,
                            "fs",
                            "watch",
                            json!({ "path": "." }),
                            tokio_util::sync::CancellationToken::new(),
                            Some(mare_kernel::next_registration_id()),
                        )
                        .await
                        .unwrap();
                    held_ids.push(res["registration_id"].as_str().unwrap().to_owned());
                }
                assert_eq!(mare_binding::fs::active_watch_count(), baseline_watches + 32);
                for id in held_ids {
                    assert!(host.kernel.release_registration(caller_ctx, &id).await.unwrap());
                }
                assert_eq!(mare_binding::fs::active_watch_count(), baseline_watches);

                // 2. Real end-to-end `serve.rs` outbound queue-rejection branch:
                // Pause right after commit + flush_events (with an active watch + buffered `fs/changed` note),
                // exhaust `conn.out_slots` BEFORE releasing the flush barrier, and verify `serve.rs` itself
                // detects `Conn::send(&reply) == false` and calls `abort_activations`, invoking `handle.stop`
                // and purging `pending_registration_notes` with zero `fs/changed` notifications sent.
                let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");
                let conn_ctx_id = conn.ensure_session_ctx(&rt.session_id, &host).await.unwrap();
                precommit_events.set(0);
                stop_count.set(0);
                emit_precommit_ev.set(true);
                let entered_q = Rc::new(tokio::sync::Notify::new());
                let release_q = Rc::new(tokio::sync::Notify::new());
                *conn.test_flush_barrier.borrow_mut() = Some((entered_q.clone(), release_q.clone()));

                rpc_send(
                    &mut cw,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 77,
                        "method": "fs.watch",
                        "params": { "path": "." },
                    }),
                )
                .await;
                tokio::time::timeout(Duration::from_secs(5), entered_q.notified())
                    .await
                    .expect("fs.watch must reach flush barrier before reply enqueue");
                *conn.test_flush_barrier.borrow_mut() = None;
                assert_eq!(mare_binding::fs::active_watch_count(), baseline_watches + 1);
                assert_eq!(precommit_events.get(), 1, "on_commit must flush buffered pre-commit fs/watch-event");
                assert_eq!(
                    conn.pending_registration_notes.borrow().values().map(Vec::len).sum::<usize>(),
                    1,
                    "PendingRegistrationDelivery must capture flushed pre-commit fs/changed note until reply enqueue"
                );
                emit_precommit_ev.set(false);

                // Hold connection owner teardown in `serve.rs` BEFORE `drain_all_ctxs()` so this test
                // proves request-level `abort_activations` (not disconnect cleanup) releases the watch
                // and registration immediately when `c.send(&reply)` rejects.
                let dc_entered = Rc::new(tokio::sync::Notify::new());
                let dc_release = Rc::new(tokio::sync::Notify::new());
                *conn.test_disconnect_barrier.borrow_mut() = Some((dc_entered.clone(), dc_release.clone()));

                // Exhaust all outbound permits so `serve.rs`'s `c.send(&reply)` fails and invokes
                // `c.abort_activations(activations).await`.
                let available = conn.out_slots.available_permits();
                let _held_slots = conn.out_slots.clone().acquire_many_owned(available as u32).await.unwrap();
                release_q.notify_one();
                tokio::time::timeout(Duration::from_secs(5), dc_entered.notified())
                    .await
                    .expect("serve.rs must reach disconnect barrier after queue-rejection stream failure");
                tokio::time::timeout(Duration::from_secs(5), async {
                    while stop_count.get() == 0 {
                        stop_notify.notified().await;
                    }
                })
                .await
                .expect("serve.rs queue-rejection abort_activations must invoke handle.stop before disconnect cleanup");
                assert!(
                    conn.pending_registration_notes.borrow().is_empty(),
                    "queue-rejected serve.rs delivery must purge pending_registration_notes"
                );
                assert!(host.kernel.owner_registrations_matching(conn_ctx_id, "").is_empty());
                assert_eq!(
                    mare_binding::fs::active_watch_count(),
                    baseline_watches,
                    "queue-rejected fs.watch reply in serve.rs must release watch handle before disconnect teardown"
                );
                *conn.test_disconnect_barrier.borrow_mut() = None;
                dc_release.notify_one();
                drop(_held_slots);

                // 3. PendingRegistrationDelivery::abort_now cancelled mid-release retains retry ownership
                // in `pending_releases` rather than losing cleanup via premature `take()`!
                let id_abort_cancel = mare_kernel::next_registration_id();
                let pending_abort =
                    host.kernel.reserve_registration(caller_ctx, Some(id_abort_cancel.clone())).unwrap();
                let started_rel = Rc::new(tokio::sync::Notify::new());
                let gate_rel = Rc::new(tokio::sync::Notify::new());
                let rel_runs = Rc::new(std::cell::Cell::new(0usize));
                let s_rel = started_rel.clone();
                let g_rel = gate_rel.clone();
                let r_rel = rel_runs.clone();
                let disposer = mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                    let s_rel = s_rel.clone();
                    let g_rel = g_rel.clone();
                    let r_rel = r_rel.clone();
                    async move {
                        r_rel.set(r_rel.get() + 1);
                        if r_rel.get() == 1 {
                            s_rel.notify_one();
                            g_rel.notified().await;
                        }
                        Ok(())
                    }
                })
                .unwrap();
                pending_abort.commit(mlua::Value::Function(disposer)).await.unwrap();
                let mut delivery_abort =
                    PendingRegistrationDelivery::new(&conn, host.clone(), caller_ctx, id_abort_cancel.clone());
                {
                    let abort_fut = delivery_abort.abort_now();
                    tokio::pin!(abort_fut);
                    tokio::select! {
                        _ = &mut abort_fut => panic!("abort_now should suspend on blocking disposer"),
                        _ = started_rel.notified() => {}
                    }
                }
                assert_eq!(rel_runs.get(), 1);
                assert_eq!(
                    host.kernel.retry_releases().await,
                    0,
                    "cancelled abort_now must preserve pending_releases entry for retry_releases"
                );
                assert_eq!(rel_runs.get(), 2);
                drop(delivery_abort);
            }

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            assert_eq!(mare_binding::fs::active_watch_count(), baseline_watches);

            // 4. Live JSON-RPC `fs.watch` + `$/cancelRequest` AFTER registration commit (inside
            // `c.flush_events().await` right before `c.send(&reply)`): must reply with Cancelled error,
            // emit ZERO `fs/changed`, purge `pending_registration_notes`, and dispose the OS watch!
            let (client2, server2) = tokio::io::duplex(256 * 1024);
            let (sr2, sw2) = tokio::io::split(server2);
            let server_task2 = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr2,
                sw2,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr2, mut cw2) = tokio::io::split(client2);
            let mut cr2 = BufReader::new(cr2);
            let init2 =
                call_rpc(&mut cw2, &mut cr2, 1, "initialize", json!({"protocol_version": "3.0", "capabilities": {}}))
                    .await;
            assert!(init2.get("error").is_none(), "{init2}");

            let conn2 = rpc.connections.borrow().values().filter_map(|w| w.upgrade()).last().expect("live rpc Conn2");
            let conn2_ctx_id = conn2.ensure_session_ctx(&rt.session_id, &host).await.unwrap();
            precommit_events.set(0);
            stop_count.set(0);
            hold_next_watch.set(false);
            emit_precommit_ev.set(true);
            let entered2 = Rc::new(tokio::sync::Notify::new());
            let release2 = Rc::new(tokio::sync::Notify::new());
            *conn2.test_flush_barrier.borrow_mut() = Some((entered2.clone(), release2.clone()));

            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "fs.watch",
                    "params": { "path": "." },
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered2.notified())
                .await
                .expect("fs.watch 99 must reach flush barrier before reply enqueue");
            *conn2.test_flush_barrier.borrow_mut() = None;
            assert_eq!(mare_binding::fs::active_watch_count(), baseline_watches + 1);
            assert_eq!(precommit_events.get(), 1);
            assert_eq!(conn2.pending_registration_notes.borrow().values().map(Vec::len).sum::<usize>(), 1);
            emit_precommit_ev.set(false);

            rpc_send(
                &mut cw2,
                json!({
                    "jsonrpc": "2.0",
                    "method": methods::CANCEL_REQUEST,
                    "params": { "id": 99 },
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let cancelled =
                        conn2.requests.borrow().get(&RequestId::Number(99)).is_some_and(|tok| tok.is_cancelled());
                    if cancelled {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("$/cancelRequest must cancel request 99 before reply enqueue");
            release2.notify_one();

            let reply_99 = loop {
                let msg = rpc_read(&mut cr2).await;
                assert_ne!(msg["method"], "fs/changed", "post-commit cancelled watch must not emit fs/changed: {msg}");
                if msg["id"] == 99 {
                    break msg;
                }
            };
            assert_eq!(
                reply_99["error"]["data"]["code"].as_str(),
                Some("cancelled"),
                "post-commit cancelled fs.watch must fail with cancelled code: {reply_99}"
            );
            assert_eq!(
                reply_99["error"]["code"].as_i64(),
                Some(-32800),
                "post-commit cancelled fs.watch JSON-RPC error code must be -32800: {reply_99}"
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                while stop_count.get() == 0 {
                    stop_notify.notified().await;
                }
            })
            .await
            .expect("post-commit cancelled watch must invoke handle.stop");
            assert!(conn2.pending_registration_notes.borrow().is_empty());
            assert!(host.kernel.owner_registrations_matching(conn2_ctx_id, "").is_empty());
            assert_eq!(mare_binding::fs::active_watch_count(), baseline_watches);

            drop((cw2, cr2));
            tokio::time::timeout(Duration::from_secs(5), server_task2).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn post_flush_cancellation_rolls_back_non_context_and_scoped_global_registrations() {
    let ws = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let host = rt.host.clone();
            let rpc = RpcRuntime::new(manager, opts, host.clone(), Some(rt.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");
            let conn_ctx_id = conn.ensure_session_ctx(&rt.session_id, &host).await.unwrap();

            // 1. Non-`registration_context` single-host registration (`commands.register`):
            // Commit succeeds, `$/cancelRequest` arrives during `flush_events().await` while the
            // connection remains open -> must reply `-32800` Cancelled AND roll back the command
            // and kernel registration immediately!
            let entered1 = Rc::new(tokio::sync::Notify::new());
            let release1 = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered1.clone(), release1.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 201,
                    "method": "commands.register",
                    "params": {
                        "name": "postcancelcmd",
                        "description": "temporary",
                        "alias_of": "help"
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered1.notified())
                .await
                .expect("commands.register must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;
            assert!(
                !host.kernel.owner_registrations_matching(conn_ctx_id, "").is_empty(),
                "command registration must be active before post-flush cancellation"
            );
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "method": methods::CANCEL_REQUEST, "params": { "id": 201 } }))
                .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if conn.requests.borrow().get(&RequestId::Number(201)).is_some_and(|t| t.is_cancelled()) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            release1.notify_one();
            let reply_201 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 201 {
                    break m;
                }
            };
            assert_eq!(reply_201["error"]["code"].as_i64(), Some(-32800), "{reply_201}");
            assert!(host.kernel.owner_registrations_matching(conn_ctx_id, "").is_empty());
            let cmd_check = call_rpc(&mut cw, &mut cr, 202, "commands.get", json!({ "name": "postcancelcmd" })).await;
            assert_eq!(cmd_check["result"], J::Null, "cancelled command must not remain registered: {cmd_check}");

            // 2. Scoped/global registration (`llm.register_provider` with `scope = "all"`):
            // Commit succeeds across sessions + inserts into `conn.global_registrations`, then
            // `$/cancelRequest` arrives during `flush_events().await` while the connection remains open ->
            // must reply `-32800` Cancelled, clear `conn.global_registrations`, release session
            // kernel registrations, and remove the provider from `llm.list_providers`!
            let entered2 = Rc::new(tokio::sync::Notify::new());
            let release2 = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered2.clone(), release2.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 203,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "postcancel_prov",
                        "scope": "all",
                        "models": [{ "model_id": "m1", "name": "M1" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered2.notified())
                .await
                .expect("llm.register_provider must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;
            assert!(
                !conn.global_registrations.borrow().by_id.is_empty(),
                "scoped registration must be recorded in global_registrations before post-flush cancel"
            );
            assert!(!host.kernel.owner_registrations_matching(conn_ctx_id, "").is_empty());
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "method": methods::CANCEL_REQUEST, "params": { "id": 203 } }))
                .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if conn.requests.borrow().get(&RequestId::Number(203)).is_some_and(|t| t.is_cancelled()) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            release2.notify_one();
            let reply_203 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 203 {
                    break m;
                }
            };
            assert_eq!(reply_203["error"]["code"].as_i64(), Some(-32800), "{reply_203}");
            assert!(
                conn.global_registrations.borrow().by_id.is_empty(),
                "post-flush cancelled scoped registration must be removed from global_registrations"
            );
            assert!(
                host.kernel.owner_registrations_matching(conn_ctx_id, "").is_empty(),
                "post-flush cancelled scoped registration must be released on session kernel"
            );
            let provs = call_rpc(&mut cw, &mut cr, 204, "llm.list_providers", json!({})).await;
            let has_cancelled_prov = provs["result"]["data"]
                .as_array()
                .unwrap_or_else(|| panic!("expected data array in llm.list_providers: {provs}"))
                .iter()
                .any(|p| p["provider"].as_str() == Some("postcancel_prov"));
            assert!(!has_cancelled_prov, "cancelled provider must not stay listed: {provs}");

            // 3. Protocol `services.register` (`scope = "all"`):
            // Post-flush cancel on open connection must remove BOTH `global_registrations` entry
            // and the dynamic service from `services.list`.
            let entered3 = Rc::new(tokio::sync::Notify::new());
            let release3 = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered3.clone(), release3.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 205,
                    "method": methods::SERVICES_REGISTER,
                    "params": {
                        "name": "postcancel-svc",
                        "scope": "all",
                        "methods": {
                            "ping": {
                                "doc": "ping",
                                "parameters": { "type": "object", "properties": {}, "additionalProperties": false },
                                "result": { "type": "object" },
                                "order": []
                            }
                        }
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered3.notified())
                .await
                .expect("services.register must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;
            assert!(!conn.global_registrations.borrow().by_id.is_empty());
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "method": methods::CANCEL_REQUEST, "params": { "id": 205 } }))
                .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if conn.requests.borrow().get(&RequestId::Number(205)).is_some_and(|t| t.is_cancelled()) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            release3.notify_one();
            let reply_205 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 205 {
                    break m;
                }
            };
            assert_eq!(reply_205["error"]["code"].as_i64(), Some(-32800), "{reply_205}");
            assert!(conn.global_registrations.borrow().by_id.is_empty());
            assert!(host.kernel.owner_registrations_matching(conn_ctx_id, "").is_empty());
            let svcs = call_rpc(&mut cw, &mut cr, 206, methods::SERVICES_LIST, json!({})).await;
            let has_cancelled_svc =
                svcs["result"]["data"].as_array().unwrap().iter().any(|s| s["name"].as_str() == Some("postcancel-svc"));
            assert!(!has_cancelled_svc, "cancelled dynamic service must not remain listed: {svcs}");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn post_flush_cancel_on_replace_restores_superseded_provider() {
    let ws = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.unwrap();
            let host = rt.host.clone();
            let rpc = RpcRuntime::new(manager, opts, host.clone(), Some(rt.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");
            let conn_ctx_id = conn.ensure_session_ctx(&rt.session_id, &host).await.unwrap();

            // 1. Register initial provider `replace_prov` with `m1`.
            let rep_old = call_rpc(
                &mut cw,
                &mut cr,
                301,
                "llm.register_provider",
                json!({
                    "provider": "replace_prov",
                    "scope": "all",
                    "models": [{ "model_id": "m1", "name": "Old M1" }]
                }),
            )
            .await;
            assert!(rep_old.get("error").is_none(), "{rep_old}");
            let old_id = rep_old["result"]["registration_id"].as_str().unwrap().to_owned();

            // 2. Register replacement `replace_prov` (`replace: true`) with `m2`, pause at
            // `test_flush_barrier`, cancel via `$/cancelRequest` while connection remains open,
            // and verify `old_id` stays active and `m1` is restored while `m2` is absent!
            let entered = Rc::new(tokio::sync::Notify::new());
            let release = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered.clone(), release.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 302,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "replace_prov",
                        "replace": true,
                        "scope": "all",
                        "models": [{ "model_id": "m2", "name": "New M2" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered.notified())
                .await
                .expect("replace llm.register_provider must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;
            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "method": methods::CANCEL_REQUEST, "params": { "id": 302 } }))
                .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if conn.requests.borrow().get(&RequestId::Number(302)).is_some_and(|t| t.is_cancelled()) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            release.notify_one();

            let reply_302 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 302 {
                    break m;
                }
            };
            assert_eq!(reply_302["error"]["code"].as_i64(), Some(-32800), "{reply_302}");
            assert_eq!(
                conn.global_registrations.borrow().by_id.keys().cloned().collect::<Vec<_>>(),
                vec![old_id.clone()],
                "superseded old_id must stay in global_registrations and new_id must be rolled back"
            );
            assert_eq!(
                host.kernel.owner_registrations_matching(conn_ctx_id, ""),
                vec![old_id],
                "superseded old_id must remain live on kernel"
            );
            let old_model = call_rpc(
                &mut cw,
                &mut cr,
                303,
                "llm.get_model",
                json!({ "session_id": rt.session_id, "ref": "replace_prov/m1" }),
            )
            .await;
            assert!(old_model.get("error").is_none(), "old model m1 must remain active: {old_model}");
            assert_eq!(old_model["result"]["name"].as_str(), Some("Old M1"));
            let new_model = call_rpc(
                &mut cw,
                &mut cr,
                304,
                "llm.get_model",
                json!({ "session_id": rt.session_id, "ref": "replace_prov/m2" }),
            )
            .await;
            assert!(new_model["error"].is_object(), "cancelled replacement m2 must be rolled back: {new_model}");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn post_flush_cancel_does_not_leak_unconfirmed_global_registration_onto_concurrent_session_create() {
    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    let ws3 = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let host1 = rt1.host.clone();
            let rpc = RpcRuntime::new(manager, opts, host1.clone(), Some(rt1.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");
            let ctx_id_1 = conn.ensure_session_ctx(&rt1.session_id, &host1).await.unwrap();

            // 1. Start `llm.register_provider { scope = "all" }` and hold at `test_flush_barrier`.
            // While unconfirmed, open a new session S2 via `session.create`; `inject_global_registrations_on`
            // must NOT inject the unconfirmed registration onto S2. Then cancel 401 and verify
            // BOTH S1 and S2 have zero registrations/providers while the connection stays open.
            let entered1 = Rc::new(tokio::sync::Notify::new());
            let release1 = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered1.clone(), release1.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 401,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "concurrent_leak_prov",
                        "scope": "all",
                        "models": [{ "model_id": "m1", "name": "M1" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered1.notified())
                .await
                .expect("llm.register_provider 401 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;

            let rep_s2 =
                call_rpc(&mut cw, &mut cr, 402, "session.create", json!({ "cwd": ws2.path().to_string_lossy() })).await;
            assert!(rep_s2.get("error").is_none(), "{rep_s2}");
            let sid2 = rep_s2["result"]["session_id"].as_str().unwrap().to_owned();
            let rt2 = rpc.manager.session(&sid2).unwrap();
            let ctx_id_2 = conn.ensure_session_ctx(&sid2, &rt2.host).await.unwrap();
            assert!(
                rt2.host.kernel.owner_registrations_matching(ctx_id_2, "").is_empty(),
                "unconfirmed global registration must not be injected onto S2 during flush"
            );

            rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "method": methods::CANCEL_REQUEST, "params": { "id": 401 } }))
                .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if conn.requests.borrow().get(&RequestId::Number(401)).is_some_and(|t| t.is_cancelled()) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            release1.notify_one();

            let reply_401 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 401 {
                    break m;
                }
            };
            assert_eq!(reply_401["error"]["code"].as_i64(), Some(-32800), "{reply_401}");
            assert!(conn.global_registrations.borrow().by_id.is_empty());
            assert!(host1.kernel.owner_registrations_matching(ctx_id_1, "").is_empty());
            assert!(rt2.host.kernel.owner_registrations_matching(ctx_id_2, "").is_empty());

            let prov_s1 = call_rpc(
                &mut cw,
                &mut cr,
                403,
                "llm.get_model",
                json!({ "session_id": rt1.session_id, "ref": "concurrent_leak_prov/m1" }),
            )
            .await;
            assert!(prov_s1["error"].is_object(), "S1 must not expose cancelled provider: {prov_s1}");
            let prov_s2 = call_rpc(
                &mut cw,
                &mut cr,
                404,
                "llm.get_model",
                json!({ "session_id": sid2, "ref": "concurrent_leak_prov/m1" }),
            )
            .await;
            assert!(prov_s2["error"].is_object(), "S2 must not expose cancelled provider: {prov_s2}");

            // 2. Conversely, when a `scope = "all"` registration succeeds after a concurrent
            // `session.create` during `flush_events().await`, `finalize_registrations` catches up
            // and injects it onto the newly opened session S3!
            let entered2 = Rc::new(tokio::sync::Notify::new());
            let release2 = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered2.clone(), release2.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 405,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "concurrent_ok_prov",
                        "scope": "all",
                        "models": [{ "model_id": "m1", "name": "OK M1" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered2.notified())
                .await
                .expect("llm.register_provider 405 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;

            let rep_s3 =
                call_rpc(&mut cw, &mut cr, 406, "session.create", json!({ "cwd": ws3.path().to_string_lossy() })).await;
            assert!(rep_s3.get("error").is_none(), "{rep_s3}");
            let sid3 = rep_s3["result"]["session_id"].as_str().unwrap().to_owned();
            release2.notify_one();

            let reply_405 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 405 {
                    break m;
                }
            };
            assert!(reply_405.get("error").is_none(), "{reply_405}");
            let ok_s3 = call_rpc(
                &mut cw,
                &mut cr,
                407,
                "llm.get_model",
                json!({ "session_id": sid3, "ref": "concurrent_ok_prov/m1" }),
            )
            .await;
            assert!(ok_s3.get("error").is_none(), "late-opened S3 must receive confirmed provider: {ok_s3}");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn post_flush_registration_catchup_and_supersedure_commit_before_reply_and_rekey_replace() {
    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let host1 = rt1.host.clone();
            let rpc = RpcRuntime::new(manager, opts, host1.clone(), Some(rt1.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");

            // 1. Pre-reply catch-up: pause `services.register { scope = "all" }` at `test_flush_barrier`,
            // create S2 concurrently, release barrier, and verify an immediate `late-catchup-svc.ping`
            // on S2 succeeds upon `Ok` (with callback.call round-trip) without `method_not_found`.
            let entered_svc = Rc::new(tokio::sync::Notify::new());
            let release_svc = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered_svc.clone(), release_svc.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 501,
                    "method": methods::SERVICES_REGISTER,
                    "params": {
                        "name": "late-catchup-svc",
                        "scope": "all",
                        "methods": {
                            "ping": {
                                "doc": "ping",
                                "scope": "session",
                                "parameters": { "type": "object", "properties": {}, "additionalProperties": false },
                                "result": { "type": "object", "properties": { "ok": { "type": "boolean" } }, "required": ["ok"] },
                                "order": []
                            }
                        }
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered_svc.notified())
                .await
                .expect("services.register 501 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;

            let rep_s2 =
                call_rpc(&mut cw, &mut cr, 502, "session.create", json!({ "cwd": ws2.path().to_string_lossy() })).await;
            assert!(rep_s2.get("error").is_none(), "{rep_s2}");
            let sid2 = rep_s2["result"]["session_id"].as_str().unwrap().to_owned();
            release_svc.notify_one();

            let rep_501 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 501 {
                    break m;
                }
            };
            assert!(rep_501.get("error").is_none(), "{rep_501}");
            rpc_send(
                &mut cw,
                json!({ "jsonrpc": "2.0", "id": 503, "method": "late-catchup-svc.ping", "params": { "session_id": sid2 } }),
            )
            .await;
            let ping_rep = loop {
                let m = rpc_read(&mut cr).await;
                if m.get("method").and_then(J::as_str) == Some(methods::CALLBACK_CALL) {
                    rpc_send(&mut cw, json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "ok": true } })).await;
                    continue;
                }
                if m["id"] == 503 {
                    break m;
                }
            };
            assert!(ping_rep.get("error").is_none(), "S2 must serve caught-up service immediately after Ok: {ping_rep}");

            // 2. Replace-before-release ordering: register `old_id`, then `replace = true` `new_id`
            // immediately followed upon `Ok` by `registrations.release(new_id)`. Superseded `old_id`
            // must already be torn down before `registrations.release(new_id)` runs so `old_id` does
            // not pop back active on `stacks`.
            let rep_old = call_rpc(
                &mut cw,
                &mut cr,
                504,
                "llm.register_provider",
                json!({
                    "provider": "race_replace_prov",
                    "scope": "all",
                    "models": [{ "model_id": "m1", "name": "Old M1" }]
                }),
            )
            .await;
            assert!(rep_old.get("error").is_none(), "{rep_old}");
            let old_id = rep_old["result"]["registration_id"].as_str().unwrap().to_owned();

            let rep_new = call_rpc(
                &mut cw,
                &mut cr,
                505,
                "llm.register_provider",
                json!({
                    "provider": "race_replace_prov",
                    "replace": true,
                    "scope": "all",
                    "models": [{ "model_id": "m2", "name": "New M2" }]
                }),
            )
            .await;
            assert!(rep_new.get("error").is_none(), "{rep_new}");
            let new_id = rep_new["result"]["registration_id"].as_str().unwrap().to_owned();
            assert_ne!(old_id, new_id);

            let rel_new =
                call_rpc(&mut cw, &mut cr, 506, methods::REGISTRATIONS_RELEASE, json!({ "registration_id": new_id }))
                    .await;
            assert!(rel_new.get("error").is_none(), "{rel_new}");
            assert!(!conn.global_registrations.borrow().by_id.contains_key(&old_id));
            assert!(!conn.global_registrations.borrow().by_id.contains_key(&new_id));
            let old_gone = call_rpc(
                &mut cw,
                &mut cr,
                507,
                "llm.get_model",
                json!({ "session_id": rt1.session_id, "ref": "race_replace_prov/m1" }),
            )
            .await;
            assert!(old_gone["error"].is_object(), "superseded old_id must not revive after releasing new_id: {old_gone}");

            // 3. Partial `replace = true` across in-place `rekey_session`: register `scope = "all"`
            // `partial_rekey_prov/m1`, pause session-scoped `replace = true` `partial_rekey_prov/m2`
            // on S1 at `test_flush_barrier`, rekey S1 in place (`sid1` -> `new_sid`), then release
            // barrier and verify `old_partial_id` is released on `(host1, new_sid)` while still active
            // on S2!
            let rep_partial_old = call_rpc(
                &mut cw,
                &mut cr,
                508,
                "llm.register_provider",
                json!({
                    "provider": "partial_rekey_prov",
                    "scope": "all",
                    "models": [{ "model_id": "m1", "name": "Partial Old M1" }]
                }),
            )
            .await;
            assert!(rep_partial_old.get("error").is_none(), "{rep_partial_old}");
            let old_partial_id = rep_partial_old["result"]["registration_id"].as_str().unwrap().to_owned();

            let entered_p = Rc::new(tokio::sync::Notify::new());
            let release_p = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((entered_p.clone(), release_p.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 509,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "partial_rekey_prov",
                        "replace": true,
                        "scope": "session",
                        "session_id": rt1.session_id,
                        "models": [{ "model_id": "m2", "name": "Partial New M2" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), entered_p.notified())
                .await
                .expect("partial replace 509 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;

            let new_sid = "rekeyed-s1-inplace";
            conn.rekey_session(&rt1.session_id, new_sid, &host1);
            release_p.notify_one();

            let rep_509 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 509 {
                    break m;
                }
            };
            assert!(rep_509.get("error").is_none(), "{rep_509}");
            let new_partial_id = rep_509["result"]["registration_id"].as_str().unwrap().to_owned();
            let ctx_id_1 = *conn.session_ctxs.borrow().get(new_sid).map(|(_, cid)| cid).unwrap();
            assert_eq!(
                host1.kernel.owner_registrations_matching(ctx_id_1, "rpc-reg-"),
                vec![new_partial_id],
                "old_partial_id must be released on rekeyed host1 ctx"
            );
            {
                let globals = conn.global_registrations.borrow();
                let old_rec = globals.by_id.get(&old_partial_id).expect("old_partial_id stays active on S2");
                assert!(
                    !old_rec.active_session_instances.contains(&rt1.session_id)
                        && !old_rec.active_session_instances.contains(new_sid)
                        && old_rec.active_session_instances.contains(&sid2),
                    "partial replace after rekey must clear new_sid and keep sid2: {:?}",
                    old_rec.active_session_instances
                );
            }

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn on_session_opened_skips_already_caught_up_global_registration_without_kernel_error() {
    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let host1 = rt1.host.clone();
            let rpc = RpcRuntime::new(manager, opts.clone(), host1.clone(), Some(rt1.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");

            // Create S2 on HostManager (making it visible in `rpc.active_sessions()`), attach a
            // `kernel/error` listener, and hold `conn.cap_gate` so `on_session_opened` yields
            // before reaching `inject_global_registrations_on`.
            let mut opts2 = opts;
            opts2.cwd = ws2.path().to_owned();
            let rt2 = rpc.manager.create_session(opts2).await.unwrap();
            let sid2 = rt2.session_id.clone();
            let kernel_errors = Rc::new(std::cell::Cell::new(0usize));
            let err_count = kernel_errors.clone();
            let err_cb = mare_shared::lua::reg::test_sync_fn(rt2.host.lua(), move |_, ()| {
                err_count.set(err_count.get() + 1);
                Ok(())
            })
            .unwrap();
            let (hctx2, howner2) = (rt2.host.kernel.host_ctx().unwrap(), rt2.host.kernel.host_owner().unwrap());
            let _err_off = rt2
                .host
                .kernel
                .host_on(&hctx2, howner2, "kernel/error", err_cb, mare_kernel::HostOn::default())
                .unwrap();

            let cap_permit = conn.cap_gate.acquire().await.unwrap();
            let opened_task = tokio::task::spawn_local({
                let rpc = rpc.clone();
                let rt2 = rt2.clone();
                let conn = conn.clone();
                async move {
                    rpc.on_session_opened(&rt2, Some(&conn), false).await;
                }
            });
            tokio::task::yield_now().await;

            // While `on_session_opened` is suspended at `cap_gate`, register `scope = "all"`
            // dynamic service & provider; `prepare_scoped_registrations` + `activate_subscriptions`
            // installs & confirms both on S2 before returning `Ok`.
            let svc_rep = call_rpc(
                &mut cw,
                &mut cr,
                601,
                methods::SERVICES_REGISTER,
                json!({
                    "name": "capgate-race-svc",
                    "scope": "all",
                    "methods": {
                        "ping": {
                            "doc": "ping",
                            "scope": "session",
                            "parameters": { "type": "object", "properties": {}, "additionalProperties": false },
                            "result": { "type": "object", "properties": { "ok": { "type": "boolean" } }, "required": ["ok"] },
                            "order": []
                        }
                    }
                }),
            )
            .await;
            assert!(svc_rep.get("error").is_none(), "{svc_rep}");

            let prov_rep = call_rpc(
                &mut cw,
                &mut cr,
                602,
                "llm.register_provider",
                json!({
                    "provider": "capgate_race_prov",
                    "scope": "all",
                    "models": [{ "model_id": "m1", "name": "M1" }]
                }),
            )
            .await;
            assert!(prov_rep.get("error").is_none(), "{prov_rep}");

            // Release `cap_gate` so `on_session_opened` runs `inject_global_registrations_on` for S2.
            drop(cap_permit);
            tokio::time::timeout(Duration::from_secs(5), opened_task).await.unwrap().unwrap();
            assert_eq!(
                kernel_errors.get(),
                0,
                "inject_global_registrations_on must skip already-installed active_session_instances without emitting kernel/error"
            );

            let model_rep = call_rpc(
                &mut cw,
                &mut cr,
                603,
                "llm.get_model",
                json!({ "session_id": sid2, "ref": "capgate_race_prov/m1" }),
            )
            .await;
            assert!(model_rep.get("error").is_none(), "{model_rep}");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn on_session_opened_handles_concurrent_rekey_and_close_across_cap_gate() {
    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    let ws3 = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let host1 = rt1.host.clone();
            let rpc = RpcRuntime::new(manager, opts.clone(), host1.clone(), Some(rt1.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");

            // 1. Concurrent `rekey_session` while `on_session_opened` is paused on `cap_gate`:
            // Register a `scope = "all"` provider while `on_session_opened` yields
            // at `cap_gate` (catching up S2), then rekey S2 in place (`sid2` -> `new_sid2`), then
            // release `cap_gate`. `inject_global_registrations_on` must resolve `new_sid2` cleanly,
            // skip duplicate injection (zero `kernel/error`), and keep no stale `sid2` entries!
            let mut opts2 = opts.clone();
            opts2.cwd = ws2.path().to_owned();
            let rt2 = rpc.manager.create_session(opts2).await.unwrap();
            let sid2 = rt2.session_id.clone();
            let err2 = Rc::new(std::cell::Cell::new(0usize));
            let err2_cb = {
                let err2 = err2.clone();
                mare_shared::lua::reg::test_sync_fn(rt2.host.lua(), move |_, ()| {
                    err2.set(err2.get() + 1);
                    Ok(())
                })
                .unwrap()
            };
            let (hctx2, howner2) = (rt2.host.kernel.host_ctx().unwrap(), rt2.host.kernel.host_owner().unwrap());
            let _err2_off = rt2
                .host
                .kernel
                .host_on(&hctx2, howner2, "kernel/error", err2_cb, mare_kernel::HostOn::default())
                .unwrap();

            let cap_permit1 = conn.cap_gate.acquire().await.unwrap();
            let opened_rekey = tokio::task::spawn_local({
                let rpc = rpc.clone();
                let rt2 = rt2.clone();
                let conn = conn.clone();
                async move {
                    rpc.on_session_opened(&rt2, Some(&conn), false).await;
                }
            });
            tokio::task::yield_now().await;

            let prov_rep = call_rpc(
                &mut cw,
                &mut cr,
                701,
                "llm.register_provider",
                json!({
                    "provider": "rekey_capgate_prov",
                    "scope": "all",
                    "models": [{ "model_id": "m1", "name": "M1" }]
                }),
            )
            .await;
            assert!(prov_rep.get("error").is_none(), "{prov_rep}");
            let prov_id = prov_rep["result"]["registration_id"].as_str().unwrap().to_owned();

            let new_sid2 = "rekeyed-s2-capgate";
            conn.rekey_session(&sid2, new_sid2, &rt2.host);
            drop(cap_permit1);
            tokio::time::timeout(Duration::from_secs(5), opened_rekey).await.unwrap().unwrap();
            assert_eq!(err2.get(), 0, "rekey during cap_gate wait must not double-inject or emit kernel/error");
            {
                assert!(!conn.session_ctxs.borrow().contains_key(&sid2), "stale sid2 must not be reinserted");
                assert!(conn.session_ctxs.borrow().contains_key(new_sid2), "new_sid2 must remain in session_ctxs");
                let globals = conn.global_registrations.borrow();
                let rec = globals.by_id.get(&prov_id).unwrap();
                assert!(
                    !rec.active_session_instances.contains(&sid2) && rec.active_session_instances.contains(new_sid2),
                    "active_session_instances must keep new_sid2 without stale sid2: {:?}",
                    rec.active_session_instances
                );
            }

            // 2. Concurrent `session.close` while `on_session_opened` is paused on `cap_gate`:
            // Close S3 before releasing `cap_gate`; `on_session_opened` / `inject_global_registrations_on`
            // must bail out cleanly without emitting `kernel/error` or re-inserting `sid3` into
            // `session_ctxs` or `active_session_instances`!
            let mut opts3 = opts;
            opts3.cwd = ws3.path().to_owned();
            let rt3 = rpc.manager.create_session(opts3).await.unwrap();
            let sid3 = rt3.session_id.clone();
            let err3 = Rc::new(std::cell::Cell::new(0usize));
            let err3_cb = {
                let err3 = err3.clone();
                mare_shared::lua::reg::test_sync_fn(rt3.host.lua(), move |_, ()| {
                    err3.set(err3.get() + 1);
                    Ok(())
                })
                .unwrap()
            };
            let (hctx3, howner3) = (rt3.host.kernel.host_ctx().unwrap(), rt3.host.kernel.host_owner().unwrap());
            let _err3_off = rt3
                .host
                .kernel
                .host_on(&hctx3, howner3, "kernel/error", err3_cb, mare_kernel::HostOn::default())
                .unwrap();

            let cap_permit2 = conn.cap_gate.acquire().await.unwrap();
            let opened_close = tokio::task::spawn_local({
                let rpc = rpc.clone();
                let rt3 = rt3.clone();
                let conn = conn.clone();
                async move {
                    rpc.on_session_opened(&rt3, Some(&conn), false).await;
                }
            });
            tokio::task::yield_now().await;

            let close_rep = call_rpc(&mut cw, &mut cr, 702, "session.close", json!({ "session_id": sid3 })).await;
            assert!(close_rep.get("error").is_none(), "{close_rep}");

            drop(cap_permit2);
            tokio::time::timeout(Duration::from_secs(5), opened_close).await.unwrap().unwrap();
            assert_eq!(err3.get(), 0, "closing session during cap_gate wait must not emit kernel/error");
            assert!(!conn.session_ctxs.borrow().contains_key(&sid3), "closed sid3 must not re-enter session_ctxs");
            {
                let globals = conn.global_registrations.borrow();
                let rec = globals.by_id.get(&prov_id).unwrap();
                assert!(
                    !rec.active_session_instances.contains(&sid3),
                    "closed sid3 must not enter active_session_instances: {:?}",
                    rec.active_session_instances
                );
            }

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn prepare_scoped_registrations_rereads_live_state_on_rekey_and_prunes_closed_ctx() {
    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    let ws3 = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let host1 = rt1.host.clone();
            let rpc = RpcRuntime::new(manager, opts.clone(), host1.clone(), Some(rt1.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");

            // Create `rt_late` before sending `801` so `services.rs` installs `reg_id` on it via the
            // real registration path. While `801` is paused at `test_flush_barrier`, create `rt_early`
            // and switch `rt_late` so `sid_early < mid_sid_late` and `rt_late` enters
            // `prepare_scoped_registrations` already installed via `services.rs`.
            let mut opts3 = opts.clone();
            opts3.cwd = ws3.path().to_owned();
            let rt_late = rpc.manager.create_session(opts3).await.unwrap();
            let init_sid_late = rt_late.session_id.clone();

            let flush_entered = Rc::new(tokio::sync::Notify::new());
            let flush_release = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((flush_entered.clone(), flush_release.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 801,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "prep_rekey_close_prov",
                        "scope": "all",
                        "models": [{ "model_id": "m1", "name": "M1" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), flush_entered.notified())
                .await
                .expect("801 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;

            let mut opts2 = opts.clone();
            opts2.cwd = ws2.path().to_owned();
            let rt_early = rpc.manager.create_session(opts2).await.unwrap();
            let sid_early = rt_early.session_id.clone();
            let _ = crate::rpc::call_service(&rt_late.host, "session", "switch", vec![json!({"kind": "new"})])
                .await
                .unwrap();
            let sid_late =
                rt_late.host.kernel.event_log().session_identity().0.expect("mid_sid_late after session.switch");
            assert!(
                sid_early < sid_late && sid_late != init_sid_late,
                "expected switched late session id to differ from init_sid_late and sort after sid_early"
            );

            let err_early = Rc::new(std::cell::Cell::new(0usize));
            let err_early_cb = {
                let err_early = err_early.clone();
                mare_shared::lua::reg::test_sync_fn(rt_early.host.lua(), move |_, ()| {
                    err_early.set(err_early.get() + 1);
                    Ok(())
                })
                .unwrap()
            };
            let (hctx_e, howner_e) =
                (rt_early.host.kernel.host_ctx().unwrap(), rt_early.host.kernel.host_owner().unwrap());
            let _err_early_off = rt_early
                .host
                .kernel
                .host_on(&hctx_e, howner_e, "kernel/error", err_early_cb, mare_kernel::HostOn::default())
                .unwrap();

            let err_late = Rc::new(std::cell::Cell::new(0usize));
            let err_late_cb = {
                let err_late = err_late.clone();
                mare_shared::lua::reg::test_sync_fn(rt_late.host.lua(), move |_, ()| {
                    err_late.set(err_late.get() + 1);
                    Ok(())
                })
                .unwrap()
            };
            let (hctx_l, howner_l) =
                (rt_late.host.kernel.host_ctx().unwrap(), rt_late.host.kernel.host_owner().unwrap());
            let _err_late_off = rt_late
                .host
                .kernel
                .host_on(&hctx_l, howner_l, "kernel/error", err_late_cb, mare_kernel::HostOn::default())
                .unwrap();

            let hook_entered = Rc::new(tokio::sync::Notify::new());
            let hook_release = Rc::new(tokio::sync::Notify::new());
            {
                let lua_e = rt_early.host.lua();
                let entered = hook_entered.clone();
                let release = hook_release.clone();
                let barrier = mare_shared::lua::reg::test_async_fn(lua_e, move |_, ()| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(())
                    }
                })
                .unwrap();
                lua_e.globals().set("_test_prep_host_ctx", hctx_e).unwrap();
                lua_e.globals().set("_test_prep_barrier", barrier).unwrap();
                lua_e
                    .load(
                        r#"
                        local llm_impl = assert(_test_prep_host_ctx.reflect:getImpl("llm")).value
                        local orig_reg = assert(llm_impl.register_provider)
                        llm_impl.register_provider = function(self_llm, caller, p)
                            local r = orig_reg(self_llm, caller, p)
                            _test_prep_barrier()
                            return r
                        end
                        "#,
                    )
                    .exec()
                    .unwrap();
            }

            let late_called = Rc::new(std::cell::Cell::new(0usize));
            {
                let lua_l = rt_late.host.lua();
                let lc = late_called.clone();
                let count_fn = mare_shared::lua::reg::test_sync_fn(lua_l, move |_, ()| {
                    lc.set(lc.get() + 1);
                    Ok(())
                })
                .unwrap();
                lua_l.globals().set("_test_late_host_ctx", hctx_l).unwrap();
                lua_l.globals().set("_test_late_count", count_fn).unwrap();
                lua_l
                    .load(
                        r#"
                        local llm_impl = assert(_test_late_host_ctx.reflect:getImpl("llm")).value
                        local orig_reg = assert(llm_impl.register_provider)
                        llm_impl.register_provider = function(self_llm, caller, p)
                            _test_late_count()
                            return orig_reg(self_llm, caller, p)
                        end
                        "#,
                    )
                    .exec()
                    .unwrap();
            }

            flush_release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), hook_entered.notified())
                .await
                .expect("prepare_scoped_registrations must enter rt_early inject");

            let reg_id =
                conn.global_registrations.borrow().by_id.keys().next().expect("pending global registration").clone();
            let cid_early = conn
                .session_ctxs
                .borrow()
                .get(&sid_early)
                .map(|(_, cid)| *cid)
                .expect("rt_early session_ctx must exist while inside register_provider");

            // 1. Rekey `rt_late` in-place via `session.switch` mid-loop so both `HostManager` and
            // `Conn` migrate `sid_late` -> `new_sid_late`, proving per-iteration re-read of live
            // `global_registrations` sees `new_sid_late` already installed and skips duplicate injection.
            let _ = crate::rpc::call_service(&rt_late.host, "session", "switch", vec![json!({"kind": "new"})])
                .await
                .unwrap();
            let new_sid_late =
                rt_late.host.kernel.event_log().session_identity().0.expect("new_sid_late after session.switch");
            assert_ne!(new_sid_late, sid_late);

            // 2. Detach `rt_early` for close before `inject_one_global_registration` returns so
            // close rollback prunes `(rt_early.host, cid_early)` from `session_ctxs` and releases `reg_id`.
            rpc.manager.begin_close(&sid_early, false, |_| {}).unwrap();
            hook_release.notify_one();

            let rep_801 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 801 {
                    break m;
                }
            };
            assert!(rep_801.get("error").is_none(), "{rep_801}");
            assert_eq!(late_called.get(), 0, "rekeyed rt_late already installed must be skipped");
            assert_eq!(err_late.get(), 0, "rt_late must emit zero kernel/error");
            assert_eq!(err_early.get(), 0, "closed rt_early rollback must emit zero kernel/error");
            assert!(
                !conn
                    .session_ctxs
                    .borrow()
                    .values()
                    .any(|(w, _)| w.upgrade().is_some_and(|h| Arc::ptr_eq(&h, &rt_early.host))),
                "closed rt_early ctx must be pruned from session_ctxs"
            );
            assert!(
                rt_early.host.kernel.owner_registrations_matching(cid_early, "rpc-reg-").is_empty(),
                "rolled-back registration on closed rt_early must be released"
            );
            {
                let globals = conn.global_registrations.borrow();
                let rec = globals.by_id.get(&reg_id).unwrap();
                assert!(
                    !rec.active_session_instances.contains(&sid_early)
                        && !rec.active_session_instances.contains(&sid_late)
                        && rec.active_session_instances.contains(&new_sid_late),
                    "active_session_instances must keep new_sid_late without closed sid_early or stale sid_late: {:?}",
                    rec.active_session_instances
                );
            }
            let model_rep = call_rpc(
                &mut cw,
                &mut cr,
                802,
                "llm.get_model",
                json!({ "session_id": new_sid_late, "ref": "prep_rekey_close_prov/m1" }),
            )
            .await;
            assert!(model_rep.get("error").is_none(), "{model_rep}");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn initial_scoped_registrations_resolve_live_sid_across_concurrent_rekey() {
    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let sid1 = rt1.session_id.clone();
            let host1 = rt1.host.clone();
            let rpc = RpcRuntime::new(manager, opts.clone(), host1.clone(), Some(sid1.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");

            let mut opts2 = opts.clone();
            opts2.cwd = ws2.path().to_owned();
            let rt2 = rpc.manager.create_session(opts2).await.unwrap();
            assert!(rt1.session_id < rt2.session_id);

            let err1 = Rc::new(std::cell::Cell::new(0usize));
            let err1_cb = {
                let err1 = err1.clone();
                mare_shared::lua::reg::test_sync_fn(host1.lua(), move |_, ()| {
                    err1.set(err1.get() + 1);
                    Ok(())
                })
                .unwrap()
            };
            let (hctx1, howner1) = (host1.kernel.host_ctx().unwrap(), host1.kernel.host_owner().unwrap());
            let _err1_off =
                host1.kernel.host_on(&hctx1, howner1, "kernel/error", err1_cb, mare_kernel::HostOn::default()).unwrap();

            // 1. `services.register` (`scope = "all"`): pause inside `rt2`'s `ensure_session_ctx`
            // (`rpc.connect`) while `rt1` rekeys via `session.switch` before `global_registrations.insert`.
            let svc_entered = Rc::new(tokio::sync::Notify::new());
            let svc_release = Rc::new(tokio::sync::Notify::new());
            let (hctx2, _) = (rt2.host.kernel.host_ctx().unwrap(), rt2.host.kernel.host_owner().unwrap());
            {
                let lua2 = rt2.host.lua();
                let entered = svc_entered.clone();
                let release = svc_release.clone();
                let barrier = mare_shared::lua::reg::test_async_fn(lua2, move |_, ()| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(())
                    }
                })
                .unwrap();
                lua2.globals().set("_test_svc_host_ctx", &hctx2).unwrap();
                lua2.globals().set("_test_svc_barrier", barrier).unwrap();
                lua2.load(
                    r#"
                    local rpc_impl = assert(_test_svc_host_ctx.reflect:getImpl("rpc")).value
                    local orig_connect = assert(rpc_impl.connect)
                    local hold = true
                    rpc_impl.connect = function(self_rpc, ctx_id)
                        if hold then
                            hold = false
                            _test_svc_barrier()
                        end
                        return orig_connect(self_rpc, ctx_id)
                    end
                    "#,
                )
                .exec()
                .unwrap();
            }

            let svc_flush_entered = Rc::new(tokio::sync::Notify::new());
            let svc_flush_release = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((svc_flush_entered.clone(), svc_flush_release.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 901,
                    "method": methods::SERVICES_REGISTER,
                    "params": {
                        "name": "init-rekey-svc",
                        "scope": "all",
                        "methods": {
                            "ping": {
                                "doc": "ping",
                                "scope": "session",
                                "parameters": { "type": "object", "properties": {}, "additionalProperties": false },
                                "result": { "type": "object", "properties": { "ok": { "type": "boolean" } }, "required": ["ok"] },
                                "order": []
                            }
                        }
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), svc_entered.notified())
                .await
                .expect("services.register must pause inside rt2 connect");

            let _ = crate::rpc::call_service(&host1, "session", "switch", vec![json!({"kind": "new"})]).await.unwrap();
            let sid1_after_svc =
                host1.kernel.event_log().session_identity().0.expect("sid1_after_svc after session.switch");
            assert_ne!(sid1_after_svc, sid1);
            svc_release.notify_one();

            tokio::time::timeout(Duration::from_secs(5), svc_flush_entered.notified())
                .await
                .expect("901 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;
            {
                let globals = conn.global_registrations.borrow();
                let rec = globals
                    .by_id
                    .values()
                    .find(|r| matches!(&r.kind, GlobalRegistrationKind::Service { definition } if definition.name == "init-rekey-svc"))
                    .expect("service registration inserted before flush");
                assert!(
                    !rec.active_session_instances.contains(&sid1)
                        && rec.active_session_instances.contains(&sid1_after_svc),
                    "services.register must record live sid1_after_svc instead of stale sid1: {:?}",
                    rec.active_session_instances
                );
            }
            svc_flush_release.notify_one();
            let rep_901 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 901 {
                    break m;
                }
            };
            assert!(rep_901.get("error").is_none(), "{rep_901}");

            // Switch `rt2` once so `rt1` (`sid1_after_svc`) stays sorted before `rt2` in `targets`,
            // ensuring `902` installs on `rt1` first and pauses on `rt2` before `global_registrations.insert`.
            let _ = crate::rpc::call_service(&rt2.host, "session", "switch", vec![json!({"kind": "new"})]).await.unwrap();
            let sid2_after_svc =
                rt2.host.kernel.event_log().session_identity().0.expect("sid2_after_svc after session.switch");
            assert!(sid1_after_svc < sid2_after_svc);

            // 2. `llm.register_provider` (`scope = "all"`): pause after `rt2`'s `register_provider`
            // inside `supports_registration_scope` while `rt1` rekeys via `session.switch` before
            // `global_registrations.insert`.
            let prov_entered = Rc::new(tokio::sync::Notify::new());
            let prov_release = Rc::new(tokio::sync::Notify::new());
            {
                let lua2 = rt2.host.lua();
                let entered = prov_entered.clone();
                let release = prov_release.clone();
                let barrier = mare_shared::lua::reg::test_async_fn(lua2, move |_, ()| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(())
                    }
                })
                .unwrap();
                lua2.globals().set("_test_prov_host_ctx", hctx2).unwrap();
                lua2.globals().set("_test_prov_barrier", barrier).unwrap();
                lua2.load(
                    r#"
                    local llm_impl = assert(_test_prov_host_ctx.reflect:getImpl("llm")).value
                    local orig_reg = assert(llm_impl.register_provider)
                    local hold = true
                    llm_impl.register_provider = function(self_llm, caller, p)
                        local r = orig_reg(self_llm, caller, p)
                        if hold then
                            hold = false
                            _test_prov_barrier()
                        end
                        return r
                    end
                    "#,
                )
                .exec()
                .unwrap();
            }

            let prov_flush_entered = Rc::new(tokio::sync::Notify::new());
            let prov_flush_release = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((prov_flush_entered.clone(), prov_flush_release.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 902,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "init_rekey_prov",
                        "scope": "all",
                        "models": [{ "model_id": "m1", "name": "M1" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), prov_entered.notified())
                .await
                .expect("llm.register_provider must pause inside rt2 install");

            let rt1_called = Rc::new(std::cell::Cell::new(0usize));
            {
                let lua1 = host1.lua();
                let rc = rt1_called.clone();
                let count_fn = mare_shared::lua::reg::test_sync_fn(lua1, move |_, ()| {
                    rc.set(rc.get() + 1);
                    Ok(())
                })
                .unwrap();
                lua1.globals().set("_test_rt1_host_ctx", hctx1).unwrap();
                lua1.globals().set("_test_rt1_count", count_fn).unwrap();
                lua1.load(
                    r#"
                    local llm_impl = assert(_test_rt1_host_ctx.reflect:getImpl("llm")).value
                    local orig_reg = assert(llm_impl.register_provider)
                    llm_impl.register_provider = function(self_llm, caller, p)
                        _test_rt1_count()
                        return orig_reg(self_llm, caller, p)
                    end
                    "#,
                )
                .exec()
                .unwrap();
            }

            let _ = crate::rpc::call_service(&host1, "session", "switch", vec![json!({"kind": "new"})]).await.unwrap();
            let sid1_after_prov =
                host1.kernel.event_log().session_identity().0.expect("sid1_after_prov after session.switch");
            assert_ne!(sid1_after_prov, sid1_after_svc);
            prov_release.notify_one();

            tokio::time::timeout(Duration::from_secs(5), prov_flush_entered.notified())
                .await
                .expect("902 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;
            {
                let globals = conn.global_registrations.borrow();
                let rec = globals
                    .by_id
                    .values()
                    .find(|r| {
                        matches!(
                            &r.kind,
                            GlobalRegistrationKind::Contract { service, method, validated_arguments, .. }
                                if service == "llm"
                                    && method == "register_provider"
                                    && validated_arguments.get("provider").and_then(J::as_str) == Some("init_rekey_prov")
                        )
                    })
                    .expect("provider registration inserted before flush");
                assert!(
                    !rec.active_session_instances.contains(&sid1_after_svc)
                        && rec.active_session_instances.contains(&sid1_after_prov),
                    "supports_registration_scope must record live sid1_after_prov: {:?}",
                    rec.active_session_instances
                );
            }
            prov_flush_release.notify_one();
            let rep_902 = loop {
                let m = rpc_read(&mut cr).await;
                if m["id"] == 902 {
                    break m;
                }
            };
            assert!(rep_902.get("error").is_none(), "{rep_902}");
            assert_eq!(rt1_called.get(), 0, "prepare_scoped_registrations must not double-inject onto rekeyed rt1");
            assert_eq!(err1.get(), 0, "concurrent rekey during initial registration must emit zero kernel/error");

            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}

#[tokio::test]
async fn disconnect_during_scoped_registration_keeps_ctx_for_full_owner_teardown() {
    let ws1 = tempfile::tempdir().unwrap();
    let ws2 = tempfile::tempdir().unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let opts = mare_host::HostOptions {
                cwd: ws1.path().to_owned(),
                mode: mare_plugin::Mode::Rpc,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: true,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            };
            let manager = mare_host::HostManager::new();
            let rt1 = manager.create_session(opts.clone()).await.unwrap();
            let host1 = rt1.host.clone();
            let rpc = RpcRuntime::new(manager, opts.clone(), host1.clone(), Some(rt1.session_id.clone()), false);

            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve_inner(
                rpc.clone(),
                sr,
                sw,
                Principal::Owner { remote_admin: true },
                false,
                None,
                std::future::pending(),
            ));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let init = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "initialize",
                json!({"protocol_version": "3.0", "capabilities": { "callbacks": true }}),
            )
            .await;
            assert!(init.get("error").is_none(), "{init}");

            let conn = rpc.connections.borrow().values().next().and_then(|w| w.upgrade()).expect("live rpc Conn");

            let flush_entered = Rc::new(tokio::sync::Notify::new());
            let flush_release = Rc::new(tokio::sync::Notify::new());
            *conn.test_flush_barrier.borrow_mut() = Some((flush_entered.clone(), flush_release.clone()));
            rpc_send(
                &mut cw,
                json!({
                    "jsonrpc": "2.0",
                    "id": 951,
                    "method": "llm.register_provider",
                    "params": {
                        "provider": "dc_scoped_prov",
                        "scope": "all",
                        "models": [{ "model_id": "m1", "name": "M1" }]
                    }
                }),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), flush_entered.notified())
                .await
                .expect("951 must reach flush barrier");
            *conn.test_flush_barrier.borrow_mut() = None;

            let mut opts2 = opts.clone();
            opts2.cwd = ws2.path().to_owned();
            let rt2 = rpc.manager.create_session(opts2).await.unwrap();
            let sid2 = rt2.session_id.clone();

            // Pre-install an owner-bound baseline provider on `rt2`'s `session_ctx` so we can verify
            // disconnect teardown disposes the entire owner `cid2`, not just `reg_id`.
            let cid2 = conn.ensure_session_ctx(&sid2, &rt2.host).await.unwrap();
            let base_id = "rpc-reg-preexisting-baseline";
            let _ = rt2
                .host
                .kernel
                .call_service_export_with_id(
                    cid2,
                    None,
                    "llm",
                    "register_provider",
                    json!({
                        "provider": "preexisting_dc_prov",
                        "models": [{ "model_id": "m1", "name": "M1" }]
                    }),
                    tokio_util::sync::CancellationToken::new(),
                    Some(base_id.to_owned()),
                )
                .await
                .unwrap();
            assert_eq!(rt2.host.kernel.owner_registrations_matching(cid2, base_id), vec![base_id.to_owned()]);

            let err2 = Rc::new(std::cell::Cell::new(0usize));
            let err2_cb = {
                let err2 = err2.clone();
                mare_shared::lua::reg::test_sync_fn(rt2.host.lua(), move |_, ()| {
                    err2.set(err2.get() + 1);
                    Ok(())
                })
                .unwrap()
            };
            let (hctx2, howner2) = (rt2.host.kernel.host_ctx().unwrap(), rt2.host.kernel.host_owner().unwrap());
            let _err2_off = rt2
                .host
                .kernel
                .host_on(&hctx2, howner2, "kernel/error", err2_cb, mare_kernel::HostOn::default())
                .unwrap();

            let hook_entered = Rc::new(tokio::sync::Notify::new());
            let hook_release = Rc::new(tokio::sync::Notify::new());
            {
                let lua2 = rt2.host.lua();
                let entered = hook_entered.clone();
                let release = hook_release.clone();
                let barrier = mare_shared::lua::reg::test_async_fn(lua2, move |_, ()| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(())
                    }
                })
                .unwrap();
                lua2.globals().set("_test_dc_host_ctx", hctx2).unwrap();
                lua2.globals().set("_test_dc_barrier", barrier).unwrap();
                lua2.load(
                    r#"
                    local llm_impl = assert(_test_dc_host_ctx.reflect:getImpl("llm")).value
                    local orig_reg = assert(llm_impl.register_provider)
                    llm_impl.register_provider = function(self_llm, caller, p)
                        local r = orig_reg(self_llm, caller, p)
                        _test_dc_barrier()
                        return r
                    end
                    "#,
                )
                .exec()
                .unwrap();
            }

            flush_release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), hook_entered.notified())
                .await
                .expect("prepare_scoped_registrations must enter rt2 inject");

            let dc_entered = Rc::new(tokio::sync::Notify::new());
            let dc_release = Rc::new(tokio::sync::Notify::new());
            *conn.test_disconnect_barrier.borrow_mut() = Some((dc_entered.clone(), dc_release.clone()));
            drop((cw, cr));
            tokio::time::timeout(Duration::from_secs(5), dc_entered.notified())
                .await
                .expect("disconnect must reach test_disconnect_barrier with conn.closed == true");
            assert!(conn.closed.get());

            hook_release.notify_one();
            let _reg_done = tokio::time::timeout(Duration::from_secs(5), conn.reg_gate.acquire())
                .await
                .expect("951 must release reg_gate after conn.closed return")
                .unwrap();
            assert!(
                conn.session_ctxs.borrow().contains_key(&sid2),
                "connection-close must preserve sid2 in session_ctxs until drain_all_ctxs"
            );
            drop(_reg_done);

            dc_release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), server_task).await.unwrap().unwrap();
            assert!(conn.session_ctxs.borrow().is_empty(), "drain_all_ctxs must drain all session_ctxs");
            assert!(
                rt2.host.kernel.owner_registrations_matching(cid2, "").is_empty(),
                "disconnect drain_all_ctxs must tear down both preexisting and new registrations on cid2"
            );
            assert_eq!(err2.get(), 0, "disconnect during prepare_scoped_registrations must emit zero kernel/error");
            let _ = rpc.manager.shutdown_all().await;
        })
        .await;
}
