use super::*;

#[tokio::test]
async fn rpc_process_piped_pty_sandbox_and_cleanup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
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

            let _ =
                call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;

            // 1. Piped process: write stdin + closeStdin -> stdout/stderr deltas + exit 0.
            let sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                2,
                "process.spawn",
                json!({"processHandle": "p1", "command": ["sh", "-c", "cat; echo errline >&2"], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");
            let pw = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                3,
                "process.write",
                json!({"processHandle": "p1", "dataBase64": STANDARD.encode(b"piped-in\n"), "closeStdin": true}),
                &mut pending,
            )
            .await;
            assert!(pw.get("error").is_none(), "{pw}");

            let mut out = String::new();
            let mut err = String::new();
            loop {
                let msg = next_msg(&mut cr, &mut pending).await;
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
            let sb_sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                4,
                "process.spawn",
                json!({"processHandle": "p-sb", "command": ["sh", "-c", escape_cmd], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(sb_sp.get("error").is_none(), "{sb_sp}");
            loop {
                let msg = next_msg(&mut cr, &mut pending).await;
                if msg.get("method").and_then(J::as_str) == Some("process/exited")
                    && msg["params"]["processHandle"] == "p-sb"
                {
                    assert_ne!(msg["params"]["exitCode"], 0, "sandbox must refuse outside write");
                    break;
                }
            }
            assert!(!outside_target.exists(), "outside file must not be written by sandboxed process");

            // 3. PTY process: resize + write + output + exit.
            let pty_sp = call_rpc_with_buf(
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
                &mut pending,
            )
            .await;
            assert!(pty_sp.get("error").is_none(), "{pty_sp}");
            let rz = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                6,
                "process.resize",
                json!({"processHandle": "p-pty", "size": {"rows": 40, "cols": 120}}),
                &mut pending,
            )
            .await;
            assert!(rz.get("error").is_none(), "{rz}");
            let pty_w = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                7,
                "process.write",
                json!({"processHandle": "p-pty", "dataBase64": STANDARD.encode(b"hi-pty\n")}),
                &mut pending,
            )
            .await;
            assert!(pty_w.get("error").is_none(), "{pty_w}");
            let mut pty_out = String::new();
            loop {
                let msg = next_msg(&mut cr, &mut pending).await;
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
            let kill_sp = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                8,
                "process.spawn",
                json!({"processHandle": "p-kill", "command": ["cat"], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(kill_sp.get("error").is_none(), "{kill_sp}");
            let kl = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                9,
                "process.kill",
                json!({"processHandle": "p-kill"}),
                &mut pending,
            )
            .await;
            assert!(kl.get("error").is_none(), "{kl}");
            let exited = next_notification_with_buf(&mut cr, "process/exited", &mut pending).await;
            assert_eq!(exited["processHandle"], "p-kill");

            // 5. Disconnect kills and reaps lingering processes cleanly.
            let linger = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                10,
                "process.spawn",
                json!({"processHandle": "p-linger", "command": ["sh", "-c", "echo ready; exec cat"], "tty": false}),
                &mut pending,
            )
            .await;
            assert!(linger.get("error").is_none(), "{linger}");
            let linger_pid = proc_rpc::last_spawned_pid();
            assert_ne!(linger_pid, 0);
            assert_eq!(proc_rpc::active_proc_count(), 1);
            let mut linger_out = String::new();
            loop {
                let msg = next_msg(&mut cr, &mut pending).await;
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
async fn rpc_process_write_pty_close_stdin_writes_zero_bytes_on_error() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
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

            let _ =
                call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;

            let sp = call_rpc_with_buf(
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
                &mut pending,
            )
            .await;
            assert!(sp.get("error").is_none(), "{sp}");

            // Failing write with closeStdin=true on a PTY must not write any bytes.
            let bad_w = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                3,
                "process.write",
                json!({
                    "processHandle": "p-pty-err",
                    "dataBase64": STANDARD.encode(b"forbidden\n"),
                    "closeStdin": true
                }),
                &mut pending,
            )
            .await;
            assert!(bad_w.get("error").is_some(), "closeStdin=true on PTY must fail: {bad_w}");

            // Subsequent valid write must be the first data the child receives.
            let ok_w = call_rpc_with_buf(
                &mut cw,
                &mut cr,
                4,
                "process.write",
                json!({
                    "processHandle": "p-pty-err",
                    "dataBase64": STANDARD.encode(b"allowed\n")
                }),
                &mut pending,
            )
            .await;
            assert!(ok_w.get("error").is_none(), "{ok_w}");

            let mut pty_out = String::new();
            loop {
                let msg = next_msg(&mut cr, &mut pending).await;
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
async fn rpc_process_spawn_pipe_and_pty_apply_net_fake_ip_off() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            // notifications that arrive before a reply are kept, not dropped (see next_msg)
            let mut pending: Vec<J> = Vec::new();
            mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
                "fake.test".to_string(),
                vec!["198.18.0.5".parse().unwrap()],
            )])));
            let ws = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({
                    "model": "faux/echo",
                    "plugins": {"permissions": {"enabled": false}},
                    "net": {"fake_ip": "auto"}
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
                r#"{ level = "workspace-write", network = { allow = { "fake.test" } }, accept_partial = { "net_proxy" }, exclude_slash_tmp = true, exclude_tmpdir_env_var = true }"#,
            );
            host.lua()
                .load(
                    "if mare.o and mare.o.net then mare.o.net.fake_ip = 'off' end if mare.config and mare.config.net then mare.config.net.fake_ip = 'off' end",
                )
                .exec()
                .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let server_task = tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let _ = call_rpc_with_buf(&mut cw, &mut cr, 1, "initialize", json!({"capabilities": {}}), &mut pending).await;

            let py = "import os, socket, urllib.parse; u = urllib.parse.urlparse(os.environ['HTTP_PROXY']); s = socket.create_connection((u.hostname, u.port), 5); s.sendall(b'CONNECT fake.test:80 HTTP/1.1\\r\\nHost: fake.test:80\\r\\n\\r\\n'); print(s.recv(4096).decode(errors='replace'))";

            for (idx, tty) in [(2u64, false), (3u64, true)] {
                let handle = if tty { "p-pty-off" } else { "p-pipe-off" };
                let sp = call_rpc_with_buf(
                    &mut cw,
                    &mut cr,
                    idx,
                    "process.spawn",
                    json!({
                        "processHandle": handle,
                        "command": ["python3", "-c", py],
                        "tty": tty,
                        "size": {"rows": 24, "cols": 80}
                    }), &mut pending)
                .await;
                assert!(sp.get("error").is_none(), "{sp}");
                let mut out = String::new();
                loop {
                    let msg = next_msg(&mut cr, &mut pending).await;
                    match msg.get("method").and_then(J::as_str) {
                        Some("process/outputDelta") if msg["params"]["processHandle"] == handle => {
                            let chunk = String::from_utf8_lossy(
                                &STANDARD.decode(msg["params"]["dataBase64"].as_str().unwrap()).unwrap(),
                            )
                            .into_owned();
                            out.push_str(&chunk);
                        }
                        Some("process/exited") if msg["params"]["processHandle"] == handle => {
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(
                    out.contains("403 Forbidden") && out.contains("local/private address"),
                    "RPC process.spawn (tty={tty}) must enforce net.fake_ip=\"off\" over existing auto policy and reject fake-IP as local/private, got: {out:?}"
                );
            }

            drop(cr);
            drop(cw);
            server_task.await.unwrap();
            mare_binding::netauth::set_resolver_override(None);
            host.shutdown().await;
        })
        .await;
}
