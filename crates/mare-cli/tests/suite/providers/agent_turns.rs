//! Agent turns against aimock (TEST-KIT design v2.1): one scenario, one test per wire, each with
//! its own aimock process, fixtures and journal. History, pairing and wire shape are asserted on
//! the request objects mare serialized (`Spy`); the journal says which fixture answered and how
//! often, and `finish` reconciles it with mare's own count. The helper's own guarantees have
//! counter-cases at the end of the file.

use super::*;
use crate::common::aimock::{self, Aimock, Spy, fx};

const ANSWER: &str = "The note says: hello from the note.";

async fn host(env: &mut TestEnv, mock: &Aimock, wire: &str, resume: bool) -> (Arc<Host>, Spy) {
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
    let spy = aimock::spy_requests(&h).await;
    (h, spy)
}

/// SPEC §8.1 at the agent level (provider #2 / agent-loop #5 in review/test-corpus; Codex
/// core/tests/suite/stream_no_completed.rs, dsh cancel.spec.ts:748): the model reads a file, the
/// request carrying the tool result has its answer stream cut, the retry resends the same
/// history (the tool round exactly once, nothing of the cut answer), the turn ends with the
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

        let (h, spy) = host(&mut env, &mock, wire, false).await;
        exec(&h, r#"RETRIES = 0; C:on("llm/retry", function() RETRIES = RETRIES + 1 end)"#).await;
        let res = h.prompt("what does note.txt say?", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{wire}: {res}");
        assert_eq!(res["text"], ANSWER, "{wire}: {res}");
        assert_eq!(eval::<i64>(&h, "return RETRIES").await, 1, "{wire}: the cut answer is retried once");
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let sent = spy.requests();

        assert_eq!(sent.len(), 3, "{wire}: tool call, cut answer, retried answer");
        for r in &sent {
            aimock::assert_wire(wire, r);
            aimock::assert_tool_pairs(wire, &r["json"], &[]);
        }
        pretty_assertions::assert_eq!(sent[1]["json"], sent[2]["json"], "{wire}: the retry changed the request");
        let rounds = aimock::tool_round(wire, &sent[2]["json"]);
        assert_eq!(rounds.len(), 1, "{wire}: {rounds:?}");
        assert_eq!((rounds[0].0.as_str(), &rounds[0].1["path"]), ("read", &json!("note.txt")), "{wire}");
        assert!(rounds[0].2.contains("hello from the note"), "{wire}: {rounds:?}");
        assert!(!sent[2]["json"].to_string().contains("The note says"), "{wire}: part of the cut answer was sent back");

        let records = mare_store::read_entries(std::path::Path::new(&path)).unwrap();
        let answers: Vec<&Value> = records
            .iter()
            .filter(|r| r["type"] == "message" && r["message"]["role"] == "assistant")
            .flat_map(|r| r["message"]["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "text")
            .collect();
        assert_eq!(answers.len(), 1, "{wire}: {answers:?}");
        assert_eq!(answers[0]["text"], ANSWER, "{wire}");

        let (h, resumed_spy) = host(&mut env, &mock, wire, true).await;
        let res = h.prompt("and now?", json!({})).await.unwrap();
        assert_eq!(res["text"], "Still hello.", "{wire}: {res}");
        h.shutdown().await;
        let resumed = resumed_spy.requests();
        assert_eq!(resumed.len(), 1, "{wire}");
        aimock::assert_wire(wire, &resumed[0]);
        aimock::assert_tool_pairs(wire, &resumed[0]["json"], &[]);
        // the whole round is back: the read call, its arguments and its result, exactly once
        let rounds = aimock::tool_round(wire, &resumed[0]["json"]);
        assert_eq!(rounds.len(), 1, "{wire}: the resumed request lost or repeated the tool round: {rounds:?}");
        assert_eq!((rounds[0].0.as_str(), &rounds[0].1["path"]), ("read", &json!("note.txt")), "{wire}");
        assert!(rounds[0].2.contains("hello from the note"), "{wire}: {rounds:?}");
        let body = resumed[0]["json"].to_string();
        for part in ["what does note.txt say?", ANSWER, "and now?"] {
            assert!(body.contains(part), "{wire}: the resumed request lacks {part:?}");
        }

        let journal = mock.finish(wire, sent.len() + resumed.len(), &[1, 1, 1, 1]).await;
        assert_eq!(
            journal[1]["response"]["interrupted"], true,
            "{wire}: the second stream was not cut: {}",
            journal[1]
        );
    })
    .await
}

/// `misbehavior` faults are live: an injected empty response is retried by mare (it is
/// transient, llm/stream.lua) and the second fixture answers. Without `--misbehavior` aimock
/// would serve the fixture's text and nothing would be retried.
async fn an_injected_empty_response_is_retried(wire: &str) {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = Aimock::start();
        mock.fixtures(json!([
            { "match": { "userMessage": "hi", "sequenceIndex": 0 }, "response": { "content": "unused" },
              "misbehavior": "empty-response" },
            fx::text(json!({ "userMessage": "hi", "sequenceIndex": 1 }), "hello"),
        ]))
        .await;
        let (h, spy) = host(&mut env, &mock, wire, false).await;
        let res = h.prompt("hi", json!({})).await.unwrap();
        assert_eq!(res["text"], "hello", "{wire}: {res}");
        h.shutdown().await;
        let sent = spy.requests();
        for req in &sent {
            aimock::assert_wire(wire, req);
        }
        mock.finish(wire, sent.len(), &[1, 1]).await;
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
per_wire!(an_injected_empty_response_is_retried: responses, anthropic);

// ---- the helper's own guarantees ------------------------------------------------------------

fn panics(f: impl FnOnce() + std::panic::UnwindSafe) -> bool {
    std::panic::catch_unwind(f).is_err()
}

/// Pairing rejects what it claims to: orphans, duplicates, results before their call, a new
/// model turn over unanswered calls, missing ids or names; `pending` only exempts open calls at
/// the end; Gemini's id-less calls pair by name and occurrence (two `read` rounds are fine).
#[test]
fn assert_tool_pairs_checks_order_counts_and_exceptions() {
    let fails = |wire: &'static str, body: Value, pending: &'static [&'static str]| {
        panics(move || aimock::assert_tool_pairs(wire, &body, pending))
    };
    let call = |id: &str| json!({ "type": "function_call", "call_id": id, "name": "read", "arguments": "{}" });
    let out = |id: &str| json!({ "type": "function_call_output", "call_id": id, "output": "x" });
    let asst = json!({ "type": "message", "role": "assistant", "content": [] });
    assert!(!fails("responses", json!({ "input": [call("c1"), out("c1")] }), &[]));
    assert!(!fails("responses", json!({ "input": [call("c1"), call("c2"), out("c2"), out("c1")] }), &[]), "parallel");
    assert!(fails("responses", json!({ "input": [out("c9")] }), &[]), "orphan");
    assert!(fails("responses", json!({ "input": [call("c1"), out("c1"), out("c1")] }), &[]), "duplicate");
    assert!(fails("responses", json!({ "input": [out("c1"), call("c1")] }), &[]), "result before call");
    assert!(fails("responses", json!({ "input": [call("c1")] }), &[]), "unanswered");
    assert!(!fails("responses", json!({ "input": [call("c1")] }), &["c1"]), "left open on purpose");
    assert!(fails("responses", json!({ "input": [call("c1"), out("c1"), out("c1")] }), &["c1"]), "pending ≠ duplicate");
    assert!(fails("responses", json!({ "input": [out("c1")] }), &["c1"]), "pending ≠ orphan");
    assert!(fails("responses", json!({ "input": [call("c1"), asst, out("c1")] }), &[]), "turn over an open call");
    assert!(fails("responses", json!({ "input": [call(""), out("")] }), &[]), "empty id");
    assert!(fails("responses", json!({ "input": [call("c1"), call("c1"), out("c1"), out("c1")] }), &[]), "id twice");
    assert!(fails("responses", json!({ "input": [call("c1"), out("c1"), call("c1"), out("c1")] }), &[]), "id reused");
    assert!(fails("responses", json!({ "input": [call("c1"), call("c1")] }), &["c1"]), "pending id twice");
    let use_ = |id: &str| json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": "read", "input": {} }] });
    let res =
        |id: &str| json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": "x" }] });
    assert!(!fails("anthropic", json!({ "messages": [use_("t1"), res("t1")] }), &[]));
    assert!(fails("anthropic", json!({ "messages": [res("t1"), use_("t1")] }), &[]), "anthropic: early result");
    assert!(
        fails("anthropic", json!({ "messages": [use_("t1"), res("t1"), use_("t1"), res("t1")] }), &[]),
        "anthropic: id reused"
    );
    let fc = |name: &str| json!({ "role": "model", "parts": [{ "functionCall": { "name": name, "args": {} } }] });
    let fr =
        |name: &str| json!({ "role": "user", "parts": [{ "functionResponse": { "name": name, "response": {} } }] });
    assert!(
        !fails("gemini", json!({ "contents": [fc("read"), fr("read"), fc("read"), fr("read")] }), &[]),
        "same name twice"
    );
    assert!(fails("gemini", json!({ "contents": [fc("read"), fr("read"), fr("read")] }), &[]), "gemini duplicate");
    assert!(fails("gemini", json!({ "contents": [fc(""), fr("")] }), &[]), "gemini empty name");
    // an id that is there is an id: empty fails, a real one pairs and must be unique
    let fc_id =
        |id: Value| json!({ "role": "model", "parts": [{ "functionCall": { "id": id, "name": "read", "args": {} } }] });
    let fr_id = |id: Value| json!({ "role": "user", "parts": [{ "functionResponse": { "id": id, "name": "read", "response": {} } }] });
    assert!(!fails("gemini", json!({ "contents": [fc_id(json!("g1")), fr_id(json!("g1"))] }), &[]), "gemini id");
    assert!(fails("gemini", json!({ "contents": [fc_id(json!("")), fr_id(json!(""))] }), &[]), "gemini empty id");
    assert!(fails("gemini", json!({ "contents": [fc_id(json!(7)), fr_id(json!(7))] }), &[]), "gemini non-string id");
    assert!(
        fails(
            "gemini",
            json!({ "contents": [fc_id(json!("g1")), fr_id(json!("g1")), fc_id(json!("g1")), fr_id(json!("g1"))] }),
            &[]
        ),
        "gemini id reused"
    );
}

/// `tool_round` sees a round only when its call is there: dropping the call and its result
/// from a history leaves none (the resumed-request assertion above relies on it).
#[test]
fn tool_round_needs_the_call_and_its_result() {
    let full = json!({ "input": [
        { "type": "message", "role": "user", "content": "q" },
        { "type": "function_call", "call_id": "c1", "name": "read", "arguments": "{\"path\":\"note.txt\"}" },
        { "type": "function_call_output", "call_id": "c1", "output": "hello from the note" },
    ] });
    let rounds = aimock::tool_round("responses", &full);
    assert_eq!(rounds, [("read".to_string(), json!({ "path": "note.txt" }), "hello from the note".to_string())]);
    let dropped = json!({ "input": [{ "type": "message", "role": "user", "content": "q hello from the note" }] });
    assert!(aimock::tool_round("responses", &dropped).is_empty());
}

/// A request aimock did not journal makes `finish` fail, through the real spy and host
/// shutdown: the turn's request reaches aimock and sits in an injected delay (server barrier),
/// the turn is aborted and the host shut down, aimock drops the request unjournaled (server
/// barrier), the spy read after shutdown still counts it, and `finish` fails on exactly that
/// count.
#[tokio::test]
async fn finish_fails_on_a_request_the_journal_missed() {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = Aimock::start();
        mock.fixtures(json!([{ "match": { "userMessage": "slow" }, "response": { "content": "late" },
                               "chaos": { "latencyMs": 30000 } }]))
            .await;
        let (h, spy) = host(&mut env, &mock, "compat", false).await;
        let turn = {
            let h = h.clone();
            tokio::task::spawn_local(async move { h.prompt("slow", json!({})).await })
        };
        mock.wait_log("Fixture matched", 1).await;
        h.abort().await.unwrap();
        let _ = turn.await.unwrap();
        h.shutdown().await;
        mock.wait_log("not journalled", 1).await;
        let sent = spy.requests();
        assert_eq!(sent.len(), 1, "the spy lost the aborted request: {sent:?}");
        aimock::assert_wire("compat", &sent[0]);
        let check = tokio::spawn(async move { mock.finish("compat", sent.len(), &[0]).await });
        let panic = check.await.unwrap_err().into_panic();
        let msg = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            msg.contains("mare sent 1 model requests, aimock journaled 0"),
            "finish failed for another reason: {msg}"
        );
    })
    .await
}

/// The spy keeps every POST, whatever carries its body: a serialized JSON `body` is parsed like
/// a `json` table; a body that is not JSON is kept (`raw`) and refused by `assert_wire`.
#[tokio::test]
async fn the_spy_records_posts_with_a_serialized_body() {
    local(async {
        let mut env = TestEnv::new().await;
        let mock = Aimock::start();
        mock.fixtures(json!([fx::text(json!({ "userMessage": "raw" }), "ok")])).await;
        let (h, spy) = host(&mut env, &mock, "compat", false).await;
        let url = format!("{}/v1/chat/completions", mock.url);
        exec(
            &h,
            &format!(
                r#"local body = mare.json.encode({{ model = "x", messages = {{ {{ role = "user", content = "raw" }} }} }})
                   assert(mare.http.request({{ method = "post", url = {url:?}, body = body }}))
                   -- recorded before sending; a closed loopback port keeps it out of the journal
                   pcall(mare.http.request, {{ method = "POST", url = "http://127.0.0.1:1/x", body = "not json" }})"#
            ),
        )
        .await;
        h.shutdown().await;
        let sent = spy.requests();
        assert_eq!(sent.len(), 2, "{sent:?}");
        aimock::assert_wire("compat", &sent[0]);
        assert_eq!(sent[0]["json"]["messages"][0]["content"], "raw", "{}", sent[0]);
        assert!(panics(|| aimock::assert_wire("compat", &sent[1])), "a non-JSON body passed assert_wire: {}", sent[1]);
        mock.finish("compat", 1, &[1]).await;
    })
    .await
}

/// A fixture answering more requests than expected (or another fewer) makes `finish` fail even
/// when the total matches.
#[tokio::test]
async fn finish_checks_each_fixtures_consumption() {
    let mock = Aimock::start();
    mock.fixtures(json!([fx::text(json!({ "userMessage": "a" }), "A"), fx::text(json!({ "userMessage": "b" }), "B")]))
        .await;
    for _ in 0..2 {
        let body = json!({ "model": "x", "messages": [{ "role": "user", "content": "a" }] });
        mock.http().post(format!("{}/v1/chat/completions", mock.url)).json(&body).send().await.unwrap();
    }
    let check = tokio::spawn(async move { mock.finish("compat", 2, &[1, 1]).await });
    assert!(check.await.unwrap_err().is_panic(), "finish passed with fixture A answering twice and B never");
}

/// A request body over aimock's 64 KiB journal cap is replaced by a marker; `journal()` refuses
/// it instead of letting an assertion read the marker. A body under the cap reads normally.
#[tokio::test]
async fn journal_refuses_a_truncated_body() {
    let mock = Aimock::start();
    mock.fixtures(json!([fx::text(json!({ "userMessage": "big" }), "ok")])).await;
    let small = json!({ "model": "x", "messages": [{ "role": "user", "content": "big" }] });
    mock.http().post(format!("{}/v1/chat/completions", mock.url)).json(&small).send().await.unwrap();
    assert_eq!(mock.journal().await.len(), 1);
    let large =
        json!({ "model": "x", "messages": [{ "role": "user", "content": format!("big {}", "x".repeat(70 * 1024)) }] });
    mock.http().post(format!("{}/v1/chat/completions", mock.url)).json(&large).send().await.unwrap();
    let check = tokio::spawn(async move {
        let _ = mock.journal().await;
    });
    assert!(check.await.unwrap_err().is_panic(), "journal() returned a truncated body");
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
        mock.finish("anthropic", 0, &[]).await;
    })
    .await
}

const LIVE_CHILD: &str = "MARE_TEST_AIMOCK_LIVE_CHILD";

/// `Aimock::start` refuses MARE_TEST_ALLOW_LIVE=1 (it would turn the offline guard off) before
/// any server or host exists. Run in a child test process so the variable never touches this
/// process.
#[test]
fn aimock_refuses_the_live_override() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "suite::providers::agent_turns::aimock_start_under_the_live_override", "--ignored"])
        .env(LIVE_CHILD, "1")
        .env("MARE_TEST_ALLOW_LIVE", "1")
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "aimock started under MARE_TEST_ALLOW_LIVE=1:\n{text}");
    assert!(text.contains("never run with MARE_TEST_ALLOW_LIVE=1"), "failed for another reason:\n{text}");
}

#[test]
#[ignore = "child of aimock_refuses_the_live_override"]
fn aimock_start_under_the_live_override() {
    assert_eq!(std::env::var(LIVE_CHILD).as_deref(), Ok("1"), "only runs as aimock_refuses_the_live_override's child");
    let _mock = Aimock::start();
}
