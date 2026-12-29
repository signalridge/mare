//! Incremental requests on the reused OpenAI Responses WebSocket: a request that only appends to
//! the previous request's input plus that response's output carries `previous_response_id` and
//! just the new items; anything else, a request after a response that did not complete, and any
//! endpoint or host other than the built-in provider at OpenAI's own host unless it sets
//! `incremental = true`, sends the full input. The scripted server is not OpenAI's host, so the
//! built-in provider opts in with `providers.openai.incremental = true` here.
//! Ported from Codex `core/tests/suite/client_websockets.rs`:
//! `responses_websocket_v2_incremental_requests_are_reused_across_turns` (1544),
//! `responses_websocket_uses_previous_response_id_when_prefix_after_completed` (2457),
//! `responses_websocket_creates_on_non_prefix` (2496-2511, "rewritten" and "rewritten server output"),
//! `responses_websocket_v2_creates_without_previous_response_id_when_non_input_fields_change` (2628),
//! `responses_websocket_v2_after_error_uses_full_create_without_previous_response_id` (2685).

use super::*;
use crate::common::scripted::{Finish, Part, Wire, render};

/// What the scripted server answers to the n-th `response.create` frame (counted across
/// connections).
enum WsStep {
    /// the Responses events of these parts, the response id rewritten to `resp_{n+1}`
    Reply(Vec<Part>),
    /// one error frame; the server keeps the socket open
    Error(Value),
}

/// Every `response.create` frame: (connection index, frame JSON).
type Seen = Arc<std::sync::Mutex<Vec<(usize, Value)>>>;

async fn ws_script(steps: Vec<WsStep>) -> (u16, Seen) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Seen = Arc::default();
    let steps = Arc::new(steps);
    let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s2 = seen.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (seen, steps) = (s2.clone(), steps.clone());
            let conn = conns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else { return };
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(t) = msg else { continue };
                    let n = {
                        let mut g = seen.lock().unwrap();
                        g.push((conn, serde_json::from_str(t.as_str()).unwrap()));
                        g.len() - 1
                    };
                    let frames: Vec<String> = match steps.get(n) {
                        Some(WsStep::Reply(parts)) => render(Wire::Responses, parts)
                            .iter()
                            .filter_map(|ev| ev.lines().find_map(|l| l.strip_prefix("data: ")))
                            .map(|d| d.replace("\"resp_1\"", &format!("\"resp_{}\"", n + 1)))
                            .collect(),
                        Some(WsStep::Error(v)) => vec![v.to_string()],
                        None => panic!("unscripted response.create #{n}"),
                    };
                    for f in frames {
                        if ws.send(Message::Text(f.into())).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (port, seen)
}

async fn ws_host(env: &mut TestEnv, port: u16) -> Arc<Host> {
    ws_host_with(env, port, |_| {}).await
}

/// `ws_host` with `tweak` applied to its config first.
async fn ws_host_with(env: &mut TestEnv, port: u16, tweak: impl FnOnce(&mut Value)) -> Arc<Host> {
    env.set_var("OPENAI_API_KEY", "test-openai");
    let base = format!("http://127.0.0.1:{port}/v1");
    let mut config = json!({
            "model": "openai/gpt-6.1-terra",
            "providers": { "openai": { "incremental": true }, "gw": {
                "wire": "openai-responses", "base_url": base, "api_key": "test-gw", "transport": "websocket",
                "list_models": false, "models": [{ "model_id": "gw-model", "context_window": 128000, "max_output": 8192 }],
            } },
            "plugins": {
                "provider-openai": { "base_url": base, "transport": "websocket" },
                "llm": { "retry_base_ms": 1 },
            },
    });
    tweak(&mut config);
    let h = env.host().config(config).build().await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    h
}

/// Lua: `CALL(model, messages)` streams one request on session `ws-cont` and appends the
/// returned assistant message to `messages`; `U(text)` is a user message.
const CALL: &str = r#"
function U(text) return { role = "user", content = { { type = "text", text = text } } } end
function CALL(model, msgs)
  local res = LLM:stream({ model = assert(LLM:resolve(model)), system = "S", session_id = "ws-cont",
    purpose = "agent", messages = msgs }, function() end)
  assert(res.stop_reason ~= "error", tostring(res.error and (res.error.message or res.error)))
  msgs[#msgs + 1] = res
  return res
end
"#;

fn frames(seen: &Seen) -> Vec<(usize, Value)> {
    seen.lock().unwrap().clone()
}

fn user_item(text: &str) -> Value {
    json!({ "role": "user", "content": [{ "type": "input_text", "text": text }] })
}

/// The agent's tool loop and its next turn on one connection: the tool-result request continues
/// the tool-call response with only the tool output, the next turn continues the answer with only
/// the new user message, and everything else of the frame is re-sent unchanged. This is the
/// parser → history → re-send round trip for reasoning, message and function_call items.
#[tokio::test]
async fn agent_tool_loop_and_next_turn_send_only_new_items() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::write(env.cwd.join("note.txt"), "hello from the note\n").unwrap();
        let (port, seen) = ws_script(vec![
            WsStep::Reply(vec![
                Part::Reasoning { text: "Need the note.".into(), signature: Some("enc-sig-1".into()) },
                Part::ToolCall { id: "call_1".into(), name: "read".into(), args: json!({ "path": "note.txt" }) },
            ]),
            WsStep::Reply(vec![Part::Text("The note says hello.".into())]),
            WsStep::Reply(vec![Part::Text("You are welcome.".into())]),
        ])
        .await;
        let h = ws_host(&mut env, port).await;
        let r1 = h.prompt("read note.txt", json!({})).await.unwrap();
        assert!(r1["error"].is_null(), "{r1}");
        let r2 = h.prompt("thanks", json!({})).await.unwrap();
        assert!(r2["error"].is_null(), "{r2}");

        let f = frames(&seen);
        assert_eq!(f.len(), 3, "{f:#?}");
        assert!(f.iter().all(|(c, _)| *c == 0), "one connection: {f:#?}");
        let (a, b, c) = (&f[0].1, &f[1].1, &f[2].1);
        assert!(a.get("previous_response_id").is_none(), "{a}");

        assert_eq!(b["previous_response_id"], "resp_1", "{b}");
        let b_in = b["input"].as_array().unwrap();
        assert_eq!(b_in.len(), 1, "only the tool output: {b}");
        assert_eq!((&b_in[0]["type"], &b_in[0]["call_id"]), (&json!("function_call_output"), &json!("call_1")));
        assert!(b_in[0]["output"].as_str().unwrap().contains("hello from the note"), "{b}");

        assert_eq!(c["previous_response_id"], "resp_2", "{c}");
        assert_eq!(c["input"], json!([user_item("thanks")]), "only the new user message: {c}");
        for k in ["model", "instructions", "tools", "include", "store"] {
            assert_eq!(a[k], b[k], "{k}");
            assert_eq!(a[k], c[k], "{k}");
        }
        h.shutdown().await;
    })
    .await
}

/// Only a pure append continues: an edited earlier message or an edited reply must go out in
/// full (a delta would leave the server answering from the unedited history), a full request
/// re-arms the next append, and a changed non-input field (the model) goes out in full again.
#[tokio::test]
async fn non_append_changes_send_full_input() {
    local(async {
        let mut env = TestEnv::new().await;
        let (port, seen) =
            ws_script(vec![reply("a1"), reply("b1"), reply("c1"), reply("d1"), reply("e1"), reply("f1")]).await;
        let h = ws_host(&mut env, port).await;
        exec(&h, CALL).await;
        exec(
            &h,
            r#"
            local m = { U("one") }
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("two")
            CALL("openai/gpt-6.1-terra", m)
            m[1] = U("one, edited")
            m[#m + 1] = U("three")
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("four")
            CALL("openai/gpt-6.1-terra", m)
            for _, b in ipairs(m[#m].content) do
              if b.type == "text" then b.text = "d1, edited" end
            end
            m[#m + 1] = U("five")
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("six")
            CALL("openai/gpt-6.2-sol", m)
            "#,
        )
        .await;
        let f = frames(&seen);
        assert_eq!(f.len(), 6, "{f:#?}");
        assert!(f.iter().all(|(c, _)| *c == 0), "one connection: {f:#?}");
        let prev: Vec<&Value> = f.iter().map(|(_, v)| &v["previous_response_id"]).collect();
        let none = &Value::Null;
        assert_eq!(prev, [none, &json!("resp_1"), none, &json!("resp_3"), none, none], "{f:#?}");
        assert_eq!(f[1].1["input"], json!([user_item("two")]));
        assert_eq!(f[3].1["input"], json!([user_item("four")]));
        let full_len = |i: usize| f[i].1["input"].as_array().unwrap().len();
        assert_eq!((full_len(0), full_len(2), full_len(4), full_len(5)), (1, 5, 9, 11), "full inputs: {f:#?}");
        assert_eq!(f[2].1["input"][0], user_item("one, edited"));
        assert_eq!(f[4].1["input"][7]["content"][0]["text"], "d1, edited");
        h.shutdown().await;
    })
    .await
}

/// `/fast` between two requests changes a non-input field: the next frame carries the tier and the
/// full input, and the one after it continues again at that tier (Codex 2628, above).
#[tokio::test]
async fn a_speed_change_sends_the_tier_with_the_full_input() {
    local(async {
        let mut env = TestEnv::new().await;
        let (port, seen) = ws_script(vec![reply("a1"), reply("b1"), reply("c1")]).await;
        let tiers = json!([{ "id": "priority", "name": "Fast" }]);
        let h = ws_host_with(&mut env, port, |c| {
            c["models"] = json!({ "openai/gpt-6.1-terra": { "service_tiers": tiers } });
        })
        .await;
        expose(&h);
        exec(&h, CALL).await;
        exec(
            &h,
            r#"
            local m = { U("one") }
            CALL("openai/gpt-6.1-terra", m)
            C.cordis:get("commands"):run("/fast on")
            m[#m + 1] = U("two")
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("three")
            CALL("openai/gpt-6.1-terra", m)
            "#,
        )
        .await;
        let f = frames(&seen);
        let sent: Vec<(&Value, &Value)> =
            f.iter().map(|(_, v)| (&v["service_tier"], &v["previous_response_id"])).collect();
        let (none, fast) = (&Value::Null, &json!("priority"));
        assert_eq!(sent, [(none, none), (fast, none), (fast, &json!("resp_2"))], "{f:#?}");
        assert_eq!(f[1].1["input"].as_array().unwrap().len(), 3, "the full input: {f:#?}");
        h.shutdown().await;
    })
    .await
}

/// A response that ends `response.incomplete` on the kept connection arms nothing, and the
/// request it ended consumed the earlier one: the next request goes out in full rather than
/// continuing either response.
#[tokio::test]
async fn request_after_incomplete_response_sends_full_input() {
    local(async {
        let mut env = TestEnv::new().await;
        let truncated = WsStep::Reply(vec![Part::Text("b1".into()), Part::Finish(Finish::Length)]);
        let (port, seen) = ws_script(vec![reply("a1"), truncated, reply("c1")]).await;
        let h = ws_host(&mut env, port).await;
        exec(&h, CALL).await;
        exec(
            &h,
            r#"
            local m = { U("one") }
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("two")
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("three")
            CALL("openai/gpt-6.1-terra", m)
            "#,
        )
        .await;
        let f = frames(&seen);
        assert_eq!(f.len(), 3, "{f:#?}");
        let shape: Vec<(usize, &Value, usize)> =
            f.iter().map(|(c, v)| (*c, &v["previous_response_id"], v["input"].as_array().unwrap().len())).collect();
        assert_eq!(shape, [(0, &Value::Null, 1), (0, &json!("resp_1"), 1), (0, &Value::Null, 5)], "{f:#?}");
        h.shutdown().await;
    })
    .await
}

/// The server lost the referenced response: the request is retried once, in full, on a new
/// connection (no loop), and the next append continues from that connection's response.
#[tokio::test]
async fn previous_response_not_found_resends_full_input_once() {
    local(async {
        let mut env = TestEnv::new().await;
        let not_found = json!({ "type": "error", "status": 400, "error": {
            "type": "invalid_request_error", "code": "previous_response_not_found",
            "message": "Previous response with id 'resp_1' not found." } });
        let (port, seen) = ws_script(vec![reply("a1"), WsStep::Error(not_found), reply("b1"), reply("c1")]).await;
        let h = ws_host(&mut env, port).await;
        exec(&h, CALL).await;
        exec(
            &h,
            r#"
            local m = { U("one") }
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("two")
            CALL("openai/gpt-6.1-terra", m)
            m[#m + 1] = U("three")
            CALL("openai/gpt-6.1-terra", m)
            "#,
        )
        .await;
        let f = frames(&seen);
        assert_eq!(f.len(), 4, "{f:#?}");
        let shape: Vec<(usize, &Value, usize)> =
            f.iter().map(|(c, v)| (*c, &v["previous_response_id"], v["input"].as_array().unwrap().len())).collect();
        assert_eq!(
            shape,
            [(0, &Value::Null, 1), (0, &json!("resp_1"), 1), (1, &Value::Null, 3), (1, &json!("resp_3"), 1)],
            "{f:#?}"
        );
        assert_eq!(f[3].1["input"], json!([user_item("three")]));
        h.shutdown().await;
    })
    .await
}

fn reply(t: &str) -> WsStep {
    WsStep::Reply(vec![Part::Text(t.into())])
}

/// Without an `incremental` field, neither another Responses endpoint nor the built-in provider
/// at a base URL that is not OpenAI's host continues: a gateway that ignored
/// `previous_response_id` would answer without the history instead of failing.
#[tokio::test]
async fn non_openai_hosts_never_continue_by_default() {
    local(async {
        let mut env = TestEnv::new().await;
        let (port, seen) = ws_script(vec![reply("a1"), reply("b1"), reply("c1"), reply("d1")]).await;
        let h = ws_host_with(&mut env, port, |c| {
            c["providers"].as_object_mut().unwrap().remove("openai");
        })
        .await;
        exec(&h, CALL).await;
        exec(
            &h,
            r#"
            for _, model in ipairs({ "gw/gw-model", "openai/gpt-6.1-terra" }) do
              local m = { U("one") }
              CALL(model, m)
              m[#m + 1] = U("two")
              CALL(model, m)
            end
            "#,
        )
        .await;
        let f = frames(&seen);
        assert_eq!(f.len(), 4, "{f:#?}");
        assert!(f.iter().all(|(_, v)| v.get("previous_response_id").is_none()), "{f:#?}");
        let lens: Vec<usize> = f.iter().map(|(_, v)| v["input"].as_array().unwrap().len()).collect();
        assert_eq!(lens, [1, 3, 1, 3], "{f:#?}");
        h.shutdown().await;
    })
    .await
}
