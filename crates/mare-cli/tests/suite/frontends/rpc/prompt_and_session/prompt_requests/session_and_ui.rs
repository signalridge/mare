use super::*;

/// A blocked startup (`-c` with nothing to continue) refuses an RPC `prompt` with an error instead
/// of holding it or running it in a silent new session; `session.new` lifts
/// the block.
#[test]
fn rpc_prompt_fails_while_startup_is_blocked() {
    let home = tempfile::tempdir().unwrap();
    let faux = home.path().join("faux.json");
    std::fs::write(&faux, json!([{ "text": "answered" }]).to_string()).unwrap();
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--model", "faux/echo", "-c"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux)
        .current_dir(home.path())
        .stderr(Stdio::null());
    let mut c = RpcClient::spawn_cmd(&mut cmd);
    let init = c.call_raw("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }), |_| json!(null));
    let refused = c.call_raw(
        "agent.prompt",
        json!({ "session_id": init["result"]["session"]["session_id"].as_str().unwrap_or("blocked"), "input": "hi" }),
        |_| json!(null),
    );
    let msg = refused["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(msg.starts_with("startup blocked:") && msg.contains("session.create"), "{refused}");
    let created = c.call_raw("session.create", json!({}), |_| json!(null));
    let sid = created["result"]["session_id"].as_str().expect("session_id").to_string();
    let ok = c.call_raw("agent.prompt", json!({ "session_id": sid, "input": "hi" }), |_| json!(null));
    assert!(ok["result"]["turn_id"].is_string(), "{ok}");
    let _ = c.call_raw("agent.wait", json!({ "session_id": sid, "turn_id": ok["result"]["turn_id"] }), |_| json!(null));
    c.shutdown_and_wait();
}

/// The RPC session methods are a contract with the `session` *service*, not the built-in plugin
/// (consumers depend on service definitions, never concrete providers): a user plugin replacing
/// `session` can implement the required contract
/// and omit optional methods such as `set_default_sandbox_mode` and `rewind_conversation`.
#[test]
fn rpc_session_methods_work_against_a_replaced_session_service() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("session.lua"),
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/session_replacement.lua")),
    )
    .unwrap();
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stderr(Stdio::null());
    let mut c = RpcClient::spawn_cmd(&mut cmd);
    let init = c.call_raw("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }), |_| json!(null));
    assert!(init["result"]["protocol_version"].is_string(), "{init}");
    let new = c.call_raw("session.create", json!({}), |_| json!(null));
    assert_eq!(new["result"]["session_id"], "stub-2", "{new}");
    let list = c.call_raw("session.list", json!({}), |_| json!(null));
    let ids: Vec<&str> =
        list["result"]["data"].as_array().into_iter().flatten().filter_map(|s| s["session_id"].as_str()).collect();
    assert_eq!(ids, ["stub-1", "stub-2"], "{list}");
    let resumed = c.call_raw("session.load", json!({ "session_id": "stub-1" }), |_| json!(null));
    assert_eq!(resumed["result"]["session_id"], "stub-1", "{resumed}");
    let forked = c.call_raw("session.fork", json!({ "session_id": "stub-1" }), |_| json!(null));
    assert_eq!(forked["result"]["session_id"], "fork-3", "{forked}");
    let entries = c.call_raw("session.list_items", json!({ "session_id": "fork-3" }), |_| json!(null));
    assert_eq!(entries["result"]["leaf_entry_id"], "e1", "{entries}");
    assert_eq!(entries["result"]["data"][0]["session_id"], "fork-3", "{entries}");
    c.shutdown_and_wait();
}

#[test]
fn rpc_select_forwards_string_and_list_bodies() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("select_body.lua"),
        r#"return { name = "select-body", inject = { "commands" }, apply = function(ctx)
      ctx.commands:register("select-body", { run = function()
        mare.ui.select({title = "first", body = "line one\nline two", items = {"ok"}})
        mare.ui.select({title = "second", body = {"third", "fourth"}, items = {"ok"}})
      end })
    end }"#,
    )
    .unwrap();
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stderr(Stdio::null());
    let mut c = RpcClient::spawn_cmd(&mut cmd);
    c.call_raw("initialize", json!({"protocol_version": "3.0", "capabilities": {"ui": true}}), |_| json!(null));
    let mut bodies = Vec::new();
    let r = c.call_raw("commands.run", json!({"line": "/select-body"}), |m| {
        if m["method"] == "ui.select" {
            bodies.push(m["params"]["body"].clone());
            json!({"index": 0})
        } else {
            json!(null)
        }
    });
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(bodies, vec![json!(["line one", "line two"]), json!(["third", "fourth"])]);
    c.shutdown_and_wait();
}

#[test]
fn rpc_compact_run_replaces_compact_and_returns_structured_status() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stderr(Stdio::null());
    let mut c = RpcClient::spawn_cmd(&mut cmd);
    let init = c.call_raw("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }), |_| json!(null));
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    assert!(methods.iter().any(|v| v == "compact.run"), "missing compact.run in methods");
    assert!(!methods.iter().any(|v| v == "compact"), "legacy compact method must be gone");

    let legacy = c.call_raw("compact", json!({}), |_| json!(null));
    assert!(legacy.get("error").is_some(), "legacy compact must fail: {legacy}");

    let missing_sid = c.call_raw("compact.run", json!({}), |_| json!(null));
    assert_eq!(missing_sid["error"]["data"]["code"], "invalid_arguments", "{missing_sid}");

    let session_id = init["result"]["session"]["session_id"].as_str().unwrap().to_string();

    let res = c.call_raw("compact.run", json!({ "session_id": session_id }), |_| json!(null));
    assert!(res.get("error").is_none(), "{res}");
    assert_eq!(res["result"]["status"], json!("nothing_to_compact"), "{res}");
    assert!(res["result"]["tokens_before"].is_i64(), "{res}");
    assert_eq!(res["result"]["tokens_after"], res["result"]["tokens_before"], "{res}");

    let empty_sum =
        c.call_raw("compact.run", json!({ "session_id": session_id, "summarize_only": true, "messages": [] }), |_| {
            json!(null)
        });
    assert_eq!(empty_sum["error"]["data"]["code"], "compact.not_compacted", "{empty_sum}");

    let unknown_sid = c.call_raw("compact.run", json!({ "session_id": "nonexistent-session" }), |_| json!(null));
    assert_eq!(unknown_sid["error"]["data"]["code"], "unknown_session", "{unknown_sid}");

    for internal_reason in ["auto", "overflow", "model_switch"] {
        let rejected =
            c.call_raw("compact.run", json!({ "session_id": session_id, "reason": internal_reason }), |_| json!(null));
        assert_eq!(
            rejected["error"]["data"]["code"], "invalid_arguments",
            "internal reason `{internal_reason}` must be rejected on external RPC: {rejected}"
        );
    }

    let manual_res =
        c.call_raw("compact.run", json!({ "session_id": session_id, "reason": "manual" }), |_| json!(null));
    assert!(manual_res.get("error").is_none(), "explicit manual reason should succeed: {manual_res}");

    c.shutdown_and_wait();
}

/// Wire test for B3: `compact.run` rejects while a turn is busy by default, queues with
/// `when_busy = "queue"` (sharing the single slot with `/compact`, last writer wins), and both
/// `/compact --cancel` and Lua `ctx.compact:cancel()` withdraw the queued request.
#[test]
fn rpc_compact_run_when_busy_queues_replaces_and_cancels() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config");
    let plugins = config.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        config.join("init.lua"),
        r#"mare.setup {
            public_events = { "probe/*" },
            plugins = {
                compact = {
                    auto = false,
                    keep_recent_tokens = 1,
                    recent_user_tokens = 0,
                    stages = { "local" },
                },
            },
        }"#,
    )
    .unwrap();
    std::fs::write(
        plugins.join("compact-queue-probe.lua"),
        r###"return {
            name = "compact-queue-probe",
            inject = { "llm", "bus", "compact", "commands" },
            contracts = {
                probe = {
                    owner = "compact-queue-probe",
                    events = {
                        ["held"] = { doc = "probe", mode = "emit", expose = "both", delivery = "required", ignorable = false, data = { type = "object", additionalProperties = true }, example = {} },
                        ["summary"] = { doc = "probe", mode = "emit", expose = "both", delivery = "required", ignorable = false, data = { type = "object", additionalProperties = true }, example = {} },
                    },
                },
            },
            apply = function(ctx)
                local gate, summary_count, held_seen = nil, 0, {}
                local provider = ctx.llm:provider("faux")
                provider.stream = function(req)
                    if req.purpose == "compact" then
                        summary_count = summary_count + 1
                        local last = req.messages[#req.messages]
                        local text = ""
                        for _, b in ipairs(last and last.content or {}) do
                            if type(b) == "table" and type(b.text) == "string" then text = text .. b.text end
                        end
                        ctx.bus:emit("probe/summary", { instruction = text })
                        return {
                            role = "assistant",
                            stop_reason = "stop",
                            content = { { type = "text", text = "## Summary\nRPC-QUEUED-SUMMARY" } },
                            usage = { input = 100, output = 20, cache_read = 0, cache_write = 0 },
                        }
                    end
                    local hold_id = nil
                    for _, m in ipairs(req.messages or {}) do
                        for _, b in ipairs(m.content or {}) do
                            if type(b) == "table" and type(b.text) == "string" then
                                for id in b.text:gmatch("HOLD%-TURN%-%d+") do
                                    if not held_seen[id] then
                                        hold_id = id
                                    end
                                end
                            end
                        end
                    end
                    if hold_id then
                        held_seen[hold_id] = true
                        gate = mare.task.token()
                        ctx.bus:emit("probe/held", { id = hold_id })
                        mare.task.select(function() gate:wait() end, function() req.cancel:wait() end)
                    end
                    return {
                        role = "assistant",
                        stop_reason = "stop",
                        content = { { type = "text", text = "turn reply " .. string.rep("words ", 250) } },
                        usage = { input = 100, output = 20, cache_read = 0, cache_write = 0 },
                    }
                end
                ctx.commands:register("probe-release", { run = function() if gate then gate:cancel() end end })
                ctx.commands:register("probe-lua-cancel", { run = function() ctx.compact:cancel() end })
                ctx.commands:register("probe-count", { run = function() return summary_count end })
            end,
        }"###,
    )
    .unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stderr(Stdio::null());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);
    let init = rpc.call("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }));
    let session_id = init["session"]["session_id"].as_str().unwrap().to_owned();
    rpc.call(
        "events.subscribe",
        json!({
            "scope": "all",
            "include": [
                "probe/held",
                "probe/summary",
                "compact/queued",
                "compact/started",
                "compact/completed",
                "turn/completed",
            ],
        }),
    );

    // Build enough history for manual local compaction to run.
    let seed = rpc
        .call("agent.prompt", json!({ "session_id": session_id, "input": "SEED ".to_owned() + &"word ".repeat(300) }));
    rpc.call("agent.wait", json!({ "session_id": session_id, "turn_id": seed["turn_id"] }));
    let _ = rpc.wait_event("turn/completed");

    // 1. Default rejects while busy; when_busy = "queue" queues; /compact and RPC share one slot.
    let p1 = rpc.call("agent.prompt", json!({ "session_id": session_id, "input": "HOLD-TURN-1" }));
    let _ = rpc.wait_event("probe/held");

    let rejected = rpc.call_err("compact.run", json!({ "session_id": session_id }));
    assert_eq!(rejected["data"]["code"], "compact.not_compacted", "default must reject while busy: {rejected}");
    assert!(rejected["message"].as_str().unwrap_or("").contains("agent is busy"), "{rejected}");

    let q1 =
        rpc.call("compact.run", json!({ "session_id": session_id, "instructions": "RPC-FIRST", "when_busy": "queue" }));
    assert_eq!(q1["status"], "queued", "{q1}");
    assert!(q1["tokens_before"].is_i64() && q1["tokens_after"].is_i64(), "{q1}");
    let ev1 = rpc.wait_event("compact/queued");
    assert_eq!(ev1["data"]["queued"], true, "{ev1}");
    assert_eq!(ev1["data"]["focus"], "RPC-FIRST", "{ev1}");

    let cmd_q = rpc.call("commands.run", json!({ "session_id": session_id, "line": "/compact USER-MIDDLE" }));
    assert_eq!(cmd_q["result"]["status"], "queued", "{cmd_q}");
    let ev2 = rpc.wait_event("compact/queued");
    assert_eq!(ev2["data"]["focus"], "USER-MIDDLE", "{ev2}");

    let q2 =
        rpc.call("compact.run", json!({ "session_id": session_id, "instructions": "RPC-FINAL", "when_busy": "queue" }));
    assert_eq!(q2["status"], "queued", "{q2}");
    let ev3 = rpc.wait_event("compact/queued");
    assert_eq!(ev3["data"]["focus"], "RPC-FINAL", "{ev3}");

    rpc.call("commands.run", json!({ "session_id": session_id, "line": "/probe-release" }));
    let cleared1 = rpc.wait_event("compact/queued");
    assert_eq!(cleared1["data"]["queued"], false, "{cleared1}");
    let started1 = rpc.wait_event("compact/started");
    assert_eq!(started1["data"]["reason"], "manual", "{started1}");
    let sum = rpc.wait_event("probe/summary");
    let inst = sum["data"]["instruction"].as_str().unwrap_or("");
    assert!(inst.contains("RPC-FINAL"), "latest focus must win: {inst}");
    assert!(!inst.contains("RPC-FIRST") && !inst.contains("USER-MIDDLE"), "earlier focuses replaced: {inst}");
    let done = rpc.wait_event("compact/completed");
    assert_eq!(done["data"]["status"], "completed", "{done}");
    assert_eq!(done["data"]["reason"], "manual", "{done}");
    rpc.call("agent.wait", json!({ "session_id": session_id, "turn_id": p1["turn_id"] }));
    let _ = rpc.wait_event("turn/completed");
    let count_after_first = rpc.call("commands.run", json!({ "session_id": session_id, "line": "/probe-count" }));
    assert!(count_after_first["result"].as_i64().unwrap_or(0) >= 1, "{count_after_first}");

    // 2. RPC commands.run "/compact --cancel" drops a queued RPC request.
    let p2 = rpc.call("agent.prompt", json!({ "session_id": session_id, "input": "HOLD-TURN-2" }));
    let _ = rpc.wait_event("probe/held");
    let q_cmd = rpc
        .call("compact.run", json!({ "session_id": session_id, "instructions": "DROP-BY-CMD", "when_busy": "queue" }));
    assert_eq!(q_cmd["status"], "queued", "{q_cmd}");
    let q_cmd_ev = rpc.wait_event("compact/queued");
    assert_eq!(q_cmd_ev["data"]["queued"], true, "{q_cmd_ev}");
    assert_eq!(q_cmd_ev["data"]["focus"], "DROP-BY-CMD", "{q_cmd_ev}");
    rpc.call("commands.run", json!({ "session_id": session_id, "line": "/compact --cancel" }));
    let dropped_cmd = rpc.wait_event("compact/queued");
    assert_eq!(dropped_cmd["data"]["queued"], false, "{dropped_cmd}");
    rpc.call("commands.run", json!({ "session_id": session_id, "line": "/probe-release" }));
    rpc.call("agent.wait", json!({ "session_id": session_id, "turn_id": p2["turn_id"] }));
    let _ = rpc.wait_event("turn/completed");

    // 3. Lua ctx.compact:cancel() drops a queued RPC request.
    let p3 = rpc.call("agent.prompt", json!({ "session_id": session_id, "input": "HOLD-TURN-3" }));
    let _ = rpc.wait_event("probe/held");
    let q_lua = rpc
        .call("compact.run", json!({ "session_id": session_id, "instructions": "DROP-BY-LUA", "when_busy": "queue" }));
    assert_eq!(q_lua["status"], "queued", "{q_lua}");
    let q_lua_ev = rpc.wait_event("compact/queued");
    assert_eq!(q_lua_ev["data"]["queued"], true, "{q_lua_ev}");
    assert_eq!(q_lua_ev["data"]["focus"], "DROP-BY-LUA", "{q_lua_ev}");
    rpc.call("commands.run", json!({ "session_id": session_id, "line": "/probe-lua-cancel" }));
    let dropped_lua = rpc.wait_event("compact/queued");
    assert_eq!(dropped_lua["data"]["queued"], false, "{dropped_lua}");
    rpc.call("commands.run", json!({ "session_id": session_id, "line": "/probe-release" }));
    rpc.call("agent.wait", json!({ "session_id": session_id, "turn_id": p3["turn_id"] }));
    let _ = rpc.wait_event("turn/completed");

    // Confirm no summary ran for either cancelled request (only the first replaced run executed).
    let final_check = rpc.call("agent.prompt", json!({ "session_id": session_id, "input": "FINAL-CHECK" }));
    rpc.call("agent.wait", json!({ "session_id": session_id, "turn_id": final_check["turn_id"] }));
    let count = rpc.call("commands.run", json!({ "session_id": session_id, "line": "/probe-count" }));
    assert_eq!(count["result"], count_after_first["result"], "cancelled queued requests must not run: {count}");
    // Also verify compact.cancel remains Lua-only over RPC.
    let rpc_cancel = rpc.call_raw("compact.cancel", json!({ "session_id": session_id }), |_| json!(null));
    assert_eq!(rpc_cancel["error"]["code"], -32601, "compact.cancel stays Lua-only: {rpc_cancel}");

    // Confirm neither cancelled request emitted compact/started or compact/completed.
    let unexpected_buffered: Vec<_> = rpc
        .events
        .iter()
        .filter(|e| matches!(e["type"].as_str(), Some("compact/started" | "compact/completed")))
        .collect();
    assert!(
        unexpected_buffered.is_empty(),
        "cancelled queued requests emitted compact lifecycle events: {unexpected_buffered:?}"
    );
    let shutdown = rpc.call_raw("shutdown", json!({}), |_| json!(null));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    let unexpected_tail: Vec<_> = rpc
        .drain_and_wait()
        .into_iter()
        .filter(|m| {
            m["method"] == "event"
                && matches!(m["params"]["type"].as_str(), Some("compact/started" | "compact/completed"))
        })
        .collect();
    assert!(
        unexpected_tail.is_empty(),
        "cancelled queued requests emitted compact lifecycle events during shutdown: {unexpected_tail:?}"
    );
}
