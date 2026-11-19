//! C10 tests: custom message types (`validate` + `render`), delivery modes, display-only
//! (`session:record` / `entry_renderer`) vs entering model context (`message:append`),
//! Markdown transforms across surfaces, and RPC schema/events parity.

use std::process::Stdio;
use std::sync::Arc;

use mare_host::{Host, HostOptions};
use mare_shared::ui::{Mode, Node, UiCmd, UiShared};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::common::*;

fn ui_host_opts(env: &TestEnv, script: Value) -> HostOptions {
    let mut b = env.host().faux(script);
    b.opts.mode = Mode::Tui;
    b.opts
}

async fn eval_json(h: &Host, expr: &str) -> Value {
    let raw: String = eval(h, &format!("return mare.json.encode((function()\n{expr}\nend)())")).await;
    serde_json::from_str(&raw).unwrap()
}

async fn tui_host(env: &TestEnv, script: Value) -> (Arc<Host>, mpsc::UnboundedReceiver<UiCmd>, Arc<UiShared>) {
    let ui = UiShared::new();
    let (tx, rx) = mpsc::unbounded_channel();
    *ui.tx.write().unwrap() = Some(tx);
    let h = Host::with_ui(ui_host_opts(env, script), ui.clone()).await.unwrap();
    assert!(h.kernel.problems().is_empty(), "plugin problems: {:?}", h.kernel.problems());
    (h, rx, ui)
}

fn drain_cmds(rx: &mut mpsc::UnboundedReceiver<UiCmd>) -> Vec<UiCmd> {
    let mut out = vec![];
    while let Ok(cmd) = rx.try_recv() {
        out.push(cmd);
    }
    out
}

fn render_node_plain(node: &Node, width: usize) -> String {
    let theme = mare_shared::style::Theme::default();
    mare_tui::render::render_node(node, width, &theme, 0)
        .into_iter()
        .map(|l| l.plain().trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn collect_pushed_blocks(cmds: &[UiCmd]) -> Vec<(u64, String, String, Option<String>)> {
    let mut blocks: Vec<(u64, String, String, Option<String>)> = vec![];
    for cmd in cmds {
        match cmd {
            UiCmd::BlockPush { id, kind, patch } => {
                let txt = patch
                    .node
                    .as_ref()
                    .map(|n| render_node_plain(n, 80))
                    .or_else(|| patch.markdown.clone())
                    .unwrap_or_default();
                let exp = patch.expanded.as_ref().map(|n| render_node_plain(n, 80));
                blocks.push((*id, kind.clone(), txt, exp));
            }
            UiCmd::BlockUpdate { id, patch } => {
                if let Some(entry) = blocks.iter_mut().find(|(bid, _, _, _)| bid == id) {
                    if let Some(n) = &patch.node {
                        entry.2 = render_node_plain(n, 80);
                    } else if let Some(m) = &patch.markdown {
                        entry.2 = m.clone();
                    }
                    if let Some(en) = &patch.expanded {
                        entry.3 = Some(render_node_plain(en, 80));
                    }
                }
            }
            UiCmd::Clear => blocks.clear(),
            _ => {}
        }
    }
    blocks
}

fn collect_pushed_text(cmds: &[UiCmd]) -> Vec<(u64, String, String)> {
    collect_pushed_blocks(cmds).into_iter().map(|(id, kind, txt, _)| (id, kind, txt)).collect()
}

#[tokio::test]
async fn custom_message_validate_render_display_and_model_context() {
    local(async {
        let env = TestEnv::new().await;
        // Second turn has no text, so faux echoes the last user/custom message in model context.
        let script = json!([{ "text": "seen" }, {}]);
        let (h, mut rx, _ui) = tui_host(&env, script).await;
        expose(&h);
        global(&h, "M", h.service_table("message").unwrap());

        exec(
            &h,
            r#"
            M:register_type("audit/note", {
                validate = function(msg)
                    if type(msg.details) ~= "table" or not msg.details.tag then
                        return false, "details.tag is required"
                    end
                    return true
                end,
                render = function(msg, opts)
                    local body = msg.content[1] and msg.content[1].text or ""
                    local prefix = opts.expanded and "[AUDIT FULL] " or "[AUDIT] "
                    return ui.Line({ ui.Span(prefix .. body .. " (" .. msg.details.tag .. ")"):hl("MareAccent") })
                end,
            })
            "#,
        )
        .await;

        let err: String = eval(
            &h,
            r#"
            local ok, e = pcall(function()
                M:append({ type = "audit/note", content = "bad" })
            end)
            assert(not ok, "validation must reject missing details.tag")
            return tostring(e)
            "#,
        )
        .await;
        assert!(err.contains("details.tag is required"), "{err}");

        let _ = drain_cmds(&mut rx);

        // display = true -> renders via registered renderer AND enters model context
        let res1 = eval_json(
            &h,
            r#"
            return M:append({
                type = "audit/note",
                content = "visible-custom",
                display = true,
                details = { tag = "v1" },
            })
            "#,
        )
        .await;
        assert_eq!(res1["ok"], true);
        assert_eq!(res1["status"], "appended");
        let cmds1 = drain_cmds(&mut rx);
        let rendered1 = collect_pushed_text(&cmds1);
        assert!(
            rendered1.iter().any(|(_, k, t)| k == "custom" && t.contains("[AUDIT] visible-custom (v1)")),
            "expected custom renderer output in UI commands: {rendered1:?}"
        );

        // display = false -> hidden from transcript display, STILL enters model context
        let res2 = eval_json(
            &h,
            r#"
            return M:append({
                type = "audit/note",
                content = "hidden-context-only",
                display = false,
                details = { tag = "secret" },
            })
            "#,
        )
        .await;
        assert_eq!(res2["ok"], true);
        let cmds2 = drain_cmds(&mut rx);
        let rendered2 = collect_pushed_text(&cmds2);
        assert!(rendered2.is_empty(), "display=false custom message must not push UI block: {rendered2:?}");

        // Verify both custom messages are in agent:messages() and entered the model request!
        let echo: String = eval(
            &h,
            r#"
            local msgs = A:messages()
            assert(#msgs == 2, "expected 2 custom messages in agent context, got " .. #msgs)
            assert(msgs[1].role == "custom" and msgs[1].custom_type == "audit/note")
            assert(msgs[2].role == "custom" and msgs[2].display == false)
            local r = A:continue()
            assert(not r.error, tostring(r.error))
            return r.text
            "#,
        )
        .await;
        assert_eq!(echo, "seen");

        let echo2: String = eval(
            &h,
            r#"
            -- Append another hidden custom message and continue to verify faux sees its converted text
            M:append({
                type = "audit/note",
                content = "model-sees-hidden",
                display = false,
                details = { tag = "ctx" },
            })
            local r = A:continue()
            assert(not r.error, tostring(r.error))
            return r.text
            "#,
        )
        .await;
        assert_eq!(echo2, "echo: model-sees-hidden");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn custom_entry_stays_out_of_model_context_and_replays_via_entry_renderer() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([]);
        let (h, mut rx, _ui) = tui_host(&env, script).await;
        expose(&h);
        global(&h, "U", h.service_table("ui").unwrap());

        exec(
            &h,
            r#"
            ENTRY_EVENTS = {}
            C.cordis:on("session/entry", function(ev)
                table.insert(ENTRY_EVENTS, ev.entry)
            end)
            U:entry_renderer("milestone/v1", {
                compact = function(entry)
                    return ui.Line({ ui.Span("★ " .. tostring(entry.data.label)):hl("MareAccent") })
                end,
                expanded = function(entry)
                    return ui.Line({ ui.Span("★ FULL " .. tostring(entry.data.label)):hl("MareAccent") })
                end,
            })
            U:entry_renderer("state/hidden", function()
                return nil
            end)
            U:entry_renderer("broken/entry", function()
                error("boom-entry-render")
            end)
            assert(S:record("milestone/v1", { label = "phase-1" }, { persist = true }))
            assert(S:record("state/hidden", { secret = 42 }, { persist = true }))
            assert(S:record("broken/entry", { x = 1 }, { persist = true }))
            "#,
        )
        .await;

        let cmds = drain_cmds(&mut rx);
        let blocks = collect_pushed_text(&cmds);
        assert!(blocks.iter().any(|(_, k, t)| k == "entry" && t.contains("★ phase-1")), "{blocks:?}");
        assert!(
            blocks.iter().any(|(_, k, t)| k == "error" && t.contains("boom-entry-render")),
            "expected isolated renderer error notice: {blocks:?}"
        );
        assert!(!blocks.iter().any(|(_, _, t)| t.contains("42")), "nil renderer must not display: {blocks:?}");

        // Custom entries MUST NOT enter agent:messages() or LLM context!
        let (session_path, model_echo): (String, String) = eval(
            &h,
            r#"
            assert(#A:messages() == 0, "custom entries must never enter model context")
            assert(#ENTRY_EVENTS == 3, "expected 3 session/entry events")
            local r = A:prompt("only-user-prompt")
            assert(not r.error, tostring(r.error))
            return S:info().path, r.text
            "#,
        )
        .await;
        assert_eq!(model_echo, "echo: only-user-prompt");

        // Reload the session in the same TUI host and verify entry_renderer replays milestone/v1!
        let _ = drain_cmds(&mut rx);
        exec(&h, &format!(r#"assert(S:load({session_path:?}))"#)).await;
        let replay_cmds = drain_cmds(&mut rx);
        let replay_blocks = collect_pushed_text(&replay_cmds);
        assert!(
            replay_blocks.iter().any(|(_, k, t)| k == "entry" && t.contains("★ phase-1")),
            "expected replayed custom entry on session/loaded: {replay_blocks:?}"
        );
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn custom_message_delivery_modes_and_tool_pairing_safety() {
    local(async {
        let env = TestEnv::new().await;
        // Turn 1: model emits tool call; Turn 2 (after tool result): model says after-tool;
        // Turn 3 (follow_up / triggered): faux echoes last user/custom message.
        let script = json!([
            { "tool_calls": [{ "id": "c1", "name": "slow_gate", "arguments": {} }] },
            { "text": "after-tool" },
            {}
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        global(&h, "M", h.service_table("message").unwrap());

        exec(
            &h,
            r#"
            TOOL_STARTED = false
            local tx, rx = mare.task.channel()
            local rtx, rrx = mare.task.channel()
            GATE_START_RX = rx
            GATE_RELEASE_TX = rtx
            T:register("slow_gate", {
                description = "blocks until released",
                parameters = { type = "object", properties = {} },
                readonly = true,
                execute = function()
                    TOOL_STARTED = true
                    tx:send(true)
                    rrx:recv()
                    return { content = { { type = "text", text = "gate-ok" } } }
                end,
            })

            -- 1. next_turn waits until the next prompt starts
            local q = M:append({ type = "ctx/pre", content = "queued-next-turn", display = false, delivery = { deliver_as = "next_turn" } })
            assert(q.status == "queued", q.status)
            assert(#A:messages() == 0, "next_turn must wait until prompt starts")
            "#,
        )
        .await;

        // Run prompt inside Lua task so we can deterministically inject mid-turn messages on channel signal.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Value>();
        let lua_fut = async {
            let res = eval_json(
                &h,
                r#"
                local driver = mare.task.spawn(function()
                    GATE_START_RX:recv()
                    -- While busy inside tool execution:
                    -- a) trigger_turn=false defers until after tool_result & run finish
                    local def = M:append({ type = "ctx/def", content = "deferred-after-run", display = true, delivery = { trigger_turn = false } })
                    assert(def.status == "deferred", def.status)
                    -- b) follow_up queues a follow-up turn
                    local fu = M:append({ type = "ctx/fu", content = "followup-custom", delivery = { deliver_as = "follow_up" } })
                    assert(fu.status == "queued", fu.status)
                    GATE_RELEASE_TX:send(true)
                end)
                local res = A:prompt("start")
                assert(not res.error, tostring(res.error))
                return res
                "#,
            )
            .await;
            let _ = done_tx.send(res);
        };
        lua_fut.await;
        let prompt_res = done_rx.await.unwrap();
        assert_eq!(prompt_res["text"], "echo: followup-custom", "expected follow_up custom message to drive turn 3: {prompt_res}");

        let msgs = eval_json(&h, "return A:messages()").await;
        let arr = msgs.as_array().unwrap();
        // Order: user("start"), custom(next_turn), assistant(tool_call), tool_result(gate-ok),
        // assistant("after-tool"), custom(follow_up), assistant("followup-custom"), custom(deferred)
        assert_eq!(arr[0]["role"], "user");
        assert_eq!(arr[1]["role"], "custom");
        assert_eq!(arr[1]["custom_type"], "ctx/pre");
        assert_eq!(arr[2]["role"], "assistant");
        assert_eq!(arr[3]["role"], "tool_result");
        assert_eq!(arr.last().unwrap()["custom_type"], "ctx/def");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn markdown_transforms_filter_surfaces_and_clean_up_on_dispose() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "thinking": "THINK_TAG body", "text": "ANS_TAG reply" }]);
        let (h, mut rx, _ui) = tui_host(&env, script).await;
        expose(&h);
        global(&h, "M", h.service_table("message").unwrap());
        global(&h, "U", h.service_table("ui").unwrap());

        let bad_surface: String = eval(
            &h,
            r#"
            local ok, e = pcall(function()
                U:markdown_transform(function(s) return s end, { message_types = { "bogus" } })
            end)
            assert(not ok, "unknown message_type must fail")
            return tostring(e)
            "#,
        )
        .await;
        assert!(bad_surface.contains("unknown markdown message_type"), "{bad_surface}");

        exec(
            &h,
            r#"
            SEEN_CTX = {}
            REM1 = U:markdown_transform(function(md, ctx)
                SEEN_CTX[#SEEN_CTX + 1] = ctx
                return (md:gsub("ANS_TAG", "ANS_OK"):gsub("THINK_TAG", "THINK_OK"):gsub("USER_TAG", "USER_OK"))
            end) -- default: user, assistant, assistant-thinking
            REM2 = U:markdown_transform(function(md)
                return (md:gsub("CUSTOM_TAG", "CUSTOM_OK"))
            end, { message_types = { "custom", "summary", "changelog" } })
            "#,
        )
        .await;

        let _ = drain_cmds(&mut rx);
        exec(
            &h,
            r#"
            local r = A:prompt("USER_TAG hello")
            assert(not r.error, tostring(r.error))
            M:append({ type = "fallback/card", content = "CUSTOM_TAG body", display = true })
            "#,
        )
        .await;
        let cmds = drain_cmds(&mut rx);
        let blocks = collect_pushed_text(&cmds);
        assert!(blocks.iter().any(|(_, k, t)| k == "user" && t.contains("USER_OK")), "{blocks:?}");
        assert!(blocks.iter().any(|(_, k, t)| k == "assistant" && t.contains("ANS_OK")), "{blocks:?}");
        assert!(blocks.iter().any(|(_, k, t)| k == "custom" && t.contains("CUSTOM_OK")), "{blocks:?}");

        exec(
            &h,
            r#"
            assert(U:transform_markdown("CUSTOM_TAG", { message_type = "summary" }).text == "CUSTOM_OK")
            assert(U:transform_markdown("CUSTOM_TAG", { message_type = "changelog" }).text == "CUSTOM_OK")
            assert(U:transform_markdown("CUSTOM_TAG", { message_type = "assistant" }).text == "CUSTOM_TAG")
            -- Thinking text was transformed at finish_thinking: check recorded contexts
            local saw_thinking, saw_streaming = false, false
            for _, c in ipairs(SEEN_CTX) do
                if c.message_type == "assistant-thinking" then saw_thinking = true end
                if c.is_streaming == true then saw_streaming = true end
            end
            assert(saw_thinking, "assistant-thinking must trigger default transformer")
            assert(saw_streaming, "streaming assistant text must trigger transformer with is_streaming=true")
            REM1()
            REM2()
            assert(U:transform_markdown("ANS_TAG", { message_type = "assistant" }).text == "ANS_TAG")
            "#,
        )
        .await;
        h.shutdown().await;
    })
    .await;
}

fn rpc_call_collecting(
    rpc: &mut LineRpc<std::io::BufReader<std::process::ChildStdout>, std::process::ChildStdin>,
    method: &str,
    params: Value,
    events: &mut Vec<Value>,
) -> Value {
    let id = rpc.request(method, params);
    loop {
        let m = rpc.read();
        if m.get("method").is_some() {
            if m["method"] == "event" {
                events.push(m["params"].clone());
            }
            continue;
        }
        if m["id"] == id {
            return m;
        }
    }
}

#[tokio::test]
async fn rpc_schema_events_and_custom_message_vs_entry_parity() {
    local(async {
        let env = TestEnv::new().await;
        let cfg_dir = env.config_dir();
        std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
        std::fs::write(
            cfg_dir.join("plugins/c10_test.lua"),
            r#"
            return {
                name = "c10_test",
                inject = { "message", "ui" },
                apply = function(ctx)
                    ctx.message:register_type("rpc/card", {
                        validate = function(msg)
                            if type(msg.details) ~= "table" or msg.details.valid ~= true then
                                return false, "rpc validation rejected"
                            end
                            return true
                        end,
                    })
                    ctx.ui:markdown_transform(function(md)
                        return (md:gsub("RAW", "TRANSFORMED"))
                    end, { message_types = { "custom" } })
                end,
            }
            "#,
        )
        .unwrap();

        let script_path = env.home.path().join("faux_script.json");
        std::fs::write(&script_path, json!([]).to_string()).unwrap();
        let mut child = mare_cmd()
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &script_path)
            .current_dir(&env.cwd)
            .args(["--rpc", "--model", "faux/echo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut rpc = LineRpc::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

        let init =
            rpc.call("initialize", json!({ "protocolVersion": "2.1", "client": { "name": "c10-rpc-test" } }), |_| {
                json!(null)
            });
        assert!(init["error"].is_null(), "{init}");
        let advertised = init["result"]["capabilities"]["methods"].as_array().unwrap();
        for name in ["message.append", "message.list_types", "session.record", "ui.transform_markdown"] {
            assert!(advertised.iter().any(|m| m == name), "missing capability {name}: {advertised:?}");
        }
        assert!(
            !advertised.iter().any(|m| m == "markdown.transform") && !advertised.iter().any(|m| m == "message.types"),
            "legacy markdown.transform and message.types must not be advertised: {advertised:?}"
        );

        let mut events = vec![];
        let sub = rpc_call_collecting(&mut rpc, "events.subscribe", json!({}), &mut events);
        assert!(sub["error"].is_null(), "{sub}");

        let sess = rpc_call_collecting(&mut rpc, "session.new", json!({}), &mut events);
        assert!(sess["error"].is_null(), "{sess}");
        let sid = sess["result"]["id"].as_str().unwrap().to_string();

        let old_types = rpc_call_collecting(&mut rpc, "message.types", json!({}), &mut events);
        assert_eq!(old_types["error"]["data"]["code"], "method_not_found", "{old_types}");

        let types = rpc_call_collecting(&mut rpc, "message.list_types", json!({}), &mut events);
        assert!(types["error"].is_null(), "{types}");
        assert_eq!(types["result"]["data"], json!([{ "type": "rpc/card" }]), "{types}");

        // Session-scoped message.append requires valid session_id.
        let missing_sid =
            rpc_call_collecting(&mut rpc, "message.append", json!({ "type": "rpc/card", "content": "x" }), &mut events);
        assert_eq!(missing_sid["error"]["data"]["code"], "invalid_arguments", "{missing_sid}");

        let bad = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({ "session_id": sid, "type": "rpc/card", "content": "nope", "details": { "valid": false } }),
            &mut events,
        );
        assert!(bad["error"]["message"].as_str().unwrap_or("").contains("rpc validation rejected"), "{bad}");

        let rec = rpc_call_collecting(
            &mut rpc,
            "session.record",
            json!({
                "kind": "rpc/entry",
                "data": { "k": "display-only" },
                "sessionId": sess["result"]["id"],
                "generation": sess["result"]["generation"],
                "persist": true,
            }),
            &mut events,
        );
        assert_eq!(rec["result"]["written"], true, "{rec}");

        let app = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": sid,
                "type": "rpc/card",
                "content": "from-rpc-custom",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert_eq!(app["result"]["ok"], true, "{app}");
        assert_eq!(app["result"]["status"], "appended", "{app}");
        assert!(app["result"].get("duplicate").is_none(), "{app}");

        // Retrying the same request_id replays without appending a duplicate message.
        let replay = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": sid,
                "type": "rpc/card",
                "content": "from-rpc-custom",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert_eq!(replay["result"]["ok"], true, "{replay}");
        assert_eq!(replay["result"]["status"], "appended", "{replay}");
        assert_eq!(replay["result"]["duplicate"], true, "{replay}");

        // Reusing request_id with different content returns request_id_conflict.
        let conflict = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": sid,
                "type": "rpc/card",
                "content": "different-content",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert_eq!(conflict["error"]["data"]["code"], "request_id_conflict", "{conflict}");

        let legacy_xform = rpc_call_collecting(
            &mut rpc,
            "markdown.transform",
            json!({ "text": "hello RAW", "message_type": "custom" }),
            &mut events,
        );
        assert_eq!(legacy_xform["error"]["code"], -32601, "legacy markdown.transform must be removed: {legacy_xform}");

        let xform = rpc_call_collecting(
            &mut rpc,
            "ui.transform_markdown",
            json!({ "text": "hello RAW", "message_type": "custom" }),
            &mut events,
        );
        assert_eq!(xform["result"]["text"], "hello TRANSFORMED", "{xform}");

        let msgs = rpc_call_collecting(&mut rpc, "session.messages", json!({}), &mut events);
        let msg_arr = msgs["result"]["messages"].as_array().unwrap();
        assert_eq!(msg_arr.len(), 1, "only custom message enters session.messages: {msgs}");
        assert_eq!(msg_arr[0]["role"], "custom");
        assert_eq!(msg_arr[0]["custom_type"], "rpc/card");

        // Switch away to a fresh session, then resume the first session so the receipt reloads from disk.
        let other = rpc_call_collecting(&mut rpc, "session.new", json!({}), &mut events);
        assert!(other["error"].is_null(), "{other}");
        let resumed = rpc_call_collecting(&mut rpc, "session.resume", json!({ "session": sid }), &mut events);
        assert!(resumed["error"].is_null(), "{resumed}");
        let resumed_sid = resumed["result"]["id"].as_str().unwrap().to_string();
        let replay_after_resume = rpc_call_collecting(
            &mut rpc,
            "message.append",
            json!({
                "session_id": resumed_sid,
                "type": "rpc/card",
                "content": "from-rpc-custom",
                "display": false,
                "details": { "valid": true },
                "request_id": "msg-append-1"
            }),
            &mut events,
        );
        assert_eq!(replay_after_resume["result"]["duplicate"], true, "{replay_after_resume}");

        let entries = rpc_call_collecting(&mut rpc, "session.entries", json!({}), &mut events);
        let entry_arr = entries["result"]["entries"].as_array().unwrap();
        assert!(entry_arr.iter().any(|e| e["type"] == "custom" && e["kind"] == "rpc/entry"), "{entries}");
        assert!(entry_arr.iter().any(|e| e["type"] == "message" && e["message"]["role"] == "custom"), "{entries}");

        let prompt =
            rpc_call_collecting(&mut rpc, "prompt", json!({ "text": "after-rpc-custom", "wait": true }), &mut events);
        assert!(prompt["error"].is_null(), "{prompt}");
        assert_eq!(prompt["result"]["result"]["text"], "echo: after-rpc-custom", "{prompt}");

        assert!(
            events.iter().any(|e| e["type"] == "session/entry" && e["data"]["entry"]["kind"] == "rpc/entry"),
            "expected session/entry notification in RPC stream: {events:?}"
        );
        assert!(
            events.iter().any(|e| e["type"] == "agent/message"
                && e["data"]["message"]["role"] == "custom"
                && e["data"]["message"]["custom_type"] == "rpc/card"),
            "expected agent/message custom notification in RPC stream: {events:?}"
        );

        let shut = rpc_call_collecting(&mut rpc, "shutdown", json!({}), &mut events);
        assert!(shut["error"].is_null(), "{shut}");
        let _ = child.wait();
    })
    .await;
}

#[tokio::test]
async fn rpc_client_registers_message_type_entry_renderer_and_markdown_transform_with_callbacks() {
    local(async {
        let env = TestEnv::new().await;
        let script_path = env.home.path().join("faux_script.json");
        std::fs::write(&script_path, json!([]).to_string()).unwrap();
        let mut child = mare_cmd()
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &script_path)
            .current_dir(&env.cwd)
            .args(["--rpc", "--model", "faux/echo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut rpc = LineRpc::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

        // Missing capabilities.callbacks refuses remote callback registration with `unsupported`.
        let init_no_cb = rpc.call(
            "initialize",
            json!({
                "protocolVersion": "2.1",
                "client": { "name": "c10-client-parity" },
                "capabilities": { "renderers": true }
            }),
            |_| json!(null),
        );
        assert!(init_no_cb["error"].is_null(), "{init_no_cb}");
        let unsupported =
            rpc.call("message.register_type", json!({ "type": "client/card", "callbacks": ["validate"] }), |_| {
                json!(null)
            });
        assert_eq!(unsupported["error"]["data"]["code"], "unsupported", "{unsupported}");

        let init = rpc.call(
            "initialize",
            json!({
                "protocolVersion": "2.1",
                "client": { "name": "c10-client-parity" },
                "capabilities": { "callbacks": true, "renderers": true }
            }),
            |_| json!(null),
        );
        assert!(init["error"].is_null(), "{init}");
        let advertised = init["result"]["capabilities"]["methods"].as_array().unwrap();
        for name in ["message.register_type", "entry.renderer", "markdown.register_transform"] {
            assert!(advertised.iter().any(|m| m == name), "missing capability {name}: {advertised:?}");
        }
        assert_eq!(init["result"]["capabilities"]["callbacks"]["callbacks"], true, "{init}");
        assert_eq!(init["result"]["capabilities"]["callbacks"]["renderers"], true, "{init}");

        let sess = rpc.call("session.new", json!({}), |_| json!(null));
        let sid = sess["result"]["id"].as_str().unwrap().to_string();

        let reg_type = rpc.call(
            "message.register_type",
            json!({ "type": "client/card", "callbacks": ["validate", "render"] }),
            |_| json!(null),
        );
        let reg_id = reg_type["result"]["registration_id"].as_str().expect("registration_id").to_string();

        let types = rpc.call("message.list_types", json!({}), |_| json!(null));
        assert_eq!(types["result"]["data"], json!([{ "type": "client/card" }]), "{types}");

        let mut validate_calls = vec![];
        let bad = rpc.call(
            "message.append",
            json!({ "session_id": sid, "type": "client/card", "content": "nope", "details": { "ok": false } }),
            |cb| {
                if cb["method"] == "callback.call" && cb["params"]["callback"] == "validate" {
                    validate_calls.push(cb.clone());
                    let ok = cb["params"]["arguments"]["message"]["details"]["ok"].as_bool().unwrap_or(false);
                    return json!({ "valid": ok, "reason": "client rejected" });
                }
                json!(null)
            },
        );
        assert_eq!(bad["error"]["data"]["code"], "invalid_arguments", "{bad}");
        assert!(bad["error"]["message"].as_str().unwrap_or("").contains("client rejected"), "{bad}");
        assert_eq!(validate_calls.len(), 1, "{validate_calls:?}");
        assert_eq!(validate_calls[0]["params"]["registration_id"], reg_id, "{validate_calls:?}");

        let good = rpc.call(
            "message.append",
            json!({ "session_id": sid, "type": "client/card", "content": "accepted", "details": { "ok": true } }),
            |cb| {
                if cb["method"] == "callback.call" && cb["params"]["callback"] == "validate" {
                    validate_calls.push(cb.clone());
                    let ok = cb["params"]["arguments"]["message"]["details"]["ok"].as_bool().unwrap_or(false);
                    return json!({ "valid": ok });
                }
                json!(null)
            },
        );
        assert_eq!(good["result"]["ok"], true, "{good}");
        assert_eq!(validate_calls.len(), 2, "{validate_calls:?}");

        // Releasing the registration removes the custom message type cleanly.
        let rel = rpc.call("registrations.release", json!({ "registration_id": reg_id }), |_| json!(null));
        assert_eq!(rel["result"]["removed"], true, "{rel}");
        let after_rel = rpc.call("message.list_types", json!({}), |_| json!(null));
        assert_eq!(after_rel["result"]["data"], json!([]), "{after_rel}");

        let reg_entry = rpc.call("entry.renderer", json!({ "kind": "client/entry" }), |_| json!(null));
        assert_eq!(reg_entry["result"]["ok"], true, "{reg_entry}");

        let reg_xform = rpc.call("markdown.register_transform", json!({ "messageTypes": ["custom"] }), |_| json!(null));
        assert_eq!(reg_xform["result"]["ok"], true, "{reg_xform}");
        let xform_id = reg_xform["result"]["id"].as_str().unwrap().to_string();

        let mut xform_calls = vec![];
        let xformed =
            rpc.call("ui.transform_markdown", json!({ "text": "hello RAW", "message_type": "custom" }), |cb| {
                if cb["method"] == "markdown.transform_call" {
                    xform_calls.push(cb.clone());
                    let text = cb["params"]["text"].as_str().unwrap_or("");
                    return json!({ "text": text.replace("RAW", "CLIENT_TRANSFORMED") });
                }
                json!(null)
            });
        assert_eq!(xformed["result"]["text"], "hello CLIENT_TRANSFORMED", "{xformed}");
        assert_eq!(xform_calls.len(), 1, "{xform_calls:?}");
        assert_eq!(xform_calls[0]["params"]["id"], xform_id);

        let untouched =
            rpc.call("ui.transform_markdown", json!({ "text": "hello RAW", "message_type": "user" }), |cb| {
                if cb["method"] == "markdown.transform_call" {
                    xform_calls.push(cb.clone());
                }
                json!(null)
            });
        assert_eq!(untouched["result"]["text"], "hello RAW", "{untouched}");
        assert_eq!(xform_calls.len(), 1, "user surface should not invoke custom-only transform");

        let shut = rpc.call("shutdown", json!({}), |_| json!(null));
        assert!(shut["error"].is_null(), "{shut}");
        let _ = child.wait();
    })
    .await;
}

/// Ported from Codex `codex-rs/app-server/tests/suite/v2/turn_steer.rs:258`,
/// dsh `packages/core/agent-loop/tests/inbox.spec.ts:177`, and
/// Kimi Code `packages/node-sdk/test/session-prompt-input.test.ts:59`.
#[tokio::test]
async fn custom_message_steer_delivery_preserves_tool_pairing_and_reaches_next_step() {
    local(async {
        let env = TestEnv::new().await;
        // Turn 1 emits a tool call; Turn 2 (right after tool_result + mid-turn steer) echoes last user/custom msg.
        let script = json!([
            { "tool_calls": [{ "id": "c_steer", "name": "slow_gate", "arguments": {} }] },
            {}
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        global(&h, "M", h.service_table("message").unwrap());

        exec(
            &h,
            r#"
            local tx, rx = mare.task.channel()
            local rtx, rrx = mare.task.channel()
            GATE_START_RX = rx
            GATE_RELEASE_TX = rtx
            T:register("slow_gate", {
                description = "blocks until released",
                parameters = { type = "object", properties = {} },
                readonly = true,
                execute = function()
                    tx:send(true)
                    rrx:recv()
                    return { content = { { type = "text", text = "gate-ok" } } }
                end,
            })
            "#,
        )
        .await;

        let res = eval_json(
            &h,
            r#"
            STEER_STATUS = nil
            mare.task.spawn(function()
                GATE_START_RX:recv()
                local st = M:append(
                    { type = "ctx/steer", content = "steer-note", display = false },
                    { deliver_as = "steer" }
                )
                STEER_STATUS = st.status
                GATE_RELEASE_TX:send(true)
            end)
            local r = A:prompt("start-steer")
            assert(STEER_STATUS == "queued", tostring(STEER_STATUS))
            assert(not r.error, tostring(r.error))
            return r
            "#,
        )
        .await;
        assert_eq!(res["text"], "echo: steer-note", "steer custom message must drive turn 2: {res}");

        let msgs = eval_json(&h, "return A:messages()").await;
        let arr = msgs.as_array().unwrap();
        assert_eq!(arr.len(), 5, "expected user, assistant(tool_call), tool_result, custom(steer), assistant: {msgs}");
        assert_eq!(arr[0]["role"], "user");
        assert_eq!(arr[1]["role"], "assistant");
        assert_eq!(arr[2]["role"], "tool_result");
        assert_eq!(arr[3]["role"], "custom");
        assert_eq!(arr[3]["custom_type"], "ctx/steer");
        assert_eq!(arr[4]["role"], "assistant");
        assert_eq!(arr[4]["content"][0]["text"], "echo: steer-note");
        h.shutdown().await;

        // Also verify RPC `message.append` with `deliverAs: "steer"` during an in-flight host tool call.
        let cfg_dir = env.config_dir();
        std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
        std::fs::write(
            cfg_dir.join("plugins/c10_steer_rpc.lua"),
            r#"return { name = "c10_steer_rpc", inject = { "message" }, apply = function() end }"#,
        )
        .unwrap();
        let rpc_script = env.home.path().join("faux_rpc_steer.json");
        std::fs::write(
            &rpc_script,
            json!([
                { "tool_calls": [{ "id": "rc1", "name": "host_gate", "arguments": {} }] },
                {}
            ])
            .to_string(),
        )
        .unwrap();
        let mut child = mare_cmd()
            .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &rpc_script)
            .current_dir(&env.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut rpc = LineRpc::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
        let init = rpc.call("initialize", json!({ "protocolVersion": "2.1", "capabilities": { "tools": true } }), |_| {
            json!(null)
        });
        assert!(init["error"].is_null(), "{init}");
        let sid = init["result"]["session_id"].as_str().expect("session_id").to_string();
        let reg = rpc.call(
            "tools.register",
            json!({ "tools": [{ "name": "host_gate", "description": "gate", "parameters": { "type": "object", "properties": {} }, "readonly": true }] }),
            |_| json!(null),
        );
        assert!(reg["error"].is_null(), "{reg}");

        let prompt_id = json!(rpc.request("prompt", json!({ "text": "go", "wait": true })));
        let tool_cb = loop {
            let m = rpc.read();
            if m.get("method").and_then(Value::as_str) == Some("tool.call") {
                break m;
            }
        };
        let steer_id = json!(rpc.request(
            "message.append",
            json!({
                "session_id": sid,
                "type": "rpc/steer",
                "content": "rpc-steer-note",
                "display": false,
                "delivery": { "deliver_as": "steer" }
            }),
        ));
        let steer_resp = loop {
            let m = rpc.read();
            if m["id"] == steer_id {
                break m;
            }
        };
        assert_eq!(steer_resp["result"]["status"], "queued", "{steer_resp}");
        rpc.send(json!({ "jsonrpc": "2.0", "id": tool_cb["id"], "result": { "content": "gate-done" } }));
        let prompt_resp = loop {
            let m = rpc.read();
            if m["id"] == prompt_id {
                break m;
            }
        };
        assert_eq!(prompt_resp["result"]["result"]["text"], "echo: rpc-steer-note", "{prompt_resp}");

        let _ = rpc.call("shutdown", json!({}), |_| json!(null));
        let _ = child.wait();
    })
    .await;
}

/// Ported from dsh `packages/core/agent-tool-presentation/tests/agent-tool-presentation.spec.ts:1`
/// and Codex `codex-rs/tui/tests/suite/vt100_live_commit.rs:6` (compact vs expanded view + Ctrl+T).
#[tokio::test]
async fn custom_message_and_entry_renderers_populate_expanded_nodes_and_ctrl_t_transcript() {
    local(async {
        {
            let env = TestEnv::new().await;
            let (h, mut rx, _ui) = tui_host(&env, json!([])).await;
            expose(&h);
            global(&h, "M", h.service_table("message").unwrap());
            global(&h, "U", h.service_table("ui").unwrap());

            exec(
                &h,
                r#"
                M:register_type("audit/exp", {
                    render = function(msg, opts)
                        local prefix = opts.expanded and "[AUDIT FULL] " or "[AUDIT] "
                        return ui.Line({ ui.Span(prefix .. (msg.content[1].text or "")):hl("MareAccent") })
                    end,
                })
                U:entry_renderer("milestone/exp", {
                    compact = function(entry)
                        return ui.Line({ ui.Span("★ " .. tostring(entry.data.label)):hl("MareAccent") })
                    end,
                    expanded = function(entry)
                        return ui.Line({ ui.Span("★ FULL " .. tostring(entry.data.label)):hl("MareAccent") })
                    end,
                })
                U:entry_renderer("milestone/exp_err", {
                    compact = function(entry)
                        return ui.Line({ ui.Span("COMPACT_SURVIVES " .. tostring(entry.data.label)):hl("MareAccent") })
                    end,
                    expanded = function()
                        error("expanded-boom")
                    end,
                })
                M:append({ type = "audit/exp", content = "vis-item", display = true })
                assert(S:record("milestone/exp", { label = "phase-x" }, { persist = true }))
                assert(S:record("milestone/exp_err", { label = "safe" }, { persist = true }))
                "#,
            )
            .await;

            let blocks = collect_pushed_blocks(&drain_cmds(&mut rx));
            assert!(
                blocks.iter().any(|(_, k, c, e)| k == "custom"
                    && c.contains("[AUDIT] vis-item")
                    && e.as_deref().is_some_and(|s| s.contains("[AUDIT FULL] vis-item"))),
                "custom message must populate both compact and expanded nodes: {blocks:?}"
            );
            assert!(
                blocks.iter().any(|(_, k, c, e)| k == "entry"
                    && c.contains("★ phase-x")
                    && e.as_deref().is_some_and(|s| s.contains("★ FULL phase-x"))),
                "entry renderer must populate both compact and expanded nodes: {blocks:?}"
            );
            assert!(
                blocks.iter().any(|(_, k, c, _)| k == "entry" && c.contains("COMPACT_SURVIVES safe")),
                "error in expanded renderer must not drop compact block: {blocks:?}"
            );
            h.shutdown().await;
        }

        // Real TUI Vt: wait for startup, render compact custom message & entry, then press Ctrl+T.
        let env2 = TestEnv::new().await;
        let mut b = env2.host().faux(json!([])).config(json!({
            "logo": false,
            "plugins": { "permissions": { "enabled": true }, "onboarding": { "extras": false } }
        }));
        b.opts.mode = Mode::Tui;
        let mut vt = mare_cli::testkit::Vt::new(b.opts, 100, 30).await.unwrap();
        let nz = |n: u16| std::num::NonZeroU16::new(n).unwrap();
        let mut parser = vt100::Parser::new(nz(30), nz(100), 500);
        let start_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while vt.starting() {
            vt.frame().await;
            parser.process(&vt.output());
            assert!(std::time::Instant::now() < start_deadline, "startup never settled:\n{}", parser.screen().contents());
            tokio::time::sleep(std::time::Duration::from_millis(15)).await; // sleep-ok: poll startup completion
        }

        expose(&vt.host);
        global(&vt.host, "M", vt.host.service_table("message").unwrap());
        global(&vt.host, "U", vt.host.service_table("ui").unwrap());
        exec(
            &vt.host,
            r#"
            M:register_type("tui/exp", {
                render = function(msg, opts)
                    local prefix = opts.expanded and "[TUI_FULL] " or "[TUI_COMPACT] "
                    return ui.Line({ ui.Span(prefix .. (msg.content[1].text or "")):hl("MareAccent") })
                end,
            })
            U:entry_renderer("tui/entry", {
                compact = function(entry) return ui.Line({ ui.Span("COMPACT_" .. entry.data.v):hl("MareAccent") }) end,
                expanded = function(entry) return ui.Line({ ui.Span("EXPANDED_" .. entry.data.v):hl("MareAccent") }) end,
            })
            M:append({ type = "tui/exp", content = "note1", display = true })
            assert(S:record("tui/entry", { v = "row1" }, { persist = true }))
            "#,
        )
        .await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            vt.frame().await;
            parser.process(&vt.output());
            let scr = parser.screen().contents();
            if scr.contains("[TUI_COMPACT] note1") && scr.contains("COMPACT_row1") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "compact blocks never appeared:\n{scr}");
            tokio::time::sleep(std::time::Duration::from_millis(15)).await; // sleep-ok: poll virtual terminal frame until rendered
        }
        vt.key(mare_tui::tty::KeyEvent::new(
            mare_tui::tty::KeyCode::Char('t'),
            mare_tui::tty::Modifiers::CONTROL,
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            vt.frame().await;
            parser.process(&vt.output());
            let scr = parser.screen().contents();
            if scr.contains("[TUI_FULL] note1") && scr.contains("EXPANDED_row1") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "expanded blocks never appeared in Ctrl+T:\n{scr}");
            tokio::time::sleep(std::time::Duration::from_millis(15)).await; // sleep-ok: poll expanded transcript overlay until rendered
        }
        vt.shutdown().await;
    })
    .await;
}

/// Ported from dsh `packages/sdk/client/tests/user-questions.spec.ts:34,45` and
/// `packages/acp/acp/tests/edges.spec.ts:120` (missing capability / invalid payloads fail closed).
#[tokio::test]
async fn rpc_custom_message_capabilities_and_invalid_inputs_fail_closed() {
    local(async {
        let env = TestEnv::new().await;
        let script_path = env.home.path().join("faux_c10_neg.json");
        std::fs::write(&script_path, json!([]).to_string()).unwrap();
        let mut child = mare_cmd()
            .env("MARE_HOME", env.home.path())
            .env("MARE_FAUX_SCRIPT", &script_path)
            .current_dir(&env.cwd)
            .args(["--rpc", "--model", "faux/echo", "--no-session"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut rpc = LineRpc::new(std::io::BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

        // Initialize WITHOUT capabilities.callbacks or capabilities.renderers.
        let init = rpc.call("initialize", json!({ "protocolVersion": "2.1", "capabilities": {} }), |_| json!(null));
        assert!(init["error"].is_null(), "{init}");
        let sid = init["result"]["session_id"].as_str().expect("session_id").to_string();

        let empty_type = rpc.call("message.register_type", json!({ "type": "   " }), |_| json!(null));
        assert_eq!(empty_type["error"]["code"], -32602, "{empty_type}");
        let empty_kind = rpc.call("entry.renderer", json!({ "kind": "" }), |_| json!(null));
        assert_eq!(empty_kind["error"]["code"], -32602, "{empty_kind}");

        let reg = rpc.call("message.register_type", json!({ "type": "nocap/card", "callbacks": ["validate"] }), |_| {
            panic!("unexpected callback when capability absent")
        });
        assert_eq!(reg["error"]["data"]["code"], "unsupported", "{reg}");
        assert!(
            reg["error"]["message"].as_str().unwrap_or("").contains("callbacks"),
            "missing capabilities.callbacks must fail explicitly without callback or hang: {reg}"
        );

        let bad_delivery = rpc.call(
            "message.append",
            json!({ "session_id": sid, "type": "free/card", "content": "x", "delivery": { "deliver_as": "bogus" } }),
            |_| json!(null),
        );
        assert!(bad_delivery["error"].is_object(), "invalid deliver_as must fail: {bad_delivery}");

        let msgs = rpc.call("session.messages", json!({}), |_| json!(null));
        assert_eq!(msgs["result"]["messages"], json!([]), "failed appends must not leak into messages: {msgs}");

        let shut = rpc.call("shutdown", json!({}), |_| json!(null));
        assert!(shut["error"].is_null(), "{shut}");
        let _ = child.wait();
    })
    .await;
}

/// Ported from dsh `packages/sdk/client/tests/user-questions.spec.ts:34,45` and
/// `packages/acp/acp/tests/edges.spec.ts:120` (explicit false capabilities & malformed
/// `message.render`/`entry.render` results must neither silently pass nor hang later requests).
#[tokio::test]
async fn rpc_malformed_render_callbacks_and_false_capabilities_fail_explicitly_without_hanging() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    local(async {
        async fn rpc_send(w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, msg: Value) {
            let line = serde_json::to_string(&msg).unwrap();
            w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            w.flush().await.unwrap();
        }
        async fn rpc_read(r: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>) -> Value {
            let mut line = String::new();
            let n = r.read_line(&mut line).await.unwrap();
            assert!(n > 0, "unexpected EOF waiting for RPC line");
            serde_json::from_str(&line).unwrap()
        }
        async fn call_with(
            cr: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
            cw: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            id: u64,
            method: &str,
            params: Value,
            on_cb: &mut dyn FnMut(&str) -> Value,
        ) -> Value {
            rpc_send(cw, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
            loop {
                let msg = rpc_read(cr).await;
                if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    return msg;
                }
                if let Some(cb_method) = msg.get("method").and_then(|v| v.as_str())
                    && let Some(cb_id) = msg.get("id")
                {
                    let res = on_cb(cb_method);
                    rpc_send(cw, json!({ "jsonrpc": "2.0", "id": cb_id, "result": res })).await;
                }
            }
        }

        // 1) Explicit `capabilities.callbacks = false`: registering callback type rejects without callback or hang.
        {
            let env1 = TestEnv::new().await;
            let (h1, _rx1, _ui1) = tui_host(&env1, json!([])).await;
            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let srv = tokio::task::spawn_local(mare_cli::rpc::serve(h1.clone(), sr, sw, true, std::future::pending()));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = BufReader::new(cr);

            let init = call_with(
                &mut cr,
                &mut cw,
                1,
                "initialize",
                json!({ "protocolVersion": "2.1", "capabilities": { "callbacks": false, "renderers": false } }),
                &mut |_| json!(null),
            )
            .await;
            assert!(init["error"].is_null(), "{init}");
            let denied = call_with(
                &mut cr,
                &mut cw,
                2,
                "message.register_type",
                json!({ "type": "falsecap/card", "callbacks": ["validate", "render"] }),
                &mut |m| panic!("unexpected callback {m} when capability is false"),
            )
            .await;
            assert_eq!(denied["error"]["data"]["code"], "unsupported", "{denied}");
            assert!(
                denied["error"]["message"].as_str().unwrap_or("").contains("callbacks"),
                "capabilities.callbacks=false must fail explicitly: {denied}"
            );
            drop(cw);
            drop(cr);
            tokio::time::timeout(std::time::Duration::from_secs(5), srv).await.unwrap().unwrap();
            h1.shutdown().await;
        }

        // 2) Malformed `message.render` / `entry.render` results must surface fallback/error blocks
        //    and leave subsequent RPC calls responsive.
        let env2 = TestEnv::new().await;
        let (h, mut rx, _ui) = tui_host(&env2, json!([])).await;
        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let srv = tokio::task::spawn_local(mare_cli::rpc::serve(h.clone(), sr, sw, true, std::future::pending()));
        let (cr, mut cw) = tokio::io::split(client);
        let mut cr = BufReader::new(cr);

        let init = call_with(
            &mut cr,
            &mut cw,
            10,
            "initialize",
            json!({ "protocolVersion": "2.1", "capabilities": { "callbacks": true, "renderers": true } }),
            &mut |_| json!(null),
        )
        .await;
        assert!(init["error"].is_null(), "{init}");

        let sess = call_with(&mut cr, &mut cw, 11, "session.new", json!({}), &mut |_| json!(null)).await;
        assert!(sess["error"].is_null(), "{sess}");
        let sid = sess["result"]["id"].clone();
        let generation = sess["result"]["generation"].clone();

        for (id, method, params) in [
            (12, "message.register_type", json!({ "type": "badrender/empty", "callbacks": ["render"] })),
            (13, "message.register_type", json!({ "type": "badrender/malformed", "callbacks": ["render"] })),
        ] {
            let reg = call_with(&mut cr, &mut cw, id, method, params, &mut |_| json!(null)).await;
            assert!(reg["result"]["registration_id"].is_string(), "{reg}");
        }
        assert_eq!(
            call_with(&mut cr, &mut cw, 14, "entry.renderer", json!({ "kind": "badentry/malformed" }), &mut |_| json!(null))
                .await["result"]["ok"],
            true
        );

        drain_cmds(&mut rx);
        let r_empty = call_with(
            &mut cr,
            &mut cw,
            15,
            "message.append",
            json!({ "session_id": sid, "type": "badrender/empty", "content": "FALLBACK_BODY" }),
            &mut |_| json!({}),
        )
        .await;
        assert_eq!(r_empty["result"]["ok"], true, "{r_empty}");

        let r_bad_msg = call_with(
            &mut cr,
            &mut cw,
            16,
            "message.append",
            json!({ "session_id": sid, "type": "badrender/malformed", "content": "IGNORED" }),
            &mut |_| json!("not-an-object"),
        )
        .await;
        assert_eq!(r_bad_msg["result"]["ok"], true, "{r_bad_msg}");

        let r_bad_entry = call_with(
            &mut cr,
            &mut cw,
            17,
            "session.record",
            json!({ "kind": "badentry/malformed", "data": { "x": 1 }, "sessionId": sid, "generation": generation, "persist": false }),
            &mut |_| json!("not-an-object"),
        )
        .await;
        assert_eq!(r_bad_entry["result"]["written"], true, "{r_bad_entry}");

        let types_after = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            call_with(&mut cr, &mut cw, 18, "message.list_types", json!({}), &mut |_| json!(null)),
        )
        .await
        .expect("subsequent message.list_types must not hang");
        assert!(types_after["error"].is_null(), "{types_after}");

        let blocks = collect_pushed_blocks(&drain_cmds(&mut rx));
        assert!(
            blocks.iter().any(|(_, k, t, _)| k == "custom" && t.contains("[badrender/empty]") && t.contains("FALLBACK_BODY")),
            "missing-node message.render must fall back to default custom block: {blocks:?}"
        );
        assert!(
            blocks.iter().any(|(_, k, t, _)| k == "error" && t.contains("message renderer error (badrender/malformed)")),
            "malformed message.render must emit an error block: {blocks:?}"
        );
        assert!(
            blocks.iter().any(|(_, k, t, _)| k == "error" && t.contains("entry renderer error (badentry/malformed)")),
            "malformed entry.render must emit an error block: {blocks:?}"
        );

        drop(cw);
        drop(cr);
        tokio::time::timeout(std::time::Duration::from_secs(5), srv).await.unwrap().unwrap();
        h.shutdown().await;
    })
    .await;
}
