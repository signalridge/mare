use super::*;

/// Regression (`admit-r3` #1): while a `wait=true` prompt is blocked in `session/commit-ready` on a
/// busy agent, a concurrent retry with the same `requestId` (`wait=false`) must wait for actual
/// admission and must NOT receive a fake `started: true` receipt if policy denies admission.
#[test]
fn rpc_concurrent_retry_during_commit_ready_waits_for_admission_and_reflects_policy_denial() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("commit_gate.lua"),
        format!(
            r#"
            return {{
                name = "commit-gate-test",
                inject = {{ "policy" }},
                apply = function(ctx)
                    local gated = false
                    ctx.policy:voter("session/commit-ready", function(ev)
                        if not gated and ev and ev.inbox and ev.inbox.follow then
                            for _, item in ipairs(ev.inbox.follow) do
                                if item.text == "follow" then
                                    gated = true
                                    mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                                    return {{ decision = "deny", reason = "denied by policy" }}
                                end
                            end
                        end
                        return {{ decision = "allow" }}
                    end)
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "slow turn ".repeat(300), "delay_ms": 20 }]).to_string()).unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call_raw("initialize", json!({}), |_| json!(null));
    rpc.call_raw("events.subscribe", json!({ "include": ["item/delta", "turn/completed"] }), |_| json!(null));
    rpc.call_raw("session.create", json!({}), |_| json!(null));

    // Start an active turn so subsequent prompts enter the busy -> follow_up -> session/commit-ready path.
    let active = rpc.call_raw("prompt", json!({ "text": "active", "wait": false }), |_| json!(null));
    assert_eq!(active["result"]["started"], true, "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("item/delta")
        {
            break;
        }
    }

    // Request A (wait=true, requestId="req-policy") enters session/commit-ready and blocks on the HTTP gate.
    let req_a = rpc.request("prompt", json!({ "text": "follow", "wait": true, "requestId": "req-policy" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Concurrent retry B (wait=false, same requestId and content) arrives while A is still blocked.
    let req_b = rpc.request("prompt", json!({ "text": "follow", "wait": false, "requestId": "req-policy" }));

    // Ordering barrier instead of a sleep: the server dispatches requests in order on one thread
    // and B reaches A's pending entry without I/O, so once a later request has answered, a wrong
    // early reply for B (especially `started: true`) would already have been written.
    let ping = rpc.request("options.get", json!({}));
    loop {
        let m = rpc.read();
        assert_ne!(m.get("id").and_then(|v| v.as_u64()), Some(req_b), "B replied before A was decided: {m}");
        if m.get("id").and_then(|v| v.as_u64()) == Some(ping) {
            break;
        }
    }
    // Deny A at the policy gate.
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndeny");
    let _ = stream.flush();
    drop(stream);

    let (mut resp_a, mut resp_b) = (None, None);
    while resp_a.is_none() || resp_b.is_none() {
        let m = rpc.read();
        if m.get("id").and_then(|v| v.as_u64()) == Some(req_a) {
            resp_a = Some(m);
        } else if m.get("id").and_then(|v| v.as_u64()) == Some(req_b) {
            resp_b = Some(m);
        }
    }
    let (resp_a, resp_b) = (resp_a.unwrap(), resp_b.unwrap());
    assert!(
        resp_b.get("error").is_some(),
        "concurrent retry B must not receive fake started=true when A is denied: {resp_b}"
    );
    assert!(resp_a.get("error").is_some(), "request A must fail when policy denies: {resp_a}");

    rpc.call_raw("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// Regression (`admit-r3` #2): `wait=false` cancelled via `$/cancelRequest` during `agent/queue`
/// (after durable inbox commit) must still record the idempotent receipt so retrying with the same
/// `requestId` returns `queued: true, duplicate: true` instead of enqueuing a second time.
#[test]
fn rpc_wait_false_cancel_during_agent_queue_preserves_idempotent_receipt() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("queue_gate.lua"),
        format!(
            r#"
            return {{
                name = "queue-gate-test",
                apply = function(ctx)
                    ctx:on("queue/changed", function()
                        mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                    end)
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "slow turn ".repeat(300), "delay_ms": 20 },
            { "text": "queued reply" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call_raw("initialize", json!({}), |_| json!(null));
    rpc.call_raw("events.subscribe", json!({ "include": ["item/delta", "turn/completed"] }), |_| json!(null));
    rpc.call_raw("session.create", json!({}), |_| json!(null));

    let active = rpc.call_raw("prompt", json!({ "text": "active", "wait": false }), |_| json!(null));
    assert_eq!(active["result"]["started"], true, "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("item/delta")
        {
            break;
        }
    }

    // Request A (wait=false) commits to the inbox and pauses in queue/changed.
    let req_a = rpc.request("prompt", json!({ "text": "follow once", "wait": false, "requestId": "req-queue-cancel" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel A while it is in queue/changed (after inbox commit), then release the barrier.
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    // The cancel is handled while A is still parked: its own reply arrives before the release.
    let resp_a = rpc.wait_raw(req_a, |_| json!(null));
    assert_eq!(resp_a["error"]["message"], "connection closed", "{resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32800), Some("cancelled")),
        "{resp_a}"
    );
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    // Retrying with the same requestId must return queued=true, duplicate=true (and not enqueue again).
    let retry = rpc.call_raw(
        "prompt",
        json!({ "text": "follow once", "wait": false, "requestId": "req-queue-cancel" }),
        |_| json!(null),
    );
    assert_eq!(retry["result"]["queued"], true, "retry must return queued=true: {retry}");
    assert_eq!(retry["result"]["duplicate"], true, "retry must be marked duplicate=true: {retry}");

    rpc.call_raw("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// Regression (`admit-r4` #3): cancelling a `wait=true` RPC request after `claim_prompt`
/// sets `A.busy = true` and before `agent/start` listeners run (paused in the first `agent/start` listener)
/// must not strand `A.busy = true` permanently.
#[test]
fn rpc_cancel_wait_true_before_agent_start_does_not_leak_busy() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("hook_gate.lua"),
        format!(
            r#"
            return {{
                name = "hook-gate-start-test",
                apply = function(ctx)
                    local fired = false
                    -- the pause point is this plugin's own turn/started listener, ordered before every other one
                    ctx:on("turn/started", function()
                        if not fired then
                            fired = true
                            mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                        end
                    end, {{ prepend = true }})
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "first reply" },
            { "text": "second reply" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call_raw("initialize", json!({}), |_| json!(null));
    rpc.call_raw("events.subscribe", json!({ "include": ["turn/completed"] }), |_| json!(null));
    rpc.call_raw("session.create", json!({}), |_| json!(null));

    // Send wait=true prompt; claim_prompt sets A.busy = true, then the test plugin's first turn/started listener pauses.
    let req_a = rpc.request("prompt", json!({ "text": "first", "wait": true, "requestId": "req-wait-true-cancel" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel while paused in the first turn/started listener (before the others run).
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    // The cancel is handled while the turn is still parked: A's reply arrives before the release.
    let resp_a = rpc.wait_raw(req_a, |_| json!(null));
    assert_eq!(resp_a["error"]["message"], "connection closed", "{resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32800), Some("cancelled")),
        "{resp_a}"
    );

    // Release the barrier.
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    // The committed turn runs to its end; then a new prompt must start (not stay stuck busy).
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("turn/completed")
        {
            break;
        }
    }

    let next = rpc.call_raw("prompt", json!({ "text": "second", "wait": true }), |_| json!(null));
    assert_eq!(next["result"]["started"], true, "subsequent prompt must start cleanly: {next}");
    assert_eq!(next["result"]["queued"], false, "subsequent prompt must not be queued: {next}");

    rpc.call_raw("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// Regression (`admit-r4` #2): `wait=false` cancelled via `$/cancelRequest` while paused in the first `agent/queue` listener
/// for `agent/queue` (after durable inbox commit, before `agent/queue` listener runs) must still
/// record the idempotent receipt so retrying with the same `requestId` returns `queued: true, duplicate: true`.
#[test]
fn rpc_wait_false_cancel_in_hook_start_before_agent_queue_preserves_receipt() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("hook_gate_queue.lua"),
        format!(
            r#"
            return {{
                name = "hook-gate-queue-test",
                apply = function(ctx)
                    local fired = false
                    -- the pause point is this plugin's own queue/changed listener, ordered before every other one
                    ctx:on("queue/changed", function()
                        if not fired then
                            fired = true
                            mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                        end
                    end, {{ prepend = true }})
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "slow turn ".repeat(300), "delay_ms": 20 },
            { "text": "queued reply" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call_raw("initialize", json!({}), |_| json!(null));
    rpc.call_raw("events.subscribe", json!({ "include": ["item/delta", "turn/completed"] }), |_| json!(null));
    rpc.call_raw("session.create", json!({}), |_| json!(null));

    let active = rpc.call_raw("prompt", json!({ "text": "active", "wait": false }), |_| json!(null));
    assert_eq!(active["result"]["started"], true, "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("item/delta")
        {
            break;
        }
    }

    // Request A (wait=false) commits to the inbox and pauses in the first queue/changed listener.
    let req_a =
        rpc.request("prompt", json!({ "text": "follow once", "wait": false, "requestId": "req-hook-start-cancel" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel A while it is paused there (after inbox commit, before the other queue/changed listeners), then release the barrier.
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    // The cancel is handled while A is still parked: its own reply arrives before the release.
    let resp_a = rpc.wait_raw(req_a, |_| json!(null));
    assert_eq!(resp_a["error"]["message"], "connection closed", "{resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32800), Some("cancelled")),
        "{resp_a}"
    );
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    // Retrying with the same requestId must return queued=true, duplicate=true (and not enqueue again).
    let retry = rpc.call_raw(
        "prompt",
        json!({ "text": "follow once", "wait": false, "requestId": "req-hook-start-cancel" }),
        |_| json!(null),
    );
    assert_eq!(retry["result"]["queued"], true, "retry must return queued=true: {retry}");
    assert_eq!(retry["result"]["duplicate"], true, "retry must be marked duplicate=true: {retry}");

    rpc.call_raw("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}
