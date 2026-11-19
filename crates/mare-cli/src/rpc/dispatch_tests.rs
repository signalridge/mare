use super::*;
use mare_host::session_state::SessionPromptReceipts;

fn fp(s: &str) -> [u8; 32] {
    prompt_content_fingerprint(s)
}

#[test]
fn prompt_request_cache_session_removal_cleans_deleted_session_only() {
    let receipts = SessionPromptReceipts::new();
    receipts.insert("lz225-deleted".into(), "r1".into(), fp("c1"), json!({"turn": 1}));
    receipts.insert("lz225-active".into(), "r1".into(), fp("c2"), json!({"turn": 2}));

    receipts.remove_session("lz225-deleted");

    assert!(receipts.get("lz225-deleted", "r1").is_none(), "deleted session entry must be cleared");
    assert_eq!(receipts.get("lz225-active", "r1").unwrap().1, json!({"turn": 2}));
}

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
            json!({"type": "session", "version": 2, "id": iso_id, "cwd": &ws}),
            json!({"type": "name", "name": "isolated-target"}),
        ),
    )
    .unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);

    *crate::session_addr::TEST_SESSIONS_ROOT.lock().unwrap() = Some(isolated_sessions.clone());
    *crate::session_addr::TEST_INDEX_HOOK.lock().unwrap() = Some(Box::new(move || {
        let _ = entered_tx.send(());
        let _ = release_rx.lock().unwrap().recv();
    }));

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

        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task =
            tokio::task::spawn_local(super::super::serve::serve(host.clone(), sr, sw, true, async move {
                let _ = shutdown_rx.await;
            }));

        // Drive the client from a separate OS thread with bounded timeouts so a blocked
        // single-threaded server LocalSet fails promptly instead of hanging.
        let client_thread = std::thread::spawn(move || {
            let crt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            crt.block_on(async move {
                let (cr, mut cw) = tokio::io::split(client);
                let mut cr = tokio::io::BufReader::new(cr);
                let mut line = String::new();

                cw.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#)
                    .await
                    .unwrap();
                cw.write_all(b"\n").await.unwrap();
                cw.flush().await.unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                    .await
                    .expect("initialize timeout")
                    .unwrap();

                // Start session.resume; it must enter spawn_blocking(load_index_for_query)
                // against the isolated session root.
                cw.write_all(
                    br#"{"jsonrpc":"2.0","id":2,"method":"session.resume","params":{"session":"isolated-target"}}"#,
                )
                .await
                .unwrap();
                cw.write_all(b"\n").await.unwrap();
                cw.flush().await.unwrap();

                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("session.resume did not enter index work");

                // While session.resume's index work is held, options.get must still respond.
                cw.write_all(br#"{"jsonrpc":"2.0","id":3,"method":"options.get","params":{}}"#).await.unwrap();
                cw.write_all(b"\n").await.unwrap();
                cw.flush().await.unwrap();

                line.clear();
                tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                    .await
                    .expect("options.get blocked while session.resume index work was held")
                    .unwrap();
                let opt_resp: J = serde_json::from_str(&line).unwrap();
                assert_eq!(opt_resp["id"], 3, "{opt_resp}");
                assert!(opt_resp["result"].is_object(), "{opt_resp}");

                // Release session.resume and verify it actually indexed and resolved the
                // isolated session (skipping any session/switch-complete event notifications).
                release_tx.send(()).unwrap();
                let res_resp: J = loop {
                    line.clear();
                    tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                        .await
                        .expect("session.resume did not finish after release")
                        .unwrap();
                    let v: J = serde_json::from_str(&line).unwrap();
                    if v.get("id").is_some() {
                        break v;
                    }
                };
                assert_eq!(res_resp["id"], 2, "{res_resp}");
                assert_eq!(res_resp["result"]["id"], iso_id, "{res_resp}");
            });
        });

        // Poll until the client OS thread finishes so the LocalSet drives the server.
        while !client_thread.is_finished() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        client_thread.join().unwrap();
        assert!(isolated_sessions.join(mare_store::index::DB_NAME).is_file());
        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        host.shutdown().await;
    });

    *crate::session_addr::TEST_INDEX_HOOK.lock().unwrap() = None;
    *crate::session_addr::TEST_SESSIONS_ROOT.lock().unwrap() = None;
}

/// b1-1520 ADMIT #1: a cancel that reaches the `prompt` handler after it registered its
/// `agent/commit` listener but before the prompt task was first polled aborts the unpolled
/// task; the listener must go with it instead of staying until the connection closes.
/// Reference tests: Codex core/tests/suite/wake_reservation.rs:147 (an interrupt during turn
/// construction starts no turn); dsh packages/workflow/workflow-ptc/tests/workflow-ptc.spec.ts:632
/// and :651 (cancel right after start cancels before the body runs; the abort callback is
/// removed on settlement or teardown).
#[test]
fn rpc_prompt_cancelled_before_its_task_runs_releases_the_commit_listener() {
    if std::env::var_os("MARE_ISOLATED_TEST").is_none() {
        let home = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rpc::dispatch::tests::rpc_prompt_cancelled_before_its_task_runs_releases_the_commit_listener",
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
    let ws = mare_home.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    // the cancel lands exactly between spawn and first poll
    *TEST_PROMPT_SPAWNED_HOOK.lock().unwrap() = Some(Box::new(|cancel| cancel.cancel()));

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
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
        let before = host.kernel.listener_count("agent/commit");

        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task =
            tokio::task::spawn_local(super::super::serve::serve(host.clone(), sr, sw, true, async move {
                let _ = shutdown_rx.await;
            }));
        let (cr, mut cw) = tokio::io::split(client);
        let mut cr = tokio::io::BufReader::new(cr);
        let mut call = async |id: u64, line: &[u8]| -> J {
            cw.write_all(line).await.unwrap();
            cw.write_all(b"\n").await.unwrap();
            cw.flush().await.unwrap();
            loop {
                let mut buf = String::new();
                tokio::time::timeout(std::time::Duration::from_secs(10), cr.read_line(&mut buf))
                    .await
                    .expect("rpc response timeout")
                    .unwrap();
                let v: J = serde_json::from_str(&buf).unwrap();
                if v["id"] == id {
                    break v;
                }
            }
        };
        call(1, br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#).await;
        let resp = call(2, br#"{"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"never runs"}}"#).await;
        assert_eq!(resp["error"]["message"], "connection closed", "{resp}");
        assert_eq!(
            host.kernel.listener_count("agent/commit"),
            before,
            "the aborted prompt left its agent/commit listener behind"
        );
        assert!(!host.is_busy().await, "the aborted prompt must not have started a turn");
        drop(call);
        let _ = shutdown_tx.send(());
        server_task.await.unwrap();
        host.shutdown().await;
    });
    *TEST_PROMPT_SPAWNED_HOOK.lock().unwrap() = None;
}
