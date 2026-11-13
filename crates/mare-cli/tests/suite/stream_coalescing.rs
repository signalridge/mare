//! Actual agent sink ordering with a controlled clock and custom provider.

use crate::common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn stream_coalescing_keeps_event_order_and_event_driven_timing() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            CLOCK, EVENTS = 100, {}
            mare.task.clock = function() return CLOCK end
            C:on("agent/stream", function(e)
                EVENTS[#EVENTS + 1] = {type=e.type, id=e.id, delta=e.delta}
            end)
            L:register_provider(C, { name = "p1-order", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function(req, sink)
                    CLOCK=100; sink({type="text_delta", delta="a"})
                    CLOCK=101; sink({type="text_delta", delta="b"})
                    CLOCK=102; sink({type="text_delta", delta="c"})
                    CLOCK=103; sink({type="tool_call_start", id="1", name="example"})
                    CLOCK=104; sink({type="tool_call_delta", id="1", delta="x"})
                    CLOCK=105; sink({type="tool_call_delta", id="2", delta="y"})
                    CLOCK=106; sink({type="other"})
                    CLOCK=107; sink({type="text_delta", delta="z"})
                    return { role="assistant", stop_reason="stop", content={{type="text", text="done"}} }
                end })
            L:set_model(nil, "p1-order/m", {save=false})
        "#,
        )
        .await;
        let response = h.prompt("check", json!({})).await.unwrap();
        assert!(response["error"].is_null(), "{response}");
        let events: Value = serde_json::from_str(&eval::<String>(&h, "return mare.json.encode(EVENTS)").await).unwrap();
        assert_eq!(
            events,
            json!([
                {"type":"text_delta", "delta":"a"},
                {"type":"text_delta", "delta":"bc"},
                {"type":"tool_call_start", "id":"1"},
                {"type":"tool_call_delta", "id":"1", "delta":"x"},
                {"type":"tool_call_delta", "id":"2", "delta":"y"},
                {"type":"other"},
                {"type":"text_delta", "delta":"z"}
            ])
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn stream_coalescing_preserves_reentrant_listener_and_unusual_lua_ids() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            CLOCK, EVENTS, REENTERED = 100, {}, false
            mare.task.clock = function() return CLOCK end
            C:on("agent/stream", function(e)
                EVENTS[#EVENTS + 1] = {type=e.type, id=type(e.id)=="table" and "table" or e.id, delta=e.delta}
                if e.type == "text_delta" and e.delta == "b" and not REENTERED then
                    REENTERED = true
                    P1_SINK({type="thinking_delta", id="nested", delta="N"})
                end
            end)
            L:register_provider(C, { name = "p1-reenter", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function(req, sink)
                    P1_SINK = sink
                    CLOCK=100; sink({type="text_delta", delta="a"})
                    CLOCK=101; sink({type="text_delta", delta="b"})
                    CLOCK=102; sink({type="tool_call_delta", id="outer", delta="x"})
                    CLOCK=103; sink({type="other"})
                    local mt = {__eq = function() return true end}
                    CLOCK=104; sink({type="tool_call_delta", id=setmetatable({}, mt), delta="p"})
                    CLOCK=105; sink({type="tool_call_delta", id=setmetatable({}, mt), delta="q"})
                    return { role="assistant", stop_reason="stop", content={{type="text", text="done"}} }
                end })
            L:set_model(nil, "p1-reenter/m", {save=false})
        "#,
        )
        .await;
        let response = h.prompt("check", json!({})).await.unwrap();
        assert!(response["error"].is_null(), "{response}");
        let events: Value = serde_json::from_str(&eval::<String>(&h, "return mare.json.encode(EVENTS)").await).unwrap();
        assert_eq!(
            events,
            json!([
                {"type":"text_delta", "delta":"a"},
                {"type":"text_delta", "delta":"b"},
                {"type":"thinking_delta", "id":"nested", "delta":"Nx"},
                {"type":"other"},
                {"type":"tool_call_delta", "id":"table", "delta":"pq"}
            ])
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reentrant_unusual_id_switches_to_legacy_during_key_change_flush() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            CLOCK, EVENTS, REENTERED = 100, {}, false
            mare.task.clock = function() return CLOCK end
            C:on("agent/stream", function(e)
                EVENTS[#EVENTS + 1] = {type=e.type, id=type(e.id)=="table" and "table" or e.id, delta=e.delta}
                if e.type == "text_delta" and e.delta == "b" and not REENTERED then
                    REENTERED = true
                    P1_SINK({type="thinking_delta", id={}, delta="N"})
                end
            end)
            L:register_provider(C, { name = "p1-cross", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function(req, sink)
                    P1_SINK = sink
                    CLOCK=100; sink({type="text_delta", delta="a"})
                    CLOCK=101; sink({type="text_delta", delta="b"})
                    CLOCK=102; sink({type="tool_call_delta", id="outer", delta="x"})
                    CLOCK=103; sink({type="other"})
                    return { role="assistant", stop_reason="stop", content={{type="text", text="done"}} }
                end })
            L:set_model(nil, "p1-cross/m", {save=false})
        "#,
        )
        .await;
        let response = h.prompt("check", json!({})).await.unwrap();
        assert!(response["error"].is_null(), "{response}");
        let events: Value = serde_json::from_str(&eval::<String>(&h, "return mare.json.encode(EVENTS)").await).unwrap();
        assert_eq!(
            events,
            json!([
                {"type":"text_delta", "delta":"a"},
                {"type":"text_delta", "delta":"b"},
                {"type":"thinking_delta", "id":"table", "delta":"Nx"},
                {"type":"other"}
            ])
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn stream_listener_mutation_is_read_after_key_change_flush() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        exec(
            &h,
            r#"
            CLOCK, EVENTS = 0, {}
            mare.task.clock = function() return CLOCK end
            local concat = setmetatable({}, {__concat=function(a, b) return a .. "metamethod" end})
            local cases = {
              {id="new", value="changed"},
              {id=42, value=17},
              {id={}, value=concat},
              {id="nil", value=nil},
              {id="false", value=false},
              {id=42, value="changed", nested=true},
              {value="changed", nested=true, proxy=true},
              {id="changed-id", value="changed", initial_id={}},
            }
            local active, target, feed
            C:on("agent/stream", function(e)
              EVENTS[#EVENTS + 1] = {type=e.type, id=type(e.id)=="table" and "table" or e.id, delta=e.delta}
              if e.type == "text_delta" and e.delta == "b" then
                target.id, target.delta = active.id, active.value
                if active.proxy then
                  target.id, target.delta = nil, nil
                  setmetatable(target, {__index=function(_, key)
                    if key == "id" then error("must not read id while reentrant pending exists") end
                    if key == "delta" then return "changed" end
                  end})
                end
                if active.nested then feed({type="thinking_delta", id="nested", delta="N"}) end
              end
            end)
            L:register_provider(C, { name="p1-mutate", is_configured=function() return true end,
              models={{id="m", context_window=100000, max_output=4096}},
              stream=function(req, sink)
                feed = sink
                for i, case in ipairs(cases) do
                  active = case
                  CLOCK=i*100; sink({type="text_delta", delta="a"})
                  CLOCK=i*100+1; sink({type="text_delta", delta="b"})
                  target={type="tool_call_delta", id=case.initial_id or "old", delta="original"}
                  CLOCK=i*100+2; sink(target)
                  CLOCK=i*100+3; sink({type="other"})
                end
                return {role="assistant", stop_reason="stop", content={{type="text", text="done"}}}
              end })
            L:set_model(nil, "p1-mutate/m", {save=false})
        "#,
        )
        .await;
        let response = h.prompt("check", json!({})).await.unwrap();
        assert!(response["error"].is_null(), "{response}");
        let events: Value = serde_json::from_str(&eval::<String>(&h, "return mare.json.encode(EVENTS)").await).unwrap();
        let mut expected = Vec::new();
        for (typ, id, delta) in [
            ("tool_call_delta", json!("new"), "changed"),
            ("tool_call_delta", json!(42), "17"),
            ("tool_call_delta", json!("table"), "metamethod"),
            ("tool_call_delta", json!("nil"), ""),
            ("tool_call_delta", json!("false"), ""),
            ("thinking_delta", json!("nested"), "Nchanged"),
            ("thinking_delta", json!("nested"), "Nchanged"),
            ("tool_call_delta", json!("changed-id"), "changed"),
        ] {
            expected.extend([
                json!({"type":"text_delta", "delta":"a"}),
                json!({"type":"text_delta", "delta":"b"}),
                json!({"type":typ, "id":id, "delta":delta}),
                json!({"type":"other"}),
            ]);
        }
        assert_eq!(events, json!(expected));
        h.shutdown().await;
    })
    .await
}
