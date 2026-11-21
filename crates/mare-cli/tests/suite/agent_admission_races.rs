//! Admission races (b1-1520 ADMIT): the turn owner survives its caller, deferred wake-ups follow
//! every compaction release, and an RPC prompt is admitted only into the session its idempotency
//! receipt is keyed to. Interleavings are pinned with barriers, never with sleeps.
use crate::common::*;
use serde_json::json;

/// b1-1520 ADMIT #4: `agent.prompt` runs the turn (`finish_prompt`) in its own task. Aborting the
/// waiting caller while the turn is parked inside an `agent/start` listener must not strand
/// `busy`: the turn still ends and the agent accepts the next prompt. Without the separate task
/// the abort drops the turn mid-listener and `busy` stays true forever.
/// Reference tests: Kimi packages/agent-core-v2/test/agent/loop/loop.test.ts:1551 (the waiter of
/// a turn settles independently of the turn); dsh packages/acp/acp/tests/turns.spec.ts:360 (a
/// cancelled prompt in admission leaves no late follow-up and the slot is released).
#[tokio::test]
async fn aborting_the_prompt_caller_before_agent_start_finishes_the_turn() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "first" }, { "text": "second" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            GATE_TX, GATE_RX = mare.task.channel()
            ENTERED = false; ENDS = {}
            C.cordis:on("agent/start", function()
                if not ENTERED then
                    ENTERED = true
                    GATE_RX:recv()
                end
            end)
            C.cordis:on("agent/end", function(e) ENDS[#ENDS + 1] = e end)
            CALLER = mare.task.spawn(function() RES = A:prompt("first") end)
        "#,
        )
        .await;
        wait_until(10, "turn parked in agent/start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return ENTERED").await }
        })
        .await;
        // The caller is gone before the turn leaves agent/start.
        exec(&h, "CALLER:abort(); pcall(CALLER.wait, CALLER)").await;
        assert!(eval::<bool>(&h, "return CALLER:done() and RES == nil").await, "caller must have been aborted");
        assert!(eval::<bool>(&h, "return A:busy()").await, "the turn is still owned while parked");
        exec(&h, "GATE_TX:send(true)").await;
        wait_until(10, "abandoned turn to end and release busy", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS == 1 and not A:busy()").await }
        })
        .await;
        assert_eq!(eval::<String>(&h, "return ENDS[1].text").await, "first");
        let next: String = eval(&h, r#"local r = A:prompt("second"); return tostring(r.error or r.text)"#).await;
        assert_eq!(next, "second");
        h.shutdown().await;
    })
    .await
}

/// b1-1520 ADMIT #3: a woken notification deferred because compaction was busy runs once a
/// `summarize_only` compaction (the `/tree` branch summary) releases — on success and on
/// failure. That path emits no `compact/after`, so the wake-up must follow the release itself.
/// Reference tests: dsh packages/core/agent-loop/tests/loop.spec.ts:405 (a wake latched behind
/// maintenance is replayed at convergence); Kimi packages/agent-core-v2/test/agent/
/// fullCompaction/fullCompaction.test.ts:3883 and :3934 (input deferred mid-compaction replays
/// after completion and after failure); Codex core/tests/suite/pending_input.rs:2236 (gated
/// compaction, the steer is sent after it). The summarizer is a gated mock, not a timed one.
#[tokio::test]
async fn wake_notification_deferred_by_summarize_only_runs_after_it_releases() {
    for fail in [false, true] {
        local(async {
            let env = TestEnv::new().await;
            let h = env.host().faux(json!([])).no_session().build().await;
            expose(&h);
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "L", h.service_table("llm").unwrap());
            exec(
                &h,
                &format!(
                    r###"
                STARTS = {{}}; ENDS = {{}}; FAIL = {fail}; IN_SUMMARY = false
                GATE_TX, GATE_RX = mare.task.channel()
                C.cordis:on("agent/start", function(e) STARTS[#STARTS + 1] = e end)
                C.cordis:on("agent/end", function(e) ENDS[#ENDS + 1] = e end)
                local calls = 0
                L:provider("faux").stream = function(req, sink)
                    calls = calls + 1
                    if calls == 1 then
                        IN_SUMMARY = true
                        GATE_RX:recv()
                        if FAIL then error({{ message = "summary provider failed", kind = "fatal", retryable = false }}) end
                        sink({{ type = "text_delta", id = "t", delta = "## Summary\nbranch" }})
                        return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "## Summary\nbranch" }} }} }}
                    end
                    sink({{ type = "text_delta", id = "t", delta = "noted" }})
                    return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "noted" }} }} }}
                end
                local msgs = {{
                    {{ role = "user", content = {{ {{ type = "text", text = "branch work " .. string.rep("w ", 50) }} }} }},
                    {{ role = "assistant", content = {{ {{ type = "text", text = "done" }} }} }},
                }}
                SUMMARY_DONE = false
                SUMMARIZER = mare.task.spawn(function()
                    local ok, res = pcall(K.run, K, nil, {{ summarize_only = true, messages = msgs }})
                    SUMMARY = ok and res.summary or nil
                    SUMMARY_DONE = true
                end)
            "###
                ),
            )
            .await;
            wait_until(10, "summarizer parked inside summarize_only", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return IN_SUMMARY").await }
            })
            .await;
            let (busy_at_notify, started_during): (bool, usize) = eval(
                &h,
                r#"
                local busy = K:busy()
                A:notify("background job finished", { wake = true })
                return busy, #STARTS
            "#,
            )
            .await;
            assert!(busy_at_notify, "the notification must arrive while summarize_only holds admission");
            assert_eq!(started_during, 0, "a busy compaction defers the woken notification");
            exec(&h, "GATE_TX:send(true)").await;
            wait_until(10, "summarize_only to finish", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return SUMMARY_DONE").await }
            })
            .await;
            let summarized: bool = eval(&h, "return type(SUMMARY) == 'string' and not K:busy()").await;
            assert_eq!(summarized, !fail, "fail={fail}");
            wait_until(10, "deferred notification turn to run", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return #ENDS == 1").await }
            })
            .await;
            assert!(
                eval::<bool>(&h, "return STARTS[1].notification == true and ENDS[1].text == 'noted'").await,
                "fail={fail}"
            );
            h.shutdown().await;
        })
        .await
    }
}

/// b11 ADMIT #1: a replacement `compact` service (SPEC: compaction is replaceable) knows
/// nothing of the built-in's process-local `compact/idle`; it ends with the public
/// `compact/after`, and that must still run a notification deferred while it was busy — once.
#[tokio::test]
async fn wake_notification_deferred_by_a_replacement_compact_service_runs_on_compact_after() {
    local(async {
        let env = TestEnv::new().await;
        // a user plugin replaces compact (one provider per service); it reports busy while
        // mare.g.fake_busy is set (only `busy` matters here; the required methods are inert)
        let plugin = env.config_dir().join("plugins/replacement/init.lua");
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(
            plugin,
            r#"return { name = "compact", override = true, provide = { "compact" },
                 apply = function(ctx)
                   local Compact = require("cordis").class("Compact", mare.Service)
                   function Compact:constructor(c) Compact.super.constructor(self, c, "compact") end
                   function Compact:busy() return mare.g.fake_busy == true end
                   function Compact:run() return { status = "compacted", tokens_before = 0, tokens_after = 0 } end
                   function Compact:cancel() end
                   function Compact:register_stage() end
                   function Compact:measure() return 0 end
                   ctx:plugin(Compact)
                 end }"#,
        )
        .unwrap();
        let h = env
            .host()
            .user_plugins()
            .faux(json!([{ "text": "noted" }, { "text": "unexpected second run" }]))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"
            STARTS = {}; ENDS = {}
            C.cordis:on("agent/start", function(e) STARTS[#STARTS + 1] = e end)
            C.cordis:on("agent/end", function(e) ENDS[#ENDS + 1] = e end)
            mare.g.fake_busy = true
            A:notify("background job finished", { wake = true })
            -- a run would start right away (asynchronously): give it the time to show
            mare.task.sleep(100)
            DEFERRED = #STARTS
        "#,
        )
        .await;
        assert_eq!(eval::<usize>(&h, "return DEFERRED").await, 0, "the busy replacement defers the notification");
        exec(
            &h,
            r#"
            mare.g.fake_busy = false
            C.cordis:get("bus"):emit("compact/after", { reason = "manual", ok = true, tokens_before = 10, tokens_after = 5 })
        "#,
        )
        .await;
        wait_until(10, "deferred notification turn to run", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS == 1").await }
        })
        .await;
        // a second, unrelated compaction signal must not start another run of the same notes
        exec(&h, r#"C.cordis:get("bus"):emit("compact/after", { reason = "manual", ok = true, tokens_before = 5, tokens_after = 5 })"#)
            .await;
        let (starts, text): (usize, String) = eval(&h, "return #STARTS, ENDS[1].text").await;
        assert_eq!((starts, text.as_str()), (1, "noted"));
        h.shutdown().await;
    })
    .await
}

/// b1-1520 ADMIT #2: an RPC prompt keyed by `requestId` reads the session before it reaches
/// the agent. If `session.new` lands in between, the prompt must not start in the new session
/// while its receipt is filed under the old one; it is refused, and a retry of the same
/// `requestId` in the new session runs exactly once and then dedupes.
/// Reference tests: Codex core/src/session/turn_input_tests.rs:948 (input bound to an expected
/// turn id is refused when it no longer matches); Kimi apps/kimi-code/test/tui/controllers/
/// session-event-handler-goal-queue.test.ts:396 (the session changes before send: nothing is
/// sent, the queued item is restored); Kimi packages/kap-server/test/workspaces.test.ts:142
/// (retries dedupe by idempotency key). dsh has no turn-level equivalent.
#[test]
fn rpc_prompt_is_refused_when_the_session_changes_before_admission() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    // Parks the first prompt after the RPC layer keyed it, before the agent's listener runs.
    std::fs::write(
        plugins_dir.join("prompt_gate.lua"),
        format!(
            r#"
            return {{
                name = "prompt-gate-test",
                apply = function(ctx)
                    local fired = false
                    -- the pause point is this plugin's own frontend/prompt listener, ordered before every other one
                    -- frontend/prompt is a bail: returning nothing passes the prompt on unchanged
                    ctx:on("frontend/prompt", function()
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
    std::fs::write(&script, json!([{ "text": "ran once" }, { "text": "ran twice" }]).to_string()).unwrap();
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("events.subscribe", json!({ "include": ["agent/start", "agent/end"] }), |_| json!(null));
    let old = rpc.call("session.create", json!({}), |_| json!(null));
    let old_id = old["result"]["session_id"].as_str().expect("session.create returns the session id").to_string();

    let params = json!({ "text": "run me", "wait": false, "requestId": "req-session-moved" });
    let req_a = rpc.request("prompt", params.clone());
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // While A is parked, the active session is replaced.
    let mut seen = Events::default();
    let id = rpc.request("session.create", json!({}));
    let new = seen.wait(&mut rpc, id);
    assert_ne!(new["result"]["session_id"].as_str(), Some(old_id.as_str()), "{new}");

    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    let resp_a = seen.wait(&mut rpc, req_a);
    let msg = resp_a["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("session changed"), "A must be refused, not admitted into the new session: {resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32000), Some("stale_session")),
        "{resp_a}"
    );

    let id = rpc.request("prompt", params.clone());
    let retry = seen.wait(&mut rpc, id);
    assert_eq!(retry["result"]["started"], true, "{retry}");
    assert!(retry["result"].get("duplicate").is_none(), "the refused attempt left no receipt: {retry}");
    while seen.ends < 1 {
        let m = rpc.read();
        seen.note(&m);
    }
    let id = rpc.request("prompt", params);
    let again = seen.wait(&mut rpc, id);
    assert_eq!(again["result"]["duplicate"], true, "{again}");
    assert_eq!(seen.starts, 1, "the prompt ran exactly once across both sessions");

    drop(rpc);
    let _ = child.wait();
}

/// Starts `mare --rpc` with a plugin that parks the `nth` `frontend/prompt` (after the RPC layer
/// keyed it, before the agent admits it) on an HTTP barrier; returns the child, its RPC and the
/// barrier listener.
fn rpc_with_nth_prompt_gate(
    nth: usize,
    script: serde_json::Value,
) -> (
    std::process::Child,
    LineRpc<std::io::BufReader<std::process::ChildStdout>, std::process::ChildStdin>,
    std::net::TcpListener,
    tempfile::TempDir,
) {
    use std::process::Stdio;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("prompt_gate.lua"),
        format!(
            r#"
            return {{
                name = "nth-prompt-gate-test",
                apply = function(ctx)
                    local seen = 0
                    -- the pause point is this plugin's own frontend/prompt listener, ordered before every other one
                    -- frontend/prompt is a bail: returning nothing passes the prompt on unchanged;
                    -- this listener runs once per prompt, so `seen` counts prompts
                    ctx:on("frontend/prompt", function()
                        seen = seen + 1
                        if seen == {nth} then
                            mare.http.request({{ url = "{url}", timeout_ms = 20000 }})
                        end
                    end, {{ prepend = true }})
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let faux = home.path().join("script.json");
    std::fs::write(&faux, script.to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let rpc = LineRpc::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    (child, rpc, listener, home)
}

fn accept_barrier(listener: std::net::TcpListener) -> std::net::TcpStream {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(listener.accept());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap().unwrap().0
}

fn release(mut stream: std::net::TcpStream) {
    use std::io::{Read, Write};
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
}

/// b11 ADMIT #3 (generation): the session keeps its id but is a new incarnation (switched away
/// and resumed back) before the keyed prompt is admitted. The id alone would match; the
/// generation does not, so the prompt is refused and the retry runs once. Fails if the
/// generation comparison in `agent.prompt` is removed.
#[test]
fn rpc_prompt_is_refused_when_the_same_session_is_reloaded_before_admission() {
    let (mut child, mut rpc, listener, _home) =
        rpc_with_nth_prompt_gate(2, json!([{ "text": "first" }, { "text": "ran once" }]));
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("events.subscribe", json!({ "include": ["agent/start", "agent/end"] }), |_| json!(null));
    let s1 = rpc.call("session.create", json!({}), |_| json!(null))["result"].clone();
    rpc.call("prompt", json!({ "text": "persist me", "wait": true }), |_| json!(null));

    let params = json!({ "text": "run me", "wait": false, "requestId": "req-reloaded" });
    let req_a = rpc.request("prompt", params.clone());
    let barrier = accept_barrier(listener);
    let mut seen = Events::default();
    let id = rpc.request("session.create", json!({}));
    seen.wait(&mut rpc, id);
    let id = rpc.request("session.load", json!({ "session_id": s1["session_id"] }));
    let back = seen.wait(&mut rpc, id);
    assert_eq!(back["result"]["session_id"], s1["session_id"], "{back}");
    assert!(back["result"].get("generation").is_none(), "wire Session must omit generation: {back}");
    seen.starts = 0;
    release(barrier);

    let resp_a = seen.wait(&mut rpc, req_a);
    let msg = resp_a["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("session changed"), "same id, new generation: A must be refused: {resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32000), Some("stale_session")),
        "{resp_a}"
    );
    let id = rpc.request("prompt", params.clone());
    let retry = seen.wait(&mut rpc, id);
    assert_eq!(retry["result"]["started"], true, "{retry}");
    while seen.ends < 1 {
        let m = rpc.read();
        seen.note(&m);
    }
    let id = rpc.request("prompt", params);
    assert_eq!(seen.wait(&mut rpc, id)["result"]["duplicate"], true);
    assert_eq!(seen.starts, 1, "the prompt ran exactly once");
    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

/// b11 ADMIT #3 (queue): after the switch the new session already has a running turn, so the
/// stale keyed prompt would be queued there. It is refused instead; the retry in the new
/// session queues once and then dedupes. Fails if the check before the busy-queue branch of
/// `agent.prompt` is removed.
#[test]
fn rpc_prompt_is_not_queued_into_a_busy_session_it_was_not_keyed_to() {
    let (mut child, mut rpc, listener, _home) = rpc_with_nth_prompt_gate(
        1,
        json!([{ "text": "slow turn ".repeat(5000), "delay_ms": 20 }, { "text": "queued reply" }]),
    );
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("session.create", json!({}), |_| json!(null));

    let params = json!({ "text": "follow me", "wait": false, "requestId": "req-busy" });
    let req_a = rpc.request("prompt", params.clone());
    let barrier = accept_barrier(listener);
    let mut seen = Events::default();
    let id = rpc.request("session.create", json!({}));
    seen.wait(&mut rpc, id);
    // the new session's own turn is running when A reaches the agent
    let id = rpc.request("prompt", json!({ "text": "busy turn", "wait": false }));
    assert_eq!(seen.wait(&mut rpc, id)["result"]["started"], true);
    release(barrier);

    let resp_a = seen.wait(&mut rpc, req_a);
    let msg = resp_a["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("session changed"), "A must not be queued into the new session: {resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32000), Some("stale_session")),
        "{resp_a}"
    );
    let id = rpc.request("prompt", params.clone());
    let retry = seen.wait(&mut rpc, id);
    assert_eq!(retry["result"]["queued"], true, "{retry}");
    assert!(retry["result"].get("duplicate").is_none(), "the refused attempt left no receipt: {retry}");
    let id = rpc.request("prompt", params);
    let again = seen.wait(&mut rpc, id);
    assert_eq!(again["result"]["duplicate"], true, "{again}");
    let id = rpc.request("abort", json!({}));
    let aborted = seen.wait(&mut rpc, id);
    // exactly one queued copy: the abort returns it as the only draft
    let drafts = aborted["result"]["cancelled"].as_array().cloned().unwrap_or_default();
    let copies = drafts.iter().filter(|d| d.to_string().contains("follow me")).count();
    assert_eq!(copies, 1, "the follow-up was queued exactly once: {aborted}");
    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

/// b20 ADMIT #1: a queue write that fails (here a commit-ready policy refuses it with a reason
/// carrying a secret marker and a path) is not a `busy` the caller may act on: the prompt reply
/// is a masked `internal` error with neither the marker nor the path in the error object.
/// Reference test: Kimi packages/acp-server/test/e2e-turn.test.ts:659.
#[test]
fn rpc_prompt_queue_write_failure_is_masked_internal() {
    use std::process::Stdio;
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("deny_queue.lua"),
        r#"
        return {
            name = "deny-queue-test",
            inject = { "policy" },
            apply = function(ctx)
                ctx.policy:voter("session/commit-ready", function(ev)
                    for _, item in ipairs((ev and ev.inbox and ev.inbox.follow) or {}) do
                        if item.text == "follow" then
                            return { decision = "deny", reason = "SECRET-MARKER-41c output_schema write failed at /secret/session/path" }
                        end
                    end
                    return { decision = "allow" }
                end)
            end,
        }
        "#,
    )
    .unwrap();
    let faux = home.path().join("script.json");
    std::fs::write(&faux, json!([{ "text": "slow turn ".repeat(5000), "delay_ms": 20 }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", faux)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    use super::agent_admission::{Inbox, KillOnDrop, TimedLines};
    let mut lines = TimedLines::spawn(child.stdout.take().unwrap());
    let mut rpc = LineRpc::new(std::io::BufReader::new(std::io::empty()), child.stdin.take().unwrap());
    let mut child = KillOnDrop(Some(child));
    let mut inbox = Inbox::default();
    let mut call = |rpc: &mut LineRpc<_, _>, method: &str, params: serde_json::Value| {
        let id = rpc.request(method, params);
        inbox.reply(&mut lines, id)
    };
    call(&mut rpc, "initialize", json!({}));
    call(&mut rpc, "session.create", json!({}));
    let busy = call(&mut rpc, "prompt", json!({ "text": "busy turn", "wait": false }));
    assert_eq!(busy["result"]["started"], true, "{busy}");
    // the agent is busy: this prompt goes to the queue, whose write the policy refuses
    let resp = call(&mut rpc, "prompt", json!({ "text": "follow", "wait": false, "requestId": "req-queue-fail" }));
    assert_eq!(
        (resp["error"]["code"].as_i64(), resp["error"]["data"]["code"].as_str()),
        (Some(-32603), Some("internal")),
        "{resp}"
    );
    let whole = resp["error"].to_string();
    assert!(!whole.contains("SECRET-MARKER") && !whole.contains("/secret/"), "{whole}");
    call(&mut rpc, "abort", json!({}));
    call(&mut rpc, "shutdown", json!({}));
    child.exit_ok(std::time::Duration::from_secs(30));
}

/// Counts `agent/start` / `agent/end` notifications while waiting for responses.
#[derive(Default)]
struct Events {
    starts: usize,
    ends: usize,
}

impl Events {
    fn note(&mut self, m: &serde_json::Value) {
        if m.get("method").and_then(|v| v.as_str()) == Some("event") {
            match m["params"]["type"].as_str() {
                Some("agent/start") => self.starts += 1,
                Some("agent/end") => self.ends += 1,
                _ => {}
            }
        }
    }

    fn wait<R: std::io::BufRead, W: std::io::Write>(&mut self, rpc: &mut LineRpc<R, W>, id: u64) -> serde_json::Value {
        loop {
            let m = rpc.read();
            if m.get("method").is_none() && m["id"] == id {
                return m;
            }
            self.note(&m);
        }
    }
}
