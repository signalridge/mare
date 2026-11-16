//! Agent turns against aimock (TEST-KIT design v2): one scenario, one test per wire, each with
//! its own aimock process, fixtures and journal. Pairing and history are asserted on the
//! request objects mare serialized (`spy_requests`); the journal only says which fixture
//! answered and how often.

use super::*;
use crate::common::aimock::{self, Aimock, fx};

const ANSWER: &str = "The note says: hello from the note.";

async fn host(env: &mut TestEnv, mock: &Aimock, wire: &str, resume: bool) -> Arc<Host> {
    for (k, v) in [
        ("OPENAI_API_KEY", "test-openai"),
        ("ANTHROPIC_API_KEY", "test-anthropic"),
        ("DEEPSEEK_API_KEY", "test-deepseek"),
        ("GEMINI_API_KEY", "test-google"),
    ] {
        env.set_var(k, v);
    }
    let b = env.host().config(mock.host_config(wire));
    let h = if resume { b.resume() } else { b }.build().await;
    expose(&h);
    aimock::spy_requests(&h).await;
    h
}

/// SPEC §8.1 at the agent level (provider #2 / agent-loop #5 in review/test-corpus; Codex
/// core/tests/suite/stream_no_completed.rs, dsh cancel.spec.ts:748): the model reads a file, the
/// request carrying the tool result has its answer stream cut, the retry resends the same
/// history (the tool result exactly once, nothing of the cut answer), the turn ends with the
/// answer once in the session, and `--continue` sends the whole tool round back.
async fn tool_round_with_a_cut_answer_is_retried_saved_and_resumed(wire: &str) {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::write(env.cwd.join("note.txt"), "hello from the note\n").unwrap();
        let mock = Aimock::start();
        // Gemini function results carry no call id, so the answer turns match on "has a tool
        // result" (turn-scoped) and its occurrence, not on `toolCallId`
        mock.fixtures(json!([
            fx::tool_call(
                json!({ "userMessage": "what does note.txt say?", "hasToolResult": false }),
                "call_r1",
                "read",
                json!({ "path": "note.txt" })
            ),
            fx::cut(fx::text(json!({ "hasToolResult": true, "sequenceIndex": 0 }), ANSWER), 3),
            fx::text(json!({ "hasToolResult": true, "sequenceIndex": 1 }), ANSWER),
            fx::text(json!({ "userMessage": "and now?" }), "Still hello."),
        ]))
        .await;

        let h = host(&mut env, &mock, wire, false).await;
        exec(&h, r#"RETRIES = 0; C:on("llm/retry", function() RETRIES = RETRIES + 1 end)"#).await;
        let res = h.prompt("what does note.txt say?", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{wire}: {res}");
        assert_eq!(res["text"], ANSWER, "{wire}: {res}");
        assert_eq!(eval::<i64>(&h, "return RETRIES").await, 1, "{wire}: the cut answer is retried once");
        let sent = aimock::spied_requests(&h).await;
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;

        assert_eq!(sent.len(), 3, "{wire}: tool call, cut answer, retried answer");
        for r in &sent {
            aimock::assert_tool_pairs(wire, &r["json"], &[]);
        }
        pretty_assertions::assert_eq!(sent[1]["json"], sent[2]["json"], "{wire}: the retry changed the request");
        let body = sent[2]["json"].to_string();
        assert_eq!(
            body.matches("hello from the note").count(),
            1,
            "{wire}: the tool result once, no answer yet: {body}"
        );
        assert!(!body.contains("The note says"), "{wire}: part of the cut answer was sent back: {body}");

        let records = mare_store::read_entries(std::path::Path::new(&path)).unwrap();
        let answers: Vec<&Value> = records
            .iter()
            .filter(|r| r["type"] == "message" && r["message"]["role"] == "assistant")
            .flat_map(|r| r["message"]["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "text")
            .collect();
        assert_eq!(answers.len(), 1, "{wire}: {answers:?}");
        assert_eq!(answers[0]["text"], ANSWER, "{wire}");

        let h = host(&mut env, &mock, wire, true).await;
        let res = h.prompt("and now?", json!({})).await.unwrap();
        assert_eq!(res["text"], "Still hello.", "{wire}: {res}");
        let resumed = aimock::spied_requests(&h).await;
        h.shutdown().await;
        assert_eq!(resumed.len(), 1, "{wire}");
        aimock::assert_tool_pairs(wire, &resumed[0]["json"], &[]);
        let body = resumed[0]["json"].to_string();
        for part in ["what does note.txt say?", "hello from the note", ANSWER, "and now?"] {
            assert!(body.contains(part), "{wire}: the resumed request lacks {part:?}: {body}");
        }

        // mare's own count of the requests it sent (spy), checked against aimock's journal
        let journal = mock.finish(sent.len() + resumed.len()).await;
        assert_eq!(
            journal[1]["response"]["interrupted"], true,
            "{wire}: the second stream was not cut: {}",
            journal[1]
        );
    })
    .await
}

macro_rules! per_wire {
    ($scenario:ident: $($wire:ident),+) => {
        mod $scenario {
            $(
                #[tokio::test]
                async fn $wire() {
                    super::$scenario(stringify!($wire)).await
                }
            )+
        }
    };
}

per_wire!(tool_round_with_a_cut_answer_is_retried_saved_and_resumed: responses, anthropic, compat, gemini);

/// The pairing check itself catches what it claims to (an orphan result, a duplicated result, an
/// unanswered call, an empty id) and honours an explicit allowance.
#[test]
fn assert_tool_pairs_rejects_orphans_duplicates_and_empty_ids() {
    let fails = |wire: &str, body: Value, allow: &'static [&'static str]| {
        std::panic::catch_unwind(move || aimock::assert_tool_pairs(wire, &body, allow)).is_err()
    };
    let call = json!({ "type": "function_call", "call_id": "c1", "name": "read", "arguments": "{}" });
    let out = |id: &str| json!({ "type": "function_call_output", "call_id": id, "output": "x" });
    assert!(!fails("responses", json!({ "input": [call, out("c1")] }), &[]));
    assert!(fails("responses", json!({ "input": [out("c9")] }), &[]), "orphan result");
    assert!(fails("responses", json!({ "input": [call, out("c1"), out("c1")] }), &[]), "duplicate result");
    assert!(fails("responses", json!({ "input": [call] }), &[]), "unanswered call");
    assert!(!fails("responses", json!({ "input": [call] }), &["c1"]), "allowed on purpose");
    assert!(fails("responses", json!({ "input": [out("")] }), &[]), "empty id");
    let use_ =
        json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "read", "input": {} }] });
    let res = json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "x" }] });
    assert!(!fails("anthropic", json!({ "messages": [use_.clone(), res.clone()] }), &[]));
    assert!(fails("anthropic", json!({ "messages": [res] }), &[]), "anthropic orphan");
    let asst = json!({ "role": "assistant", "tool_calls": [{ "id": "k1", "type": "function", "function": { "name": "read" } }] });
    let tool = json!({ "role": "tool", "tool_call_id": "k1", "content": "x" });
    assert!(!fails("compat", json!({ "messages": [asst.clone(), tool.clone()] }), &[]));
    assert!(fails("compat", json!({ "messages": [asst, tool.clone(), tool] }), &[]), "compat duplicate");
    let fc = json!({ "role": "model", "parts": [{ "functionCall": { "name": "read", "args": {} } }] });
    let fr = json!({ "role": "user", "parts": [{ "functionResponse": { "name": "read", "response": {} } }] });
    assert!(!fails("gemini", json!({ "contents": [fc.clone(), fr] }), &[]));
    assert!(fails("gemini", json!({ "contents": [fc] }), &[]), "gemini unanswered");
}

/// `host_config` points every built-in provider at aimock, but a model whose provider is left
/// at its real address must be refused by the offline test guard before any connection, not
/// reach the network (design v2 §3.1 counter-example).
#[tokio::test]
async fn a_provider_left_at_its_real_address_is_refused_before_dialing() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("ANTHROPIC_API_KEY", "test-anthropic");
        let mock = Aimock::start();
        let mut cfg = mock.host_config("anthropic");
        cfg["plugins"]["provider-anthropic"] = json!({});
        let h = env.host().config(cfg).build().await;
        let res = h.prompt("hi", json!({})).await.unwrap();
        h.shutdown().await;
        let err = res["error"].as_str().unwrap_or_default();
        assert!(err.contains("offline test guard"), "expected the offline guard to refuse api.anthropic.com: {res}");
        mock.finish(0).await;
    })
    .await
}
