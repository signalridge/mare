use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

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

async fn call_rpc_with_buf(
    cw: &mut (impl AsyncWrite + Unpin),
    cr: &mut (impl AsyncBufReadExt + Unpin),
    id: u64,
    method: &str,
    params: J,
    buf: &mut Vec<J>,
) -> J {
    rpc_send(cw, json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await;
    loop {
        let msg = rpc_read(cr).await;
        if msg.get("id").and_then(J::as_u64) == Some(id) {
            return msg;
        }
        buf.push(msg);
    }
}

async fn next_notification_with_buf(cr: &mut (impl AsyncBufReadExt + Unpin), method: &str, buf: &mut Vec<J>) -> J {
    if let Some(idx) = buf.iter().position(|m| m.get("method").and_then(J::as_str) == Some(method)) {
        return buf.remove(idx)["params"].clone();
    }
    next_notification(cr, method).await
}

fn set_lua_sandbox(host: &Host, spec: &str) {
    host.lua().load(format!(r#"mare.proc.sandbox.set_current(mare.proc.sandbox.policy({spec}))"#)).exec().unwrap();
}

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
            let peer_deny = call_rpc(&mut pcw, &mut pcr, 1, "fs.read", json!({"path": "secret.txt"})).await;
            assert_eq!(peer_deny["error"]["code"], codes::METHOD_NOT_FOUND, "{peer_deny}");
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

            // Allowed write + read + stat + maxBytes enforcement.
            let payload = STANDARD.encode(b"hello-c18");
            let wr =
                call_rpc(&mut cw, &mut cr, 2, "fs.write", json!({"path": "sub/a.txt", "dataBase64": payload, "atomic": true}))
                    .await;
            assert!(wr.get("error").is_none(), "{wr}");

            let rd = call_rpc(&mut cw, &mut cr, 3, "fs.read", json!({"path": "sub/a.txt"})).await;
            assert_eq!(STANDARD.decode(rd["result"]["dataBase64"].as_str().unwrap()).unwrap(), b"hello-c18");

            let capped =
                call_rpc(&mut cw, &mut cr, 4, "fs.read", json!({"path": "sub/a.txt", "maxBytes": 4})).await;
            assert!(capped.get("error").is_some(), "oversized read must fail: {capped}");

            let st = call_rpc(&mut cw, &mut cr, 5, "fs.stat", json!({"path": "sub/a.txt"})).await;
            assert_eq!(st["result"]["isFile"], true);
            assert_eq!(st["result"]["size"], 9);

            // Denied writes: outside workspace, protected .git, and symlink escape.
            let bad_out = call_rpc(
                &mut cw,
                &mut cr,
                6,
                "fs.write",
                json!({"path": outside.path().join("bad.txt"), "dataBase64": payload}),
            )
            .await;
            assert!(bad_out.get("error").is_some(), "{bad_out}");
            assert!(!outside.path().join("bad.txt").exists());

            let bad_git = call_rpc(
                &mut cw,
                &mut cr,
                7,
                "fs.write",
                json!({"path": ".git/HEAD", "dataBase64": payload}),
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
                    json!({"path": "escape_link/sym.txt", "dataBase64": payload}),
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
            let names: Vec<&str> = listed["result"]["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e["fileName"].as_str())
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
                json!({"path": "tracked.txt", "dataBase64": STANDARD.encode(b"after-v2"), "atomic": true}),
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
                json!({"path": "visible.txt", "dataBase64": STANDARD.encode(b"updated")}),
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
async fn rpc_process_piped_pty_sandbox_and_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let outside_target = outside.path().join("escape.txt");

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

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;

            // 1. Piped process: write stdin + closeStdin -> stdout/stderr deltas + exit 0.
            let sp = call_rpc(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({"processHandle": "p1", "command": ["sh", "-c", "cat; echo errline >&2"], "tty": false}),
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");
            let pw = call_rpc(
                &mut cw,
                &mut cr,
                3,
                "process.write",
                json!({"processHandle": "p1", "dataBase64": STANDARD.encode(b"piped-in\n"), "closeStdin": true}),
            )
            .await;
            assert!(pw.get("error").is_none(), "{pw}");

            let mut out = String::new();
            let mut err = String::new();
            loop {
                let msg = rpc_read(&mut cr).await;
                match msg.get("method").and_then(J::as_str) {
                    Some("process/outputDelta") if msg["params"]["processHandle"] == "p1" => {
                        let chunk = String::from_utf8_lossy(
                            &STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap(),
                        )
                        .into_owned();
                        if msg["params"]["stream"] == "stderr" {
                            err.push_str(&chunk);
                        } else {
                            out.push_str(&chunk);
                        }
                    }
                    Some("process/exited") if msg["params"]["processHandle"] == "p1" => {
                        assert_eq!(msg["params"]["exitCode"], 0);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(out.contains("piped-in"), "stdout: {out:?}");
            assert!(err.contains("errline"), "stderr: {err:?}");

            // 2. Sandbox enforcement: spawned child cannot write outside writable roots.
            let escape_cmd = format!("echo x > '{}'", outside_target.display());
            let sb_sp = call_rpc(
                &mut cw,
                &mut cr,
                4,
                "process.spawn",
                json!({"processHandle": "p-sb", "command": ["sh", "-c", escape_cmd], "tty": false}),
            )
            .await;
            assert!(sb_sp.get("error").is_none(), "{sb_sp}");
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg.get("method").and_then(J::as_str) == Some("process/exited")
                    && msg["params"]["processHandle"] == "p-sb"
                {
                    assert_ne!(msg["params"]["exitCode"], 0, "sandbox must refuse outside write");
                    break;
                }
            }
            assert!(!outside_target.exists(), "outside file must not be written by sandboxed process");

            // 3. PTY process: resize + write + output + exit.
            let pty_sp = call_rpc(
                &mut cw,
                &mut cr,
                5,
                "process.spawn",
                json!({
                    "processHandle": "p-pty",
                    "command": ["sh", "-c", "read line; echo pty:$line"],
                    "tty": true,
                    "size": {"rows": 24, "cols": 80}
                }),
            )
            .await;
            assert!(pty_sp.get("error").is_none(), "{pty_sp}");
            let rz = call_rpc(
                &mut cw,
                &mut cr,
                6,
                "process.resize",
                json!({"processHandle": "p-pty", "size": {"rows": 40, "cols": 120}}),
            )
            .await;
            assert!(rz.get("error").is_none(), "{rz}");
            let pty_w = call_rpc(
                &mut cw,
                &mut cr,
                7,
                "process.write",
                json!({"processHandle": "p-pty", "dataBase64": STANDARD.encode(b"hi-pty\n")}),
            )
            .await;
            assert!(pty_w.get("error").is_none(), "{pty_w}");
            let mut pty_out = String::new();
            loop {
                let msg = rpc_read(&mut cr).await;
                match msg.get("method").and_then(J::as_str) {
                    Some("process/outputDelta") if msg["params"]["processHandle"] == "p-pty" => {
                        let bytes = STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap();
                        pty_out.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    Some("process/exited") if msg["params"]["processHandle"] == "p-pty" => {
                        assert_eq!(msg["params"]["exitCode"], 0);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(pty_out.contains("pty:hi-pty"), "pty output: {pty_out:?}");

            // 4. process.kill terminates a running process.
            let kill_sp = call_rpc(
                &mut cw,
                &mut cr,
                8,
                "process.spawn",
                json!({"processHandle": "p-kill", "command": ["cat"], "tty": false}),
            )
            .await;
            assert!(kill_sp.get("error").is_none(), "{kill_sp}");
            let kl = call_rpc(&mut cw, &mut cr, 9, "process.kill", json!({"processHandle": "p-kill"})).await;
            assert!(kl.get("error").is_none(), "{kl}");
            let exited = next_notification(&mut cr, "process/exited").await;
            assert_eq!(exited["processHandle"], "p-kill");

            // 5. Disconnect kills and reaps lingering processes cleanly.
            let linger = call_rpc(
                &mut cw,
                &mut cr,
                10,
                "process.spawn",
                json!({"processHandle": "p-linger", "command": ["sh", "-c", "echo ready; exec cat"], "tty": false}),
            )
            .await;
            assert!(linger.get("error").is_none(), "{linger}");
            let linger_pid = proc_rpc::last_spawned_pid();
            assert_ne!(linger_pid, 0);
            assert_eq!(proc_rpc::active_proc_count(), 1);
            let mut linger_out = String::new();
            loop {
                let msg = rpc_read(&mut cr).await;
                if msg.get("method").and_then(J::as_str) == Some("process/outputDelta")
                    && msg["params"]["processHandle"] == "p-linger"
                {
                    let bytes = STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap();
                    linger_out.push_str(&String::from_utf8_lossy(&bytes));
                    if linger_out.contains("ready") {
                        break;
                    }
                }
            }
            #[cfg(unix)]
            assert!(
                std::process::Command::new("kill").args(["-0", &linger_pid.to_string()]).status().unwrap().success(),
                "lingering process {linger_pid} should be alive before disconnect"
            );

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(proc_rpc::active_proc_count(), 0, "process task must be gone after disconnect");
            #[cfg(unix)]
            assert!(
                !std::process::Command::new("kill").args(["-0", &linger_pid.to_string()]).status().unwrap().success(),
                "lingering process {linger_pid} must be dead after disconnect"
            );
            #[cfg(target_os = "linux")]
            assert!(
                !std::path::Path::new(&format!("/proc/{linger_pid}")).exists(),
                "lingering process {linger_pid} must be reaped (not zombie) after disconnect"
            );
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
                json!({"path": "guarded.txt", "dataBase64": STANDARD.encode(b"after-deny")}),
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

#[tokio::test]
async fn rpc_process_write_pty_close_stdin_writes_zero_bytes_on_error() {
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
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}})).await;

            let sp = call_rpc(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({
                    "processHandle": "p-pty-err",
                    "command": ["sh", "-c", "read line; echo got:$line"],
                    "tty": true,
                    "size": {"rows": 24, "cols": 80}
                }),
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");

            // Failing write with closeStdin=true on a PTY must not write any bytes.
            let bad_w = call_rpc(
                &mut cw,
                &mut cr,
                3,
                "process.write",
                json!({
                    "processHandle": "p-pty-err",
                    "dataBase64": STANDARD.encode(b"forbidden\n"),
                    "closeStdin": true
                }),
            )
            .await;
            assert!(bad_w.get("error").is_some(), "closeStdin=true on PTY must fail: {bad_w}");

            // Subsequent valid write must be the first data the child receives.
            let ok_w = call_rpc(
                &mut cw,
                &mut cr,
                4,
                "process.write",
                json!({
                    "processHandle": "p-pty-err",
                    "dataBase64": STANDARD.encode(b"allowed\n")
                }),
            )
            .await;
            assert!(ok_w.get("error").is_none(), "{ok_w}");

            let mut pty_out = String::new();
            loop {
                let msg = rpc_read(&mut cr).await;
                match msg.get("method").and_then(J::as_str) {
                    Some("process/outputDelta") if msg["params"]["processHandle"] == "p-pty-err" => {
                        let bytes = STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap();
                        pty_out.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    Some("process/exited") if msg["params"]["processHandle"] == "p-pty-err" => {
                        assert_eq!(msg["params"]["exitCode"], 0);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(!pty_out.contains("forbidden"), "failed write must send 0 bytes: {pty_out:?}");
            assert!(pty_out.contains("got:allowed"), "child must receive only the valid write: {pty_out:?}");

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            assert_eq!(proc_rpc::active_proc_count(), 0);
            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn rpc_prompt_and_try_enforce_read_policy_and_emit_ordered_mention_blocks() {
    // 1x1 transparent PNG
    const PNG_1X1: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 31, 21,
        196, 137, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 0, 1, 0, 0, 5, 0, 1, 13, 10, 45, 180, 0, 0, 0, 0, 73, 69,
        78, 68, 174, 66, 96, 130,
    ];
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let outside_img = outside.path().join("outside.png");
            std::fs::write(&outside_img, PNG_1X1).unwrap();
            std::fs::write(ws.path().join("secret.png"), PNG_1X1).unwrap();
            std::fs::write(ws.path().join("allowed.png"), PNG_1X1).unwrap();
            std::fs::write(ws.path().join("secret.txt"), "top-secret-body").unwrap();

            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "peer": {"allow": ["prompt", "prompt.try"]},
                    "plugins": {"permissions": {"enabled": false}}
                }),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session": true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            set_lua_sandbox(
                &host,
                r#"{ level = "workspace-write", exclude_slash_tmp = true, exclude_tmpdir_env_var = true, restrict_read = true, deny_read = { "secret.png", "secret.txt" } }"#,
            );

            let owner = super::call_service(&host, "session", "info", vec![]).await.unwrap();
            let sid = owner["id"].as_str().unwrap().to_string();
            let generation = owner["generation"].as_str().unwrap().to_string();

            // Peer connection cannot attach image paths on `prompt` or `prompt.try`
            let (p_client, p_server) = tokio::io::duplex(65536);
            let (psr, psw) = tokio::io::split(p_server);
            let peer_task = tokio::task::spawn_local(serve(host.clone(), psr, psw, false, std::future::pending()));
            let (pcr, mut pcw) = tokio::io::split(p_client);
            let mut pcr = BufReader::new(pcr);
            let _ = call_rpc(&mut pcw, &mut pcr, 0, "initialize", json!({"capabilities": {}})).await;

            let peer_prompt = call_rpc(
                &mut pcw,
                &mut pcr,
                1,
                "prompt",
                json!({"text": "hi", "content": [{"type": "image", "path": "allowed.png"}]}),
            )
            .await;
            assert_eq!(peer_prompt["error"]["code"], codes::INVALID_PARAMS, "{peer_prompt}");
            assert!(
                peer_prompt["error"]["message"].as_str().unwrap_or("").contains("peer connections cannot attach image paths"),
                "{peer_prompt}"
            );

            let peer_try = call_rpc(
                &mut pcw,
                &mut pcr,
                2,
                "prompt.try",
                json!({
                    "text": "hi",
                    "sessionId": sid,
                    "generation": generation,
                    "attachments": [{"path": "allowed.png"}]
                }),
            )
            .await;
            assert_eq!(peer_try["error"]["code"], codes::INVALID_PARAMS, "{peer_try}");

            // Peer file attachment does not read secret.txt and emits a typed mention block
            let peer_file = call_rpc(
                &mut pcw,
                &mut pcr,
                3,
                "prompt",
                json!({
                    "text": "inspect",
                    "attachments": [{"path": "secret.txt", "name": "Secret", "mime": "text/plain"}],
                    "wait": true
                }),
            )
            .await;
            assert!(peer_file.get("error").is_none(), "{peer_file}");
            assert!(!peer_file.to_string().contains("top-secret-body"), "{peer_file}");
            let user_content = &peer_file["result"]["result"]["messages"][0]["content"];
            assert_eq!(user_content[0], json!({"type": "text", "text": "inspect"}), "{user_content}");
            assert_eq!(
                user_content[1],
                json!({"type": "mention", "path": "secret.txt", "name": "Secret", "mime": "text/plain"}),
                "{user_content}"
            );

            drop(pcr);
            drop(pcw);
            peer_task.await.unwrap();

            // Primary connection under sandbox policy is denied reading secret.png and outside_img
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);
            let _ = call_rpc(&mut cw, &mut cr, 0, "initialize", json!({"capabilities": {}})).await;

            let deny_secret = call_rpc(
                &mut cw,
                &mut cr,
                1,
                "prompt",
                json!({"text": "hi", "attachments": [{"path": "secret.png"}]}),
            )
            .await;
            assert_eq!(deny_secret["error"]["code"], codes::INVALID_PARAMS, "{deny_secret}");

            let deny_outside = call_rpc(
                &mut cw,
                &mut cr,
                2,
                "prompt.try",
                json!({
                    "text": "hi",
                    "sessionId": sid,
                    "generation": generation,
                    "attachments": [{"path": outside_img}]
                }),
            )
            .await;
            assert_eq!(deny_outside["error"]["code"], codes::INVALID_PARAMS, "{deny_outside}");

            // Ordered content parts: text -> mention (path, name, mime) -> text
            let ordered = call_rpc(
                &mut cw,
                &mut cr,
                3,
                "prompt",
                json!({
                    "text": "",
                    "content": [
                        {"type": "text", "text": "before"},
                        {"type": "file", "path": "secret.txt", "name": "Notes", "mime": "text/markdown"},
                        {"type": "text", "text": "after"}
                    ],
                    "wait": true
                }),
            )
            .await;
            assert!(ordered.get("error").is_none(), "{ordered}");
            assert!(!ordered.to_string().contains("top-secret-body"), "{ordered}");
            let msgs = ordered["result"]["result"]["messages"].as_array().unwrap();
            let last_user = msgs.iter().rev().find(|m| m["role"] == "user").unwrap();
            assert_eq!(
                last_user["content"],
                json!([
                    {"type": "text", "text": "before"},
                    {"type": "mention", "path": "secret.txt", "name": "Notes", "mime": "text/markdown"},
                    {"type": "text", "text": "after"}
                ]),
                "{last_user}"
            );

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            host.shutdown().await;
        })
        .await;
}
