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
            C:inject('llm'):register_provider({ name = "p1-order", is_configured = function() return true end,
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
            L:set_model("p1-order/m", {save=false})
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
async fn stream_coalescing_preserves_reentrant_listener_and_string_ids() {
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
            C:inject('llm'):register_provider({ name = "p1-reenter", is_configured = function() return true end,
                models = { { id = "m", context_window = 100000, max_output = 4096 } },
                stream = function(req, sink)
                    P1_SINK = sink
                    CLOCK=100; sink({type="text_delta", delta="a"})
                    CLOCK=101; sink({type="text_delta", delta="b"})
                    CLOCK=102; sink({type="tool_call_delta", id="outer", delta="x"})
                    CLOCK=103; sink({type="other"})
                    return { role="assistant", stop_reason="stop", content={{type="text", text="done"}} }
                end })
            L:set_model("p1-reenter/m", {save=false})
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
            -- Every provider event and listener mutation stays within the stream contract.
            local cases = {
              {id="new", value="changed"},
              {value="changed"},
              {id="new", value="changed", nested=true},
              {value="changed", nested=true},
            }
            local active, target, feed
            C:on("agent/stream", function(e)
              EVENTS[#EVENTS + 1] = {type=e.type, id=e.id, delta=e.delta}
              if e.type == "text_delta" and e.delta == "b" then
                target.id, target.delta = active.id, active.value
                if active.nested then feed({type="thinking_delta", id="nested", delta="N"}) end
              end
            end)
            C:inject('llm'):register_provider({ name="p1-mutate", is_configured=function() return true end,
              models={{id="m", context_window=100000, max_output=4096}},
              stream=function(req, sink)
                feed = sink
                for i, case in ipairs(cases) do
                  active = case
                  CLOCK=i*100; sink({type="text_delta", delta="a"})
                  CLOCK=i*100+1; sink({type="text_delta", delta="b"})
                  target={type="tool_call_delta", id="old", delta="original"}
                  CLOCK=i*100+2; sink(target)
                  CLOCK=i*100+3; sink({type="other"})
                end
                return {role="assistant", stop_reason="stop", content={{type="text", text="done"}}}
              end })
            L:set_model("p1-mutate/m", {save=false})
        "#,
        )
        .await;
        let response = h.prompt("check", json!({})).await.unwrap();
        assert!(response["error"].is_null(), "{response}");
        let events: Value = serde_json::from_str(&eval::<String>(&h, "return mare.json.encode(EVENTS)").await).unwrap();
        let mut expected = Vec::new();
        for (typ, id, delta) in [
            ("tool_call_delta", Some("new"), "changed"),
            ("tool_call_delta", None, "changed"),
            ("thinking_delta", Some("nested"), "Nchanged"),
            ("thinking_delta", Some("nested"), "Nchanged"),
        ] {
            expected.extend([
                json!({"type":"text_delta", "delta":"a"}),
                json!({"type":"text_delta", "delta":"b"}),
                {
                    let mut event = json!({"type":typ, "delta":delta});
                    if let Some(id) = id {
                        event["id"] = json!(id);
                    }
                    event
                },
                json!({"type":"other"}),
            ]);
        }
        assert_eq!(events, json!(expected));
        h.shutdown().await;
    })
    .await
}
