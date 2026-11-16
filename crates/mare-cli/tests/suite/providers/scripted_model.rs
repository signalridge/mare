//! Unit tests for `common::scripted` (`ScriptedModel` renderers vs real recordings + invariants).

use std::collections::HashMap;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::scripted::{
    Finish, Part, ScriptedModel, Step, Wire, assert_wire, render, render_step, validate_request,
};
use crate::common::{Request, TestEnv, local};

fn assert_subsequence(haystack: &[&str], expected_seq: &[&str], label: &str) {
    let mut pos = 0;
    for &want in expected_seq {
        let rel = haystack[pos..]
            .iter()
            .position(|&got| got == want)
            .unwrap_or_else(|| panic!("{label}: missing {want} in order after index {pos}: {haystack:?}"));
        pos += rel + 1;
    }
}

fn fixture_path(rel: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(rel)
}

fn parse_sse_json(raw: &str) -> Vec<(Option<String>, Value)> {
    let mut out = Vec::new();
    for frame in raw.split("\n\n").filter(|s| !s.trim().is_empty()) {
        let mut ev = None;
        let mut data = String::new();
        for line in frame.lines() {
            if let Some(e) = line.strip_prefix("event:") {
                ev = Some(e.trim().to_string());
            } else if let Some(d) = line.strip_prefix("data:") {
                data.push_str(d.trim());
            }
        }
        if data == "[DONE]" || data.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&data) {
            out.push((ev, v));
        }
    }
    out
}

#[test]
fn renderer_responses_matches_replay_recording() {
    let raw = std::fs::read_to_string(fixture_path("replay/opencode-go-deepseek-v4.1-flash.json")).unwrap();
    let rec: Value = serde_json::from_str(&raw).unwrap();
    let real_sse = rec["turns"][0]["responses"][0].as_str().unwrap();
    let real_events = parse_sse_json(real_sse);
    let real_types: Vec<&str> = real_events.iter().filter_map(|(e, _)| e.as_deref()).collect();

    let rendered = render(
        Wire::Responses,
        &[
            Part::Text("我来读取这个文件。".into()),
            Part::ToolCall {
                id: "call_c2eb80704c4349c68fd5207b".into(),
                name: "read".into(),
                args: json!({ "path": "corpus.txt" }),
            },
        ],
    );
    let our_events = parse_sse_json(&rendered.concat());
    let our_types: Vec<&str> = our_events.iter().filter_map(|(e, _)| e.as_deref()).collect();

    let expected_seq = &[
        "response.created",
        "response.output_item.added",
        "response.output_text.delta",
        "response.output_item.added",
        "response.function_call_arguments.delta",
        "response.output_item.done",
        "response.completed",
    ];
    assert_subsequence(&real_types, expected_seq, "real responses");
    assert_subsequence(&our_types, expected_seq, "rendered responses");
    let fc_done = our_events
        .iter()
        .find(|(e, v)| e.as_deref() == Some("response.output_item.done") && v["item"]["type"] == "function_call")
        .unwrap()
        .1
        .clone();
    assert_eq!(fc_done["item"]["call_id"], "call_c2eb80704c4349c68fd5207b");
    assert_eq!(fc_done["item"]["name"], "read");
    assert_eq!(
        serde_json::from_str::<Value>(fc_done["item"]["arguments"].as_str().unwrap()).unwrap(),
        json!({ "path": "corpus.txt" })
    );
}

#[test]
fn renderer_anthropic_matches_replay_recording() {
    let raw = std::fs::read_to_string(fixture_path("replay/opencode-go-claude-haiku-5-5.json")).unwrap();
    let rec: Value = serde_json::from_str(&raw).unwrap();
    let real_sse = rec["turns"][0]["responses"][1].as_str().unwrap();
    let real_events = parse_sse_json(real_sse);
    let real_types: Vec<&str> = real_events.iter().filter_map(|(e, _)| e.as_deref()).collect();

    let rendered = render(
        Wire::Anthropic,
        &[
            Part::Reasoning { text: "check file".into(), signature: Some("sig-real-1".into()) },
            Part::ToolCall {
                id: "toolu_01D1dYBjChYqrE7EKia8A8Hh".into(),
                name: "bash".into(),
                args: json!({ "command": "wc -l" }),
            },
        ],
    );
    let our_events = parse_sse_json(&rendered.concat());
    let our_types: Vec<&str> = our_events.iter().filter_map(|(e, _)| e.as_deref()).collect();

    let expected_seq = &[
        "message_start",
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
        "message_delta",
        "message_stop",
    ];
    assert_subsequence(&real_types, expected_seq, "real anthropic");
    assert_subsequence(&our_types, expected_seq, "rendered anthropic");
    let sig_delta = our_events.iter().find(|(_, v)| v["delta"]["type"] == "signature_delta").unwrap();
    assert_eq!(sig_delta.1["delta"]["signature"], "sig-real-1");
    let msg_delta = our_events.iter().find(|(e, _)| e.as_deref() == Some("message_delta")).unwrap();
    assert_eq!(msg_delta.1["delta"]["stop_reason"], "tool_use");
}

#[test]
fn renderer_compat_matches_third_party_recording() {
    let real_sse = std::fs::read_to_string(fixture_path("third_party/kimi-code/usage-hoist.sse")).unwrap();
    assert!(real_sse.contains("data: [DONE]"));
    let real_events = parse_sse_json(&real_sse);
    assert_eq!(real_events[0].1["choices"][0]["finish_reason"], "stop");

    let rendered = render(Wire::Compat, &[Part::Text("ok".into()), Part::Usage { input: 5, output: 1, cached: 0 }]);
    let full = rendered.concat();
    assert!(full.ends_with("data: [DONE]\n\n"));
    let our_events = parse_sse_json(&full);
    assert!(our_events.iter().any(|(_, v)| v["choices"][0]["delta"]["content"] == "ok"));
    let last = &our_events.last().unwrap().1;
    assert_eq!(last["choices"][0]["finish_reason"], "stop");
    assert_eq!(last["usage"]["prompt_tokens"], 5);
    assert_eq!(last["usage"]["completion_tokens"], 1);
}

#[test]
fn renderer_gemini_matches_third_party_recording_and_official_enums() {
    let ts = std::fs::read_to_string(fixture_path("third_party/kimi-code/function-call.ts")).unwrap();
    assert!(ts.contains("finishReason: 'STOP'"), "kimi recording uses official STOP enum");

    let rendered = render(
        Wire::Gemini,
        &[
            Part::Reasoning { text: "reason".into(), signature: Some("sig-think".into()) },
            Part::SignedToolCall {
                id: "native-call".into(),
                name: "weather".into(),
                args: json!({ "city": "sf" }),
                signature: "sig-tool".into(),
            },
            Part::Usage { input: 8, output: 3, cached: 2 },
        ],
    );
    let our_events = parse_sse_json(&rendered.concat());
    assert_eq!(our_events[0].1["candidates"][0]["content"]["parts"][0]["thought"], true);
    assert_eq!(our_events[0].1["candidates"][0]["content"]["parts"][0]["thoughtSignature"], "sig-think");
    assert_eq!(our_events[1].1["candidates"][0]["content"]["parts"][0]["functionCall"]["id"], "native-call");
    assert_eq!(our_events[1].1["candidates"][0]["content"]["parts"][0]["functionCall"]["name"], "weather");
    assert_eq!(our_events[1].1["candidates"][0]["content"]["parts"][0]["thoughtSignature"], "sig-tool");

    // Default ToolCall on Gemini omits functionCall.id (when empty) and thoughtSignature.
    let unsigned = parse_sse_json(
        &render(Wire::Gemini, &[Part::ToolCall { id: String::new(), name: "read".into(), args: json!({}) }]).concat(),
    );
    let fc_part = &unsigned[0].1["candidates"][0]["content"]["parts"][0];
    assert!(fc_part["functionCall"].get("id").is_none(), "expected omitted id: {fc_part}");
    assert!(fc_part.get("thoughtSignature").is_none(), "expected omitted thoughtSignature: {fc_part}");
    let fin = &our_events[2].1;
    assert_eq!(fin["candidates"][0]["finishReason"], "STOP");
    assert_eq!(fin["usageMetadata"]["promptTokenCount"], 10);
    assert_eq!(fin["usageMetadata"]["cachedContentTokenCount"], 2);

    let len_ev =
        parse_sse_json(&render(Wire::Gemini, &[Part::Text("x".into()), Part::Finish(Finish::Length)]).concat());
    assert_eq!(len_ev.last().unwrap().1["candidates"][0]["finishReason"], "MAX_TOKENS");
    let saf_ev =
        parse_sse_json(&render(Wire::Gemini, &[Part::Text("x".into()), Part::Finish(Finish::ContentFilter)]).concat());
    assert_eq!(saf_ev.last().unwrap().1["candidates"][0]["finishReason"], "SAFETY");
}

fn req(path: &str, body: Value) -> Request {
    Request { path: path.to_string(), body: body.to_string(), headers: vec![] }
}

#[test]
fn invariants_catch_every_violation_class() {
    let call = |id: &str| json!({ "type": "function_call", "call_id": id, "name": "read", "arguments": "{}" });
    let out = |id: &str| json!({ "type": "function_call_output", "call_id": id, "output": "x" });
    let sigs = HashMap::new();

    // 1. Orphan tool_result
    let errs = validate_request(Wire::Responses, &req("/v1/responses", json!({ "input": [out("c9")] })), &[], &sigs);
    assert!(errs.iter().any(|e| e.contains("orphan")), "{errs:?}");

    // 2. Unanswered tool_call vs allow_pending
    let errs = validate_request(Wire::Responses, &req("/v1/responses", json!({ "input": [call("c1")] })), &[], &sigs);
    assert!(errs.iter().any(|e| e.contains("never answered")), "{errs:?}");
    let ok = validate_request(
        Wire::Responses,
        &req("/v1/responses", json!({ "input": [call("c1")] })),
        &["c1".to_string()],
        &sigs,
    );
    assert!(ok.is_empty(), "{ok:?}");

    // 3. Empty id and duplicate id
    let errs =
        validate_request(Wire::Responses, &req("/v1/responses", json!({ "input": [call(""), out("")] })), &[], &sigs);
    assert!(errs.iter().any(|e| e.contains("without id")), "{errs:?}");
    let errs = validate_request(
        Wire::Responses,
        &req("/v1/responses", json!({ "input": [call("c1"), out("c1"), call("c1"), out("c1")] })),
        &[],
        &sigs,
    );
    assert!(errs.iter().any(|e| e.contains("used twice")), "{errs:?}");

    // 4. Anthropic thinking signature roundtrip
    let mut expected_sigs = HashMap::new();
    expected_sigs.insert("deep thought".to_string(), "sig_valid_123".to_string());
    let bad_sig = req(
        "/v1/messages",
        json!({
            "max_tokens": 100,
            "messages": [{ "role": "assistant", "content": [{ "type": "thinking", "thinking": "deep thought", "signature": "sig_tampered" }] }]
        }),
    );
    let errs = validate_request(Wire::Anthropic, &bad_sig, &[], &expected_sigs);
    assert!(errs.iter().any(|e| e.contains("signature mismatch")), "{errs:?}");

    // 5. Responses function_call_output.call_id mismatch
    let mismatched = req("/v1/responses", json!({ "input": [call("c1"), out("c_other")] }));
    let errs = validate_request(Wire::Responses, &mismatched, &[], &sigs);
    assert!(errs.iter().any(|e| e.contains("c_other")), "{errs:?}");

    // 6. Wire shape checks (assert_wire)
    assert!(
        assert_wire(Wire::Anthropic, &req("/v1/messages", json!({ "messages": [] }))).is_err(),
        "missing max_tokens"
    );
    assert!(assert_wire(Wire::Compat, &req("/v1/responses", json!({ "messages": [] }))).is_err(), "wrong path");
}

async fn post_json(base: &str, path: &str, body: Value) {
    let addr = base.strip_prefix("http://").unwrap();
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    let payload = body.to_string();
    let raw = format!(
        "POST {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    sock.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = sock.read_to_end(&mut buf).await;
}

#[tokio::test]
async fn scripted_model_finish_reports_capture_time_violations_and_count_mismatch() {
    let mut m = ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("ok".into())])]).await;
    // Send an invalid request (orphan tool result) -> finish() must report BOTH the invariant violation and count if mismatched.
    post_json(
        m.base(),
        "/v1/responses",
        json!({ "input": [{ "type": "function_call_output", "call_id": "orphan_1", "output": "x" }] }),
    )
    .await;
    let err = m.check_finish().unwrap_err();
    assert!(err.contains("orphan_1"), "missing invariant error: {err}");

    let mut m2 = ScriptedModel::start(Wire::Compat, vec![Step::Reply(vec![Part::Text("ok".into())])]).await;
    let err2 = m2.check_finish().unwrap_err();
    assert!(err2.contains("expected 1 request(s), got 0"), "missing count mismatch: {err2}");
}

#[tokio::test]
async fn scripted_model_drop_without_finish_panics() {
    let res = tokio::spawn(async {
        let _m = ScriptedModel::start(Wire::Compat, vec![Step::Empty]).await;
    })
    .await;
    assert!(res.unwrap_err().is_panic(), "Drop without finish() must panic");
}

#[tokio::test]
async fn http_error_renders_wire_native_bodies_and_classifies_errors() {
    let body_of = |wire: Wire, status: u16| -> Value {
        let r = render_step(wire, &Step::HttpError { status, retry_after: None, message: "boom".into() });
        serde_json::from_str(&r.body).unwrap()
    };
    assert_eq!(body_of(Wire::Anthropic, 429)["type"], "error");
    assert_eq!(body_of(Wire::Anthropic, 429)["error"]["type"], "rate_limit_error");
    assert_eq!(body_of(Wire::Anthropic, 529)["error"]["type"], "overloaded_error");
    assert_eq!(body_of(Wire::Gemini, 429)["error"]["status"], "RESOURCE_EXHAUSTED");
    assert_eq!(body_of(Wire::Gemini, 429)["error"]["code"], 429);
    assert_eq!(body_of(Wire::Responses, 429)["error"]["code"], "rate_limit_exceeded");
    assert_eq!(body_of(Wire::Compat, 401)["error"]["type"], "authentication_error");

    for wire in [Wire::Anthropic, Wire::Gemini] {
        local(async {
            let mut env = TestEnv::new().await;
            let mock = ScriptedModel::start(
                wire,
                vec![
                    Step::HttpError { status: 429, retry_after: Some("0".into()), message: "rate limited".into() },
                    Step::Reply(vec![Part::Text("recovered".into())]),
                ],
            )
            .await;
            let h = mock.host(&mut env, false).await;
            let res = h.prompt("hi", json!({})).await.unwrap();
            assert_eq!(res["text"], "recovered", "{wire}: {res}");
            h.shutdown().await;
            mock.finish();
        })
        .await;
    }
}

fn parse_ndjson(raw: &str) -> Vec<Value> {
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap_or_else(|e| panic!("invalid ndjson line: {e}: {l}")))
        .collect()
}

fn assert_same_shape_keys(real: &Value, ours: &Value, keys: &[&str], label: &str) {
    for &k in keys {
        assert!(real.get(k).is_some_and(|v| !v.is_null()), "{label}: real recording missing key {k:?}: {real}");
        assert!(ours.get(k).is_some_and(|v| !v.is_null()), "{label}: rendered frame missing key {k:?}: {ours}");
    }
}

#[test]
fn upstream_real_recordings_match_rendered_structure_for_all_four_wires() {
    // 1. Responses (magpie/grok_reasoning_then_call.sse — Real recording: reasoning + function_call)
    let real_resp = parse_sse_json(
        &std::fs::read_to_string(fixture_path("third_party/magpie/grok_reasoning_then_call.sse")).unwrap(),
    );
    let real_resp_types: Vec<&str> = real_resp.iter().filter_map(|(e, _)| e.as_deref()).collect();
    let our_resp = parse_sse_json(
        &render(
            Wire::Responses,
            &[
                Part::Reasoning { text: "thinking".into(), signature: None },
                Part::ToolCall {
                    id: "call_1".into(),
                    name: "session_title".into(),
                    args: json!({ "session_title": "x" }),
                },
            ],
        )
        .concat(),
    );
    let our_resp_types: Vec<&str> = our_resp.iter().filter_map(|(e, _)| e.as_deref()).collect();
    let resp_seq = &[
        "response.created",
        "response.output_item.added",
        "response.reasoning_summary_part.added",
        "response.reasoning_summary_text.delta",
        "response.output_item.added",
        "response.function_call_arguments.delta",
    ];
    assert_subsequence(&real_resp_types, resp_seq, "real grok responses");
    assert_subsequence(&our_resp_types, resp_seq, "rendered responses");
    let find_ev = |evs: &[(Option<String>, Value)], ty: &str, pred: fn(&Value) -> bool| {
        evs.iter().find(|(e, v)| e.as_deref() == Some(ty) && pred(v)).unwrap().1.clone()
    };
    assert_same_shape_keys(
        &find_ev(&real_resp, "response.created", |_| true)["response"],
        &find_ev(&our_resp, "response.created", |_| true)["response"],
        &["id", "object", "status"],
        "responses.created",
    );
    assert_same_shape_keys(
        &find_ev(&real_resp, "response.output_item.added", |v| v["item"]["type"] == "function_call")["item"],
        &find_ev(&our_resp, "response.output_item.added", |v| v["item"]["type"] == "function_call")["item"],
        &["id", "type", "call_id", "name", "arguments", "status"],
        "responses.function_call",
    );

    // 2. Anthropic (vercel-ai/anthropic-message-delta-input-tokens.chunks.txt — Real recording: text + usage)
    let real_anth = parse_ndjson(
        &std::fs::read_to_string(fixture_path("third_party/vercel-ai/anthropic-message-delta-input-tokens.chunks.txt"))
            .unwrap(),
    );
    let real_anth_types: Vec<&str> = real_anth.iter().filter_map(|v| v["type"].as_str()).collect();
    let our_anth = parse_sse_json(
        &render(Wire::Anthropic, &[Part::Text("pong".into()), Part::Usage { input: 61, output: 2, cached: 0 }])
            .concat(),
    );
    let our_anth_types: Vec<&str> = our_anth.iter().filter_map(|(e, _)| e.as_deref()).collect();
    let anth_seq = &[
        "message_start",
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
        "message_delta",
        "message_stop",
    ];
    assert_subsequence(&real_anth_types, anth_seq, "real anthropic");
    assert_subsequence(&our_anth_types, anth_seq, "rendered anthropic");
    assert_same_shape_keys(
        &real_anth.iter().find(|v| v["type"] == "message_start").unwrap()["message"],
        &find_ev(&our_anth, "message_start", |_| true)["message"],
        &["id", "type", "role", "content", "usage"],
        "anthropic.message_start",
    );
    assert_same_shape_keys(
        real_anth.iter().find(|v| v["type"] == "message_delta").unwrap(),
        &find_ev(&our_anth, "message_delta", |_| true),
        &["type", "delta", "usage"],
        "anthropic.message_delta",
    );

    // 3. Compat (magpie/clinepass_stream.sse — Real recording: role delta + finish + usage + [DONE])
    let real_compat_raw = std::fs::read_to_string(fixture_path("third_party/magpie/clinepass_stream.sse")).unwrap();
    assert!(real_compat_raw.contains("data: [DONE]"));
    let real_compat: Vec<Value> = real_compat_raw
        .lines()
        .filter_map(|l| l.strip_prefix("data:").map(str::trim))
        .filter(|d| !d.is_empty() && *d != "[DONE]")
        .map(|d| serde_json::from_str::<Value>(d).unwrap())
        .collect();
    let our_compat_raw =
        render(Wire::Compat, &[Part::Text("ok".into()), Part::Usage { input: 37, output: 16, cached: 0 }]).concat();
    assert!(our_compat_raw.ends_with("data: [DONE]\n\n"));
    let our_compat = parse_sse_json(&our_compat_raw);
    assert_same_shape_keys(&real_compat[0], &our_compat[0].1, &["id", "object", "choices"], "compat.role_chunk");
    assert_same_shape_keys(
        real_compat.last().unwrap(),
        &our_compat.last().unwrap().1,
        &["id", "object", "choices", "usage"],
        "compat.finish_chunk",
    );

    // 4. Gemini (vercel-ai/google-stream-tool-call-array-arguments-missing-terminal-function-call.chunks.txt — Real recording)
    let real_gem = parse_ndjson(
        &std::fs::read_to_string(fixture_path(
            "third_party/vercel-ai/google-stream-tool-call-array-arguments-missing-terminal-function-call.chunks.txt",
        ))
        .unwrap(),
    );
    let our_gem = parse_sse_json(
        &render(
            Wire::Gemini,
            &[
                Part::SignedToolCall {
                    id: String::new(),
                    name: "writeItems".into(),
                    args: json!({}),
                    signature: "sig-real".into(),
                },
                Part::Usage { input: 54, output: 74, cached: 0 },
            ],
        )
        .concat(),
    );
    assert_same_shape_keys(&real_gem[0], &our_gem[0].1, &["responseId", "candidates"], "gemini.tool_call_chunk");
    assert_same_shape_keys(
        &real_gem[0]["candidates"][0]["content"]["parts"][0],
        &our_gem[0].1["candidates"][0]["content"]["parts"][0],
        &["functionCall", "thoughtSignature"],
        "gemini.tool_call_part",
    );
    assert_same_shape_keys(
        &real_gem.last().unwrap()["candidates"][0],
        &our_gem.last().unwrap().1["candidates"][0],
        &["content", "finishReason"],
        "gemini.finish_candidate",
    );
    assert_same_shape_keys(
        &real_gem.last().unwrap()["usageMetadata"],
        &our_gem.last().unwrap().1["usageMetadata"],
        &["promptTokenCount", "candidatesTokenCount"],
        "gemini.usage",
    );
}
