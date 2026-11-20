//! Tool result states, lifecycle hook events, plugin subscriptions, and background jobs.

use crate::common::*;
use serde_json::json;

fn drain_cursor_no_loss(cursor: &mut mare_kernel::EventCursor) -> Vec<mare_kernel::TapEvent> {
    assert!(cursor.failure().borrow().is_none(), "{:?}", *cursor.failure().borrow());
    let mut out = Vec::new();
    while let Ok(Some(rec)) = cursor.try_recv() {
        match rec {
            mare_kernel::CursorRecord::Event { event, selected } if selected => out.push(event),
            mare_kernel::CursorRecord::Event { .. } => {}
            mare_kernel::CursorRecord::Dropped { count } => panic!("unexpected dropped count {count}"),
            mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => panic!("unexpected lagged {from_seq}..={to_seq}"),
        }
    }
    out
}

#[tokio::test]

async fn refused_tool_still_reports_a_model_visible_terminal_result() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "probe_refusal", "arguments": {} }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"RAN = false
            T:register("probe_refusal", { parameters = { type = "object" },
              execute = function() RAN = true; return "ran" end })
            C.cordis:get("policy"):voter("tool/before", function(call)
              if call.name == "probe_refusal" then return {decision = "deny", reason = "test refusal"} end
            end)"#,
        )
        .await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
        let res = h.prompt("go", json!({})).await.unwrap();
        let events = drain_cursor_no_loss(&mut cursor);
        let item = events.iter().find(|e| e.name == "agent/tool-result").unwrap();
        assert_eq!(item.payload["result_status"], "denied");
        assert_eq!(item.payload["execution_status"], "unknown");
        assert_eq!(item.payload["call"]["id"], item.payload["message"]["tool_call_id"]);
        assert!(!events.iter().any(|e| e.name == "agent/tool-end"));
        assert!(!eval::<bool>(&h, "return RAN").await);
        assert!(res["error"].is_null(), "{res}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn cancelled_tool_result_does_not_claim_execution_state() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([{ "tool_calls": [{ "name": "slow_result_probe", "arguments": {} }] }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"STARTED = false
            T:register("slow_result_probe", { parameters = { type = "object" },
              execute = function() STARTED = true; mare.task.sleep(60000); return "done" end })"#,
        )
        .await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
        let other = h.clone();
        let run = tokio::task::spawn_local(async move { other.prompt("go", json!({})).await.unwrap() });
        wait_until(60, "tool to start", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STARTED").await }
        })
        .await;
        h.abort().await.unwrap();
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), run).await.unwrap().unwrap();
        assert_eq!(res["error"], "aborted", "{res}");
        let events = drain_cursor_no_loss(&mut cursor);
        let item = events.iter().find(|e| e.name == "agent/tool-result").unwrap();
        assert_eq!(item.payload["result_status"], "cancelled");
        assert_eq!(item.payload["execution_status"], "unknown");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn real_faux_tool_events_can_be_strictly_serialized() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "alpha").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        let mut cursor =
            h.kernel.open_cursor(std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)));
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let catalog = mare_protocol::schema();
        let mut names = Vec::new();
        for ev in drain_cursor_no_loss(&mut cursor) {
            mare_protocol::events::validate_builtin(&ev.name, &ev.payload)
                .unwrap_or_else(|e| panic!("{}: {e}: {}", ev.name, ev.payload));
            if ev.name == "agent/tool-result" {
                crate::suite::tool_result_schema::assert_valid_tool_result_payload(&catalog, &ev.payload);
            }
            names.push(ev.name);
        }
        for name in [
            "agent/start",
            "agent/turn-start",
            "agent/stream",
            "agent/message-start",
            "agent/message-update",
            "agent/message",
            "agent/message-end",
            "agent/tool-start",
            "agent/tool-end",
            "agent/tool-result",
            "agent/turn-end",
            "agent/end",
            "usage/changed",
        ] {
            assert!(names.iter().any(|n| n == name), "missing {name}: {names:?}");
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn message_lifecycle_events_emit_in_order_and_listener_calls_are_timed() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "alpha").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "text": "hello world from faux stream" }
        ]);
        // every listener call is timed (slow_callback_ms = 0): per-call hook/start / hook/end are gone
        // on the cordis tree (CK-E A); a listener's timing is read from mare.profile
        let h = env.host().faux(script).config(json!({ "slow_callback_ms": 0 })).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            MSG_SEQ = {}
            C.cordis:on("agent/message-start", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "start", role = ev.message and ev.message.role }
            end)
            C.cordis:on("agent/message-update", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "update", role = ev.message and ev.message.role, etype = ev.event and ev.event.type }
            end)
            C.cordis:on("agent/message", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "message", role = ev.message and ev.message.role }
            end)
            C.cordis:on("agent/message-end", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "end", role = ev.message and ev.message.role }
            end)
            C.cordis:get("policy"):voter("tool/before", function() return "allow" end)
            "#,
        )
        .await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)));
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");

        let tapped = drain_cursor_no_loss(&mut cursor);
        for ev in &tapped {
            mare_protocol::events::validate_builtin(&ev.name, &ev.payload)
                .unwrap_or_else(|e| panic!("{}: {e}: {}", ev.name, ev.payload));
        }

        // Verify message lifecycle ordering on tapped public stream:
        // start -> (updates for streaming assistant) -> message -> end, balanced starts and ends.
        let msg_events: Vec<_> = tapped
            .iter()
            .filter(|e| matches!(e.name.as_str(), "agent/message-start" | "agent/message-update" | "agent/message" | "agent/message-end"))
            .collect();
        let starts = msg_events.iter().filter(|e| e.name == "agent/message-start").count();
        let ends = msg_events.iter().filter(|e| e.name == "agent/message-end").count();
        let updates = msg_events.iter().filter(|e| e.name == "agent/message-update").count();
        assert!(starts >= 4, "expected user + assistant(tool) + tool_result + assistant(text) starts: {msg_events:?}");
        assert_eq!(starts, ends, "message-start and message-end must balance: {msg_events:?}");
        assert!(updates >= 1, "expected at least one agent/message-update during stream: {msg_events:?}");
        let mut depth = 0i32;
        for ev in &msg_events {
            match ev.name.as_str() {
                "agent/message-start" => {
                    assert_eq!(depth, 0, "nested message-start before previous message-end: {msg_events:?}");
                    depth += 1;
                }
                "agent/message-update" | "agent/message" => {
                    assert_eq!(depth, 1, "{} outside active message lifecycle: {msg_events:?}", ev.name);
                }
                "agent/message-end" => {
                    assert_eq!(depth, 1, "message-end without active message-start: {msg_events:?}");
                    depth -= 1;
                }
                _ => {}
            }
        }
        assert_eq!(depth, 0);

        // Lua listeners saw the same message lifecycle.
        let lua_msg_count: usize = eval(&h, "return #MSG_SEQ").await;
        assert!(lua_msg_count >= starts * 3);

        // Listener calls are observable through mare.profile (CK-E A replaces per-call hook/*):
        // the policy listener (tool/before) and the message listeners were each timed.
        let timed: Vec<(String, i64, f64)> = eval::<Vec<mlua::Table>>(&h, "return mare.profile.callback_timings()")
            .await
            .into_iter()
            .map(|r| (r.get("event").unwrap(), r.get("count").unwrap(), r.get("max_ms").unwrap()))
            .collect();
        for event in ["tool/before", "agent/message-start", "agent/message-end"] {
            assert!(
                timed.iter().any(|(e, n, ms)| e == event && *n >= 1 && *ms >= 0.0),
                "no timing for {event} listeners: {timed:?}"
            );
        }
        h.shutdown().await;
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn background_job_uses_private_handle_and_public_json_events() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "JOBS", h.service_table("jobs").unwrap());
		exec(
			&h,
			"SAW_HANDLE = false; C.cordis:on('jobs/internal-changed', function(e) SAW_HANDLE = type(e.job.handle.wait) == 'function' end)",
		)
		.await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|event| {
            matches!(event, "jobs/changed" | "jobs/internal-changed").then_some(true)
        }));
        exec(&h, r#"JOBS:start({cmd = "true", kind = "test"})"#).await;
        let Some(mare_kernel::CursorRecord::Event { event, .. }) = cursor.recv().await else {
            panic!("expected jobs/changed event");
        };
        assert_eq!(event.name, "jobs/changed");
        assert_eq!(event.payload["job"]["kind"], "test");
        assert!(event.payload["job"].get("handle").is_none());
        assert!(cursor.try_recv().unwrap().is_none(), "process-local job event leaked to a frontend cursor");
		assert!(eval::<bool>(&h, "return SAW_HANDLE").await);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn non_json_public_plugin_extension_fails_its_subscription() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().config(json!({ "public_events": ["myplugin/event"] })).no_session().build().await;
        expose(&h);
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|name| (name == "myplugin/event").then_some(true)));
        exec(&h, r#"C.cordis:get("bus"):emit("myplugin/event", { extra = { answer = 42 }, kept = "value" })"#).await;
        let Some(mare_kernel::CursorRecord::Event { event: good, .. }) = cursor.recv().await else {
            panic!("expected good event")
        };
        assert_eq!(good.payload["extra"]["answer"], 42);
        assert_eq!(good.payload["kept"], "value");
        h.kernel
            .lua()
            .load(r#"C.cordis:get("bus"):emit("myplugin/event", { extra = function() end, kept = "value" })"#)
            .eval_async::<()>()
            .await
            .expect("unencodable public event must never throw to emitter");
        assert!(matches!(cursor.recv().await, Some(mare_kernel::CursorRecord::Dropped { count: 1 })));
        exec(&h, r#"C.cordis:get("bus"):emit("myplugin/event", { extra = { answer = 43 }, kept = "after" })"#).await;
        let Some(mare_kernel::CursorRecord::Event { event: after, .. }) = cursor.recv().await else {
            panic!("healthy cursor must keep receiving after dropped refusal")
        };
        assert_eq!(after.seq, good.seq + 1, "refused event must not allocate seq");
        assert!(cursor.failure().borrow().is_none());
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn model_changed_is_json_and_model_routes_stay_process_local() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"SAW_MAPPING = false
			C.cordis:on("llm/model-changed", function(e)
              if e.model.provider == "map-probe" then
                SAW_MAPPING = type(e.model.params.custom.wire.responses) == "function"
              end
            end)
            L:register_provider({ name = "map-probe", is_configured = function() return true end,
              models = { { id = "m", context_window = 100000, max_output = 4096,
                extra = "kept", params = { custom = { default = true,
                  wire = { responses = function() end, chat = { ["custom"] = "$value" } },
                  options = { { value = "one", wire = { responses = function() end, chat = { x = true } } } } } } } },
              stream = function() return {role = "assistant", stop_reason = "stop", content = {}} end })"#,
        )
        .await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|name| {
            matches!(name, "model/changed" | "llm/model-changed").then_some(true)
        }));
        exec(&h, r#"L:set_model("map-probe/m", {save = false})"#).await;
        let Some(mare_kernel::CursorRecord::Event { event, .. }) = cursor.recv().await else {
            panic!("expected model/changed event");
        };
        mare_protocol::events::validate_builtin(&event.name, &event.payload).unwrap();
        assert_eq!(event.payload["ref"], "map-probe/m");
        assert_eq!(event.payload["provider"], "map-probe");
        assert_eq!(event.payload["id"], "m");
        assert!(event.payload.get("model").is_none());
        assert!(cursor.try_recv().unwrap().is_none(), "process-local model event leaked to a frontend cursor");
        assert!(cursor.failure().borrow().is_none());
        assert!(eval::<bool>(&h, "return SAW_MAPPING").await);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn exception_fallback_has_an_empty_messages_array() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "unused" }])).no_session().build().await;
        let mut cursor = h.kernel.open_cursor(std::sync::Arc::new(|_| Some(true)));
        let result = h.prompt("go", json!({"messages": 42})).await.unwrap();
        assert!(result["error"].is_string(), "{result}");
        let end = drain_cursor_no_loss(&mut cursor).into_iter().rfind(|ev| ev.name == "agent/end").map(|ev| ev.payload);
        let end = end.expect("missing agent/end");
        assert_eq!(end["messages"], json!([]), "{end}");
        mare_protocol::events::validate_builtin("agent/end", &end).unwrap();
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn agent_start_projects_registered_secrets_inside_images() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            KEEP_IMG_DATA_SECRET = mare.projection.register("IMG_SECRET_DATA_99")
            KEEP_IMG_MIME_SECRET = mare.projection.register("IMG_SECRET_MIME_99")
            "#,
        )
        .await;
        let mut cursor =
            h.kernel.open_cursor(std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)));
        let res = h
            .prompt(
                "go",
                json!({
                    "images": [{
                        "type": "image",
                        "data": "prefix-IMG_SECRET_DATA_99-suffix",
                        "mime": "image/IMG_SECRET_MIME_99"
                    }]
                }),
            )
            .await
            .unwrap();
        assert!(res["error"].is_null(), "{res}");
        let start =
            drain_cursor_no_loss(&mut cursor).into_iter().find(|ev| ev.name == "agent/start").map(|ev| ev.payload);
        let start = start.expect("missing agent/start");
        mare_protocol::events::validate_builtin("agent/start", &start).unwrap();
        let serialized = start.to_string();
        assert!(!serialized.contains("IMG_SECRET_DATA_99"), "image data secret leaked: {serialized}");
        assert!(!serialized.contains("IMG_SECRET_MIME_99"), "image mime secret leaked: {serialized}");
        assert_eq!(start["images"].as_array().map(Vec::len), Some(1), "{start}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn agent_start_preserves_turn_id_when_secret_matches_field_name() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).no_session().build().await;
        expose(&h);
        exec(&h, r#"KEEP_FIELD_NAME_SECRET = mare.projection.register("turn_id")"#).await;
        let mut cursor =
            h.kernel.open_cursor(std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)));
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let events = drain_cursor_no_loss(&mut cursor);
        let start = events.iter().find(|ev| ev.name == "agent/start").map(|ev| ev.payload.clone());
        let end = events.iter().find(|ev| ev.name == "agent/end").map(|ev| ev.payload.clone());
        let start = start.expect("missing agent/start");
        let end = end.expect("missing agent/end");
        mare_protocol::events::validate_builtin("agent/start", &start).unwrap();
        mare_protocol::events::validate_builtin("agent/end", &end).unwrap();
        assert!(res["turn_id"].as_str().is_some(), "missing turn_id in prompt result: {res}");
        assert_eq!(start["turn_id"], res["turn_id"], "agent/start turn_id must match prompt result: {start}");
        assert_eq!(end["turn_id"], res["turn_id"], "agent/end turn_id must match prompt result: {end}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn agent_get_exposes_projected_registered_activity_and_provider_errors() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            KEEP_ACT_SECRET = mare.projection.register("ACTIVITY_SECRET_42")
            local ag = C.cordis:get("agent")
            ag:register_activity("plug.ok", function()
                return { status = "running", token = "prefix-ACTIVITY_SECRET_42-suffix", nested = { count = 3 } }
            end)
            ag:register_activity("plug.fail", function()
                error("activity boom")
            end)
            "#,
        )
        .await;
        let raw: String = eval(&h, r#"return mare.json.encode(C.cordis:get("agent"):get())"#).await;
        let snap: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let serialized = snap.to_string();
        assert!(!serialized.contains("ACTIVITY_SECRET_42"), "secret leaked in agent.get().activity: {serialized}");
        assert_eq!(snap["activity"]["extra"]["plug.ok"]["status"], "running", "{snap}");
        assert_eq!(snap["activity"]["extra"]["plug.ok"]["nested"]["count"], 3, "{snap}");
        let err_msg = snap["activity"]["extra_errors"]["plug.fail"].as_str().unwrap_or("");
        assert!(err_msg.contains("activity boom"), "expected provider error in extra_errors: {snap}");
        h.shutdown().await;
    })
    .await;
}
