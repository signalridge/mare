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
            C:on("agent/start", function()
                if not ENTERED then
                    ENTERED = true
                    GATE_RX:recv()
                end
            end)
            C:on("agent/end", function(e) ENDS[#ENDS + 1] = e end)
            CALLER = mare.task.spawn(function() RES = A:prompt(nil, "first") end)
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
        assert!(eval::<bool>(&h, "return A:busy(nil)").await, "the turn is still owned while parked");
        exec(&h, "GATE_TX:send(true)").await;
        wait_until(10, "abandoned turn to end and release busy", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS == 1 and not A:busy(nil)").await }
        })
        .await;
        assert_eq!(eval::<String>(&h, "return ENDS[1].text").await, "first");
        let next: String = eval(&h, r#"local r = A:prompt(nil, "second"); return tostring(r.error or r.text)"#).await;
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
                C:on("agent/start", function(e) STARTS[#STARTS + 1] = e end)
                C:on("agent/end", function(e) ENDS[#ENDS + 1] = e end)
                local calls = 0
                L:provider(nil, "faux").stream = function(req, sink)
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
                    SUMMARY = K:run(nil, nil, {{ summarize_only = true, messages = msgs }})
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
                local busy = K:busy(nil)
                A:notify(nil, "background job finished", { wake = true })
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
            let summarized: bool = eval(&h, "return type(SUMMARY) == 'string' and not K:busy(nil)").await;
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
    use std::process::{Command, Stdio};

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
                    ctx:on("hook/start", function(info)
                        if not fired and info and info.event == "frontend/prompt" then
                            fired = true
                            mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                        end
                    end)
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "ran once" }, { "text": "ran twice" }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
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
    let old = rpc.call("session.new", json!({}), |_| json!(null));
    let old_id = old["result"]["id"].as_str().expect("session.new returns the session id").to_string();

    let params = json!({ "text": "run me", "wait": false, "requestId": "req-session-moved" });
    let req_a = rpc.request("prompt", params.clone());
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // While A is parked, the active session is replaced.
    let mut seen = Events::default();
    let id = rpc.request("session.new", json!({}));
    let new = seen.wait(&mut rpc, id);
    assert_ne!(new["result"]["id"].as_str(), Some(old_id.as_str()), "{new}");

    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    let resp_a = seen.wait(&mut rpc, req_a);
    let msg = resp_a["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("session changed"), "A must be refused, not admitted into the new session: {resp_a}");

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
