use super::*;

#[tokio::test]
async fn rpc_fs_enforces_sandbox_deny_read_and_symlink_protection() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let outside_file = outside.path().join("outside.txt");
            std::fs::write(&outside_file, "secret-outside").unwrap();
            std::fs::create_dir_all(ws.path().join("sub")).unwrap();
            std::fs::create_dir_all(ws.path().join(".git")).unwrap();
            std::fs::write(ws.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(ws.path().join("secret.txt"), "top-secret").unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(outside.path(), ws.path().join("escape_link")).unwrap();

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
            set_lua_sandbox(
                &host,
                r#"{ level = "workspace-write", exclude_slash_tmp = true, exclude_tmpdir_env_var = true, restrict_read = true, deny_read = { "secret.txt" } }"#,
            );

            // Peer connection must not access fs.* or process.* without peer.allow.
            let (p_client, p_server) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_server);
            let peer_task = tokio::task::spawn_local(serve(host.clone(), psr, psw, false, std::future::pending()));
            let (pcr, mut pcw) = tokio::io::split(p_client);
            let mut pcr = BufReader::new(pcr);
            let _ = call_rpc(&mut pcw, &mut pcr, 0, "initialize", json!({"capabilities": {}})).await;
            let peer_deny = call_rpc(&mut pcw, &mut pcr, 1, "fs.read", json!({"path": "secret.txt"})).await;
            assert_eq!(peer_deny["error"]["data"]["code"], "denied", "{peer_deny}");
            drop(pcr);
            drop(pcw);
            peer_task.await.unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;
            assert_eq!(init["result"]["protocolVersion"], proto::PROTOCOL_VERSION);
            let methods: Vec<&str> =
                init["result"]["capabilities"]["methods"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            for m in ["fs.read", "fs.write", "fs.list", "fs.stat", "fs.watch", "fs.unwatch", "process.spawn"] {
                assert!(methods.contains(&m), "missing {m} in {methods:?}");
            }

            // Allowed write + read + stat + max_bytes enforcement.
            let payload = STANDARD.encode(b"hello-c18");
            let wr =
                call_rpc(&mut cw, &mut cr, 2, "fs.write", json!({"path": "sub/a.txt", "data_base64": payload, "atomic": true}))
                    .await;
            assert!(wr.get("error").is_none(), "{wr}");

            let rd = call_rpc(&mut cw, &mut cr, 3, "fs.read", json!({"path": "sub/a.txt"})).await;
            assert_eq!(STANDARD.decode(rd["result"]["data_base64"].as_str().unwrap()).unwrap(), b"hello-c18");

            let capped =
                call_rpc(&mut cw, &mut cr, 4, "fs.read", json!({"path": "sub/a.txt", "max_bytes": 4})).await;
            assert!(capped.get("error").is_some(), "oversized read must fail: {capped}");

            let st = call_rpc(&mut cw, &mut cr, 5, "fs.stat", json!({"path": "sub/a.txt"})).await;
            assert_eq!(st["result"]["is_file"], true);
            assert_eq!(st["result"]["size"], 9);

            // Denied writes: outside workspace, protected .git, and symlink escape.
            let bad_out = call_rpc(
                &mut cw,
                &mut cr,
                6,
                "fs.write",
                json!({"path": outside.path().join("bad.txt"), "data_base64": payload}),
            )
            .await;
            assert!(bad_out.get("error").is_some(), "{bad_out}");
            assert!(!outside.path().join("bad.txt").exists());

            let bad_git = call_rpc(
                &mut cw,
                &mut cr,
                7,
                "fs.write",
                json!({"path": ".git/HEAD", "data_base64": payload}),
            )
            .await;
            assert!(bad_git.get("error").is_some(), "{bad_git}");
            assert_eq!(std::fs::read_to_string(ws.path().join(".git/HEAD")).unwrap(), "ref: refs/heads/main\n");

            #[cfg(unix)]
            {
                let bad_link = call_rpc(
                    &mut cw,
                    &mut cr,
                    8,
                    "fs.write",
                    json!({"path": "escape_link/sym.txt", "data_base64": payload}),
                )
                .await;
                assert!(bad_link.get("error").is_some(), "{bad_link}");
                assert!(!outside.path().join("sym.txt").exists());
            }

            // Denied reads: deny_read + outside restrict_read + fs.list filtering.
            let deny_secret = call_rpc(&mut cw, &mut cr, 9, "fs.read", json!({"path": "secret.txt"})).await;
            assert!(deny_secret.get("error").is_some(), "{deny_secret}");

            let deny_outside = call_rpc(&mut cw, &mut cr, 10, "fs.read", json!({"path": outside_file})).await;
            assert!(deny_outside.get("error").is_some(), "{deny_outside}");

            let listed = call_rpc(&mut cw, &mut cr, 11, "fs.list", json!({"path": "."})).await;
            let names: Vec<&str> = listed["result"]["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e["file_name"].as_str())
                .collect();
            assert!(names.contains(&"sub"), "{names:?}");
            assert!(!names.contains(&"secret.txt"), "deny_read leaked in fs.list: {names:?}");

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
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
            std::fs::write(&target, "before-v1").unwrap();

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

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;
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
            set_lua_sandbox(&host, r#"{ level = "workspace-write", deny_read = { "secret.txt" } }"#);

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;
            let watch = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "."})).await;
            let watch_id = watch["result"]["watchId"].as_str().unwrap().to_string();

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
            assert_eq!(changed["watchId"], watch_id);
            let paths: Vec<&str> = changed["changedPaths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| p.ends_with("visible.txt")), "{paths:?}");
            assert!(!paths.iter().any(|p| p.ends_with("secret.txt")), "deny_read leaked in fs/changed: {paths:?}");

            let unwatch = call_rpc(&mut cw, &mut cr, 4, "fs.unwatch", json!({"watchId": watch_id})).await;
            assert!(unwatch.get("error").is_none(), "{unwatch}");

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
            set_lua_sandbox(&host, r#"{ level = "workspace-write", deny_read = { ".git/secret", "guarded.txt" } }"#);

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;
            let watch = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "."})).await;
            assert!(watch["result"].get("truncated").is_none(), "{watch}");
            let watch_id = watch["result"]["watchId"].as_str().unwrap().to_string();

            // 1. Readable .git/HEAD changes are reported; denied .git/secret is filtered.
            std::fs::write(ws.path().join(".git/secret"), "changed-token").unwrap();
            std::fs::write(ws.path().join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
            let changed = next_notification(&mut cr, "fs/changed").await;
            assert_eq!(changed["watchId"], watch_id);
            let paths: Vec<&str> = changed["changedPaths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| p.ends_with(".git/HEAD")), "{paths:?}");
            assert!(!paths.iter().any(|p| p.ends_with(".git/secret")), "{paths:?}");

            // 2. Relaxing policy reveals guarded.txt on next poll.
            set_lua_sandbox(&host, r#"{ level = "workspace-write", deny_read = { ".git/secret" } }"#);
            let revealed = next_notification(&mut cr, "fs/changed").await;
            let paths: Vec<&str> = revealed["changedPaths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| p.ends_with("guarded.txt")), "{paths:?}");

            // 3. Tightening policy suppresses subsequent edits to trigger.txt.
            set_lua_sandbox(&host, r#"{ level = "workspace-write", deny_read = { ".git/secret", "trigger.txt" } }"#);
            let removed = next_notification(&mut cr, "fs/changed").await;
            let paths: Vec<&str> = removed["changedPaths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| p.ends_with("trigger.txt")), "{paths:?}");

            std::fs::write(ws.path().join("trigger.txt"), "edited-while-denied").unwrap();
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
            let after_deny = next_notification_with_buf(&mut cr, "fs/changed", &mut buf).await;
            let paths: Vec<&str> =
                after_deny["changedPaths"].as_array().unwrap().iter().filter_map(J::as_str).collect();
            assert!(paths.iter().any(|p| p.ends_with("guarded.txt")), "{paths:?}");
            assert!(!paths.iter().any(|p| p.ends_with("trigger.txt")), "denied edit leaked: {paths:?}");

            let _ = call_rpc(&mut cw, &mut cr, 4, "fs.unwatch", json!({"watchId": watch_id})).await;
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

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;

            // 1. Initial snapshot >8192 entries reports truncated: true.
            let watch_big = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "big"})).await;
            assert_eq!(watch_big["result"]["truncated"], true, "{watch_big}");
            let big_id = watch_big["result"]["watchId"].as_str().unwrap().to_string();
            let _ = call_rpc(&mut cw, &mut cr, 3, "fs.unwatch", json!({"watchId": big_id})).await;

            // 2. Growing past 8192 entries during watch signals truncated: true on fs/changed.
            let watch_grow = call_rpc(&mut cw, &mut cr, 4, "fs.watch", json!({"path": "growing"})).await;
            assert!(watch_grow["result"].get("truncated").is_none(), "{watch_grow}");
            let grow_id = watch_grow["result"]["watchId"].as_str().unwrap().to_string();
            for i in 8190..8200 {
                std::fs::write(growing.join(format!("g_{i:04}.txt")), "").unwrap();
            }
            loop {
                let note = next_notification(&mut cr, "fs/changed").await;
                if note["watchId"] == grow_id && note.get("truncated").and_then(J::as_bool) == Some(true) {
                    break;
                }
            }
            let _ = call_rpc(&mut cw, &mut cr, 5, "fs.unwatch", json!({"watchId": grow_id})).await;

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

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;
            let watch = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "."})).await;
            assert!(watch.get("error").is_none(), "{watch}");
            assert_eq!(fs_rpc::active_watch_count(), 1);

            std::fs::write(ws.path().join("a.txt"), "2").unwrap();
            let changed = next_notification(&mut cr, "fs/changed").await;
            assert_eq!(changed["watchId"], watch["result"]["watchId"]);

            // Disconnect without calling fs.unwatch; watch task must be aborted and reaped.
            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(fs_rpc::active_watch_count(), 0, "watch task must be gone after disconnect");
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

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;

            // 1. Direct fs.watch on an unreadable 0111 directory must fail with an error.
            let direct = call_rpc(&mut cw, &mut cr, 2, "fs.watch", json!({"path": "unreadable"})).await;
            assert!(direct.get("error").is_some(), "unreadable root must not succeed: {direct}");

            // 2. Watching "." containing a 0111 subdirectory must report truncated: true.
            let root_watch = call_rpc(&mut cw, &mut cr, 3, "fs.watch", json!({"path": "."})).await;
            assert!(root_watch.get("error").is_none(), "{root_watch}");
            assert_eq!(
                root_watch["result"]["truncated"], true,
                "unreadable subdir must mark watch truncated: {root_watch}"
            );
            let root_id = root_watch["result"]["watchId"].as_str().unwrap().to_string();
            let _ = call_rpc(&mut cw, &mut cr, 4, "fs.unwatch", json!({"watchId": root_id})).await;

            // 3. A subdirectory becoming 0111 during watch emits fs/changed with truncated: true.
            let parent_watch = call_rpc(&mut cw, &mut cr, 5, "fs.watch", json!({"path": "parent"})).await;
            assert!(parent_watch["result"].get("truncated").is_none(), "{parent_watch}");
            let parent_id = parent_watch["result"]["watchId"].as_str().unwrap().to_string();
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o111)).unwrap();
            loop {
                let note = next_notification(&mut cr, "fs/changed").await;
                if note["watchId"] == parent_id && note.get("truncated").and_then(J::as_bool) == Some(true) {
                    break;
                }
            }

            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(fs_rpc::active_watch_count(), 0);
            host.shutdown().await;
        })
        .await;
}
