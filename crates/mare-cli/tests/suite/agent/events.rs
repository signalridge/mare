//! Tool result states, lifecycle hook events, plugin subscriptions, and background jobs.

use crate::common::*;
use serde_json::json;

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
            T:register(C, "probe_refusal", { parameters = { type = "object" },
              execute = function() RAN = true; return "ran" end })
            C:on("tool/before", function(call)
              if call.name == "probe_refusal" then return {decision = "deny", reason = "test refusal"} end
            end)"#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        h.kernel.add_tap(tx);
        let res = h.prompt("go", json!({})).await.unwrap();
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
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
            T:register(C, "slow_result_probe", { parameters = { type = "object" },
              execute = function() STARTED = true; mare.task.sleep(60000); return "done" end })"#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        h.kernel.add_tap(tx);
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
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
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
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        let failure = h.kernel.add_reliable_tap(
            tx,
            1 << 20,
            1 << 20,
            std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)),
        );
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let catalog = mare_protocol::schema();
        let mut names = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            mare_protocol::events::validate_builtin(&ev.event.name, &ev.event.payload)
                .unwrap_or_else(|e| panic!("{}: {e}: {}", ev.event.name, ev.event.payload));
            if ev.event.name == "agent/tool-result" {
                crate::suite::tool_result_schema::assert_valid_tool_result_payload(&catalog, &ev.event.payload);
            }
            names.push(ev.event.name);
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
            "hook/start",
            "hook/end",
            "usage/changed",
        ] {
            assert!(names.iter().any(|n| n == name), "missing {name}: {names:?}");
        }
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn message_and_hook_lifecycle_events_emit_in_order_with_valid_payloads() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "alpha").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "text": "hello world from faux stream" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            MSG_SEQ = {}
            HOOK_EVENTS = {}
            C:on("agent/message-start", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "start", role = ev.message and ev.message.role }
            end)
            C:on("agent/message-update", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "update", role = ev.message and ev.message.role, etype = ev.event and ev.event.type }
            end)
            C:on("agent/message", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "message", role = ev.message and ev.message.role }
            end)
            C:on("agent/message-end", function(ev)
                MSG_SEQ[#MSG_SEQ + 1] = { kind = "end", role = ev.message and ev.message.role }
            end)
            C:on("hook/start", function(ev)
                HOOK_EVENTS[#HOOK_EVENTS + 1] = { kind = "start", id = ev.id, event = ev.event, plugin = ev.plugin, mode = ev.mode }
            end)
            C:on("hook/end", function(ev)
                HOOK_EVENTS[#HOOK_EVENTS + 1] = { kind = "end", id = ev.id, event = ev.event, plugin = ev.plugin, mode = ev.mode, status = ev.status, duration_ms = ev.duration_ms }
            end)
            C:on("tool/before", function() return "allow" end)
            "#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        let failure = h.kernel.add_reliable_tap(
            tx,
            1 << 20,
            1 << 20,
            std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)),
        );
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());

        let mut tapped = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            mare_protocol::events::validate_builtin(&ev.event.name, &ev.event.payload)
                .unwrap_or_else(|e| panic!("{}: {e}: {}", ev.event.name, ev.event.payload));
            tapped.push(ev.event);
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

        // Verify Lua listeners saw the same message lifecycle and balanced hook/start <-> hook/end.
        let lua_msg_count: usize = eval(&h, "return #MSG_SEQ").await;
        assert!(lua_msg_count >= starts * 3);

        let hook_events: Vec<_> = tapped.iter().filter(|e| matches!(e.name.as_str(), "hook/start" | "hook/end")).collect();
        assert!(!hook_events.is_empty(), "expected hook/start and hook/end events");
        let mut open_hooks = std::collections::HashMap::new();
        let mut completed_hooks = 0usize;
        let mut saw_policy = false;
        let mut saw_waterfall = false;
        for ev in &hook_events {
            let target = ev.payload["event"].as_str().unwrap();
            assert!(!matches!(target, "hook/start" | "hook/end"), "hook lifecycle must not recurse: {ev:?}");
            let id = ev.payload["id"].as_str().unwrap().to_string();
            let mode = ev.payload["mode"].as_str().unwrap();
            if mode == "policy" && target == "tool/before" {
                saw_policy = true;
            }
            if mode == "waterfall" {
                saw_waterfall = true;
            }
            if ev.name == "hook/start" {
                assert!(open_hooks.insert(id, (target.to_string(), mode.to_string())).is_none());
            } else {
                let (exp_target, exp_mode) = open_hooks.remove(&id).expect("hook/end without matching hook/start");
                assert_eq!(exp_target, target);
                assert_eq!(exp_mode, mode);
                assert!(ev.payload["duration_ms"].as_f64().is_some_and(|d| d >= 0.0));
                completed_hooks += 1;
            }
        }
        assert!(open_hooks.is_empty(), "unclosed hook/start events: {open_hooks:?}");
        assert!(completed_hooks >= 2 && saw_policy && saw_waterfall, "hooks={completed_hooks} policy={saw_policy} waterfall={saw_waterfall}");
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
			"SAW_HANDLE = false; C:on_local('jobs/internal-changed', function(e) SAW_HANDLE = type(e.job.handle.wait) == 'function' end)",
		)
		.await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let failure = h.kernel.add_reliable_tap(
            tx,
            65536,
            65536,
			std::sync::Arc::new(|event| matches!(event, "jobs/changed" | "jobs/internal-changed").then_some(true)),
        );
        exec(&h, r#"JOBS:start(nil, {cmd = "true", kind = "test"})"#).await;
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let event = rx.recv().await.unwrap().event;
        assert_eq!(event.name, "jobs/changed");
        assert_eq!(event.payload["job"]["kind"], "test");
        assert!(event.payload["job"].get("handle").is_none());
		assert!(rx.try_recv().is_err(), "process-local job event leaked to a frontend tap");
		assert!(eval::<bool>(&h, "return SAW_HANDLE").await);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn non_json_public_plugin_extension_fails_its_subscription() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut failure = h.kernel.add_reliable_tap(
            tx,
            65536,
            65536,
            std::sync::Arc::new(|name| (name == "myplugin/event").then_some(true)),
        );
        exec(&h, r#"C:emit("myplugin/event", { extra = { answer = 42 }, kept = "value" })"#).await;
        let good = rx.recv().await.unwrap().event;
        assert_eq!(good.payload["extra"]["answer"], 42);
        assert_eq!(good.payload["kept"], "value");
        exec(&h, r#"C:emit("myplugin/event", { extra = function() end, kept = "value" })"#).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), failure.changed()).await.unwrap().unwrap();
        assert!(failure.borrow().as_deref().unwrap().contains("conversion"));
        assert!(rx.recv().await.is_none());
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
			C:on_local("llm/model-changed", function(e)
              if e.model.provider == "map-probe" then
                SAW_MAPPING = type(e.model.params.custom.wire.responses) == "function"
              end
            end)
            L:register_provider(C, { name = "map-probe", is_configured = function() return true end,
              models = { { id = "m", context_window = 100000, max_output = 4096,
                extra = "kept", params = { custom = { default = true,
                  wire = { responses = function() end, chat = { ["custom"] = "$value" } },
                  options = { { value = "one", wire = { responses = function() end, chat = { x = true } } } } } } } },
              stream = function() return {role = "assistant", stop_reason = "stop", content = {}} end })"#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let failure = h.kernel.add_reliable_tap(
            tx,
            65536,
            65536,
            std::sync::Arc::new(|name| matches!(name, "model/changed" | "llm/model-changed").then_some(true)),
        );
        exec(&h, r#"L:set_model(nil, "map-probe/m", {save = false})"#).await;
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let event = rx.recv().await.unwrap().event;
        mare_protocol::events::validate_builtin(&event.name, &event.payload).unwrap();
        assert_eq!(event.payload["ref"], "map-probe/m");
        assert_eq!(event.payload["provider"], "map-probe");
        assert_eq!(event.payload["id"], "m");
        assert!(event.payload.get("model").is_none());
        assert!(rx.try_recv().is_err(), "process-local model event leaked to a frontend tap");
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
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        h.kernel.add_tap(tx);
        let result = h.prompt("go", json!({"messages": 42})).await.unwrap();
        assert!(result["error"].is_string(), "{result}");
        let mut end = None;
        while let Ok(ev) = rx.try_recv() {
            if ev.name == "agent/end" {
                end = Some(ev.payload);
            }
        }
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
        exec(
            &h,
            r#"
            KEEP_IMG_DATA_SECRET = mare.projection.register("IMG_SECRET_DATA_99")
            KEEP_IMG_MIME_SECRET = mare.projection.register("IMG_SECRET_MIME_99")
            "#,
        )
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        let failure = h.kernel.add_reliable_tap(
            tx,
            1 << 20,
            1 << 20,
            std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)),
        );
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
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let mut start = None;
        while let Ok(ev) = rx.try_recv() {
            if ev.event.name == "agent/start" {
                start = Some(ev.event.payload);
            }
        }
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
        exec(&h, r#"KEEP_FIELD_NAME_SECRET = mare.projection.register("turn_id")"#).await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
        let failure = h.kernel.add_reliable_tap(
            tx,
            1 << 20,
            1 << 20,
            std::sync::Arc::new(|e| mare_protocol::headless::is_public(e).then_some(true)),
        );
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert!(failure.borrow().is_none(), "{:?}", *failure.borrow());
        let (mut start, mut end) = (None, None);
        while let Ok(ev) = rx.try_recv() {
            if ev.event.name == "agent/start" {
                start = Some(ev.event.payload);
            } else if ev.event.name == "agent/end" {
                end = Some(ev.event.payload);
            }
        }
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
