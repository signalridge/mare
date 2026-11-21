use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::common::cassette::{Cassette, MatchMode};
use crate::common::*;
use serde_json::Value;

pub(super) fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cassettes/mare-record").join(name)
}

pub(super) fn publish_recorded_cassette(cassette: &Path, target: &Path) -> Result<(), String> {
    let bytes = std::fs::read(cassette).map_err(|_| "failed to read recorded cassette".to_string())?;
    validate_recorded_cassette(&bytes)?;
    let staged = target.with_extension("json.new");
    std::fs::write(&staged, bytes).map_err(|_| "failed to stage recorded cassette".to_string())?;
    std::fs::rename(&staged, target).map_err(|_| "failed to replace recorded cassette".to_string())
}

pub(super) fn validate_recorded_cassette(bytes: &[u8]) -> Result<(), String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| "recorded cassette is not valid JSON".to_string())?;
    let interactions = value["interactions"]
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or_else(|| "recorded cassette has no interactions".to_string())?;
    for (index, interaction) in interactions.iter().enumerate() {
        if !interaction.get("request").is_some_and(Value::is_object) {
            return Err(format!("recorded interaction {index} has no request object"));
        }
    }
    let phases =
        value["metadata"]["phases"].as_array().ok_or_else(|| "recorded cassette has no phase list".to_string())?;
    if phases.len() != interactions.len() || phases.iter().any(|phase| !phase.is_string()) {
        return Err("recorded cassette must have one phase per interaction".to_string());
    }
    for required in ["turn_1", "compact", "turn_2"] {
        if !phases.iter().any(|phase| phase.as_str() == Some(required)) {
            return Err(format!("recorded cassette is missing phase {required}"));
        }
    }
    let cassette: Cassette =
        serde_json::from_value(value).map_err(|_| "recorded cassette has invalid structure".to_string())?;
    if cassette.version != 1 || cassette.interactions.iter().any(|it| it.transport != "http") {
        return Err("recorded cassette has an unsupported version or transport".to_string());
    }
    if cassette.mode() != MatchMode::RequestAndResponse {
        return Err("recorded cassette requires a request for every interaction".to_string());
    }
    Ok(())
}

pub(super) async fn run_recording_child(mut command: tokio::process::Command) -> Result<(), String> {
    let status = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(|_| "failed to start recording child".to_string())?;
    if status.success() { Ok(()) } else { Err(format!("recording child failed ({status}); diagnostics suppressed")) }
}

/// The recorded interactions of one session phase, as `MockServer` responses.
pub(super) fn phase(c: &Cassette, name: &str) -> Vec<Resp> {
    let phases = c.metadata["phases"].as_array().expect("metadata.phases");
    assert_eq!(phases.len(), c.interactions.len(), "cassette: one phase per interaction");
    let out: Vec<Resp> = c
        .interactions
        .iter()
        .zip(phases)
        .filter(|(_, p)| p.as_str() == Some(name))
        .map(|(it, _)| it.response.to_resp())
        .collect();
    assert!(!out.is_empty(), "cassette: no interactions for requested phase");
    out
}

/// Finds a byte offset inside `s` that lands in the middle of a multi-byte UTF-8 sequence
/// (specifically inside a Chinese character) so `MockServer` splits the SSE stream across a
/// UTF-8 codepoint boundary.
pub(super) fn mid_utf8_split_offset(s: &str) -> Vec<usize> {
    for (idx, ch) in s.char_indices() {
        if !ch.is_ascii() && ch.len_utf8() >= 3 && idx > 0 {
            return vec![idx + 1, idx + 2];
        }
    }
    let mid = s.len() / 2;
    if mid > 0 { vec![mid] } else { vec![] }
}

/// Prepares a deterministic workspace with a >5KB file containing multi-byte Chinese text.
pub(super) fn prepare_workspace(dir: &Path) {
    let mut content = String::from("中文跨字节边界测试：你好世界，协议回放验证。\n");
    for i in 1..=140 {
        let _ = writeln!(content, "line {i:03}: 边界数据_alpha_beta_gamma_0123456789abcdef");
    }
    std::fs::write(dir.join("corpus.txt"), content).unwrap();
}

pub(super) fn write_opencode_config(env: &TestEnv, base_url: &str, route: &str, compact_enabled: bool) {
    std::fs::create_dir_all(env.config_dir()).unwrap();
    let compact_cfg = if compact_enabled {
        "mare.plugin(\"compact\", { keep_recent_tokens = 1, recent_user_tokens = 0 })\n"
    } else {
        ""
    };
    let init_lua = format!(
        r#"mare.plugin("permissions", {{ enabled = false }})
{compact_cfg}mare.plugin("provider-opencode-go", {{
  base_url = {base_url:?},
  default_route = {route:?},
}})
"#
    );
    std::fs::write(env.config_dir().join("init.lua"), init_lua).unwrap();
}

pub(super) fn find_session_file(home: &Path, session_id: &str) -> Option<PathBuf> {
    let mut stack = vec![home.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl")
                && std::fs::read_to_string(&p)
                    .ok()
                    .and_then(|t| t.lines().next().map(str::to_string))
                    .and_then(|l| serde_json::from_str::<Value>(&l).ok())
                    .is_some_and(|h| h["type"] == "session" && h["id"] == session_id)
            {
                return Some(p);
            }
        }
    }
    None
}

pub(super) fn value_text(v: &Value) -> String {
    fn push(v: &Value, out: &mut String) {
        match v {
            Value::String(s) => {
                out.push_str(s);
                out.push('\n');
            }
            Value::Array(arr) => {
                for item in arr {
                    push(item, out);
                }
            }
            Value::Object(map) => {
                for val in map.values() {
                    push(val, out);
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    push(v, &mut out);
    out
}

pub(super) fn verify_resume_request_history(
    route: &str,
    resume_body: &Value,
    prompt_turn1: &str,
    prompt_turn2: &str,
    text1: &str,
    expect_thinking_on_resume: bool,
) -> Result<(), String> {
    match route {
        "anthropic" => {
            let msgs = resume_body["messages"]
                .as_array()
                .ok_or_else(|| "anthropic resume request missing messages array".to_string())?;
            let u1_idx = msgs
                .iter()
                .position(|m| m["role"] == "user" && value_text(&m["content"]).contains(prompt_turn1))
                .ok_or_else(|| "anthropic resume request missing turn 1 user prompt".to_string())?;
            let u2_idx = msgs
                .iter()
                .enumerate()
                .position(|(i, m)| {
                    i > u1_idx && m["role"] == "user" && value_text(&m["content"]).contains(prompt_turn2)
                })
                .ok_or_else(|| "anthropic resume request missing turn 2 user prompt after turn 1".to_string())?;

            let (tc_idx, call_id) = msgs
                .iter()
                .enumerate()
                .find_map(|(i, m)| {
                    if i <= u1_idx || i >= u2_idx || m["role"] != "assistant" {
                        return None;
                    }
                    let blocks = m["content"].as_array()?;
                    blocks.iter().find_map(|b| {
                        let is_read = b["type"] == "tool_use"
                            && b["name"] == "read"
                            && b["input"].is_object()
                            && value_text(&b["input"]).contains("corpus.txt");
                        if !is_read {
                            return None;
                        }
                        let id = b["id"].as_str().filter(|s| !s.is_empty())?;
                        Some((i, id.to_string()))
                    })
                })
                .ok_or_else(|| "anthropic resume request missing assistant read tool_use block".to_string())?;

            let tr_idx = msgs
                .iter()
                .enumerate()
                .position(|(i, m)| {
                    i > tc_idx
                        && i < u2_idx
                        && m["role"] == "user"
                        && m["content"].as_array().is_some_and(|blocks| {
                            blocks.iter().any(|b| {
                                b["type"] == "tool_result"
                                    && b["tool_use_id"].as_str() == Some(call_id.as_str())
                                    && b["is_error"] != Value::Bool(true)
                                    && value_text(&b["content"]).contains("中文跨字节边界测试")
                            })
                        })
                })
                .ok_or_else(|| "anthropic resume request missing matching tool_result".to_string())?;

            let has_reply = msgs.iter().enumerate().any(|(i, m)| {
                i > tr_idx
                    && i < u2_idx
                    && m["role"] == "assistant"
                    && m["content"].as_array().is_some_and(|blocks| {
                        blocks
                            .iter()
                            .any(|b| b["type"] == "text" && b["text"].as_str().is_some_and(|t| t.contains(text1)))
                    })
            });
            if !has_reply {
                return Err("anthropic resume request missing turn 1 assistant text reply".to_string());
            }

            if expect_thinking_on_resume {
                let has_thinking = msgs.iter().any(|m| {
                    m["role"] == "assistant"
                        && m["content"].as_array().is_some_and(|blocks| {
                            blocks.iter().any(|b| {
                                b["type"] == "thinking" && b["signature"].as_str().is_some_and(|s| !s.is_empty())
                            })
                        })
                });
                if !has_thinking {
                    return Err("anthropic resume request missing signed thinking block".to_string());
                }
            }
            Ok(())
        }
        "responses" => {
            let items = resume_body["input"]
                .as_array()
                .ok_or_else(|| "responses resume request missing input array".to_string())?;
            let u1_idx = items
                .iter()
                .position(|item| item["role"] == "user" && value_text(&item["content"]).contains(prompt_turn1))
                .ok_or_else(|| "responses resume request missing turn 1 user prompt".to_string())?;
            let u2_idx = items
                .iter()
                .enumerate()
                .position(|(i, item)| {
                    i > u1_idx && item["role"] == "user" && value_text(&item["content"]).contains(prompt_turn2)
                })
                .ok_or_else(|| "responses resume request missing turn 2 user prompt after turn 1".to_string())?;

            let (tc_idx, call_id) = items
                .iter()
                .enumerate()
                .find_map(|(i, item)| {
                    if i <= u1_idx || i >= u2_idx {
                        return None;
                    }
                    if item["type"] != "function_call" || item["name"] != "read" {
                        return None;
                    }
                    let id = item["call_id"].as_str().filter(|s| !s.is_empty())?;
                    let args_str = item["arguments"].as_str()?;
                    let args_json: Value = serde_json::from_str(args_str).ok()?;
                    if !args_json.is_object() || !args_str.contains("corpus.txt") {
                        return None;
                    }
                    Some((i, id.to_string()))
                })
                .ok_or_else(|| "responses resume request missing assistant read function_call".to_string())?;

            let tr_idx = items
                .iter()
                .enumerate()
                .position(|(i, item)| {
                    i > tc_idx
                        && i < u2_idx
                        && item["type"] == "function_call_output"
                        && item["call_id"].as_str() == Some(call_id.as_str())
                        && value_text(&item["output"]).contains("中文跨字节边界测试")
                })
                .ok_or_else(|| "responses resume request missing matching function_call_output".to_string())?;

            let has_reply = items.iter().enumerate().any(|(i, item)| {
                i > tr_idx
                    && i < u2_idx
                    && item["type"] == "message"
                    && item["role"] == "assistant"
                    && item["content"].as_array().is_some_and(|blocks| {
                        blocks.iter().any(|b| {
                            b["type"] == "output_text" && b["text"].as_str().is_some_and(|t| t.contains(text1))
                        })
                    })
            });
            if !has_reply {
                return Err("responses resume request missing turn 1 assistant output_text reply".to_string());
            }

            if expect_thinking_on_resume && !items.iter().any(|item| item["type"] == "reasoning") {
                return Err("responses resume request missing reasoning item".to_string());
            }
            Ok(())
        }
        "openai-completions" => {
            let msgs = resume_body["messages"]
                .as_array()
                .ok_or_else(|| "openai-completions resume request missing messages array".to_string())?;
            let u1_idx = msgs
                .iter()
                .position(|m| m["role"] == "user" && value_text(&m["content"]).contains(prompt_turn1))
                .ok_or_else(|| "openai-completions resume request missing turn 1 user prompt".to_string())?;
            let u2_idx = msgs
                .iter()
                .enumerate()
                .position(|(i, m)| {
                    i > u1_idx && m["role"] == "user" && value_text(&m["content"]).contains(prompt_turn2)
                })
                .ok_or_else(|| "openai-completions resume request missing turn 2 user prompt".to_string())?;

            let (tc_idx, call_id) = msgs
                .iter()
                .enumerate()
                .find_map(|(i, m)| {
                    if i <= u1_idx || i >= u2_idx || m["role"] != "assistant" {
                        return None;
                    }
                    let calls = m["tool_calls"].as_array()?;
                    calls.iter().find_map(|tc| {
                        if tc["function"]["name"] != "read" {
                            return None;
                        }
                        let args_str = tc["function"]["arguments"].as_str()?;
                        if !args_str.contains("corpus.txt") {
                            return None;
                        }
                        let id = tc["id"].as_str().filter(|s| !s.is_empty())?;
                        Some((i, id.to_string()))
                    })
                })
                .ok_or_else(|| "openai-completions resume request missing assistant read tool_call".to_string())?;

            let tr_idx = msgs
                .iter()
                .enumerate()
                .position(|(i, m)| {
                    i > tc_idx
                        && i < u2_idx
                        && m["role"] == "tool"
                        && m["tool_call_id"].as_str() == Some(call_id.as_str())
                        && value_text(&m["content"]).contains("中文跨字节边界测试")
                })
                .ok_or_else(|| "openai-completions resume request missing matching tool result".to_string())?;

            let has_reply = msgs.iter().enumerate().any(|(i, m)| {
                i > tr_idx && i < u2_idx && m["role"] == "assistant" && value_text(&m["content"]).contains(text1)
            });
            if !has_reply {
                return Err("openai-completions resume request missing turn 1 assistant reply".to_string());
            }
            Ok(())
        }
        _ => Err("unexpected route".to_string()),
    }
}

/// Child stderr may contain encoded or otherwise unrecognizable credentials.
pub(super) fn redact_key(_s: &str, _key: &str) -> String {
    "[child stderr suppressed]".to_string()
}

#[cfg(test)]
mod record_guard_tests {
    use super::*;
    use base64::Engine as _;

    fn valid_cassette() -> Value {
        let interaction = serde_json::json!({
            "transport": "http",
            "request": { "method": "POST", "url": "https://example.invalid/v1/messages", "body": "{}" },
            "response": { "status": 200, "body": "ok" }
        });
        serde_json::json!({
            "version": 1,
            "metadata": { "name": "offline-recording", "phases": ["turn_1", "compact", "turn_2"] },
            "interactions": [interaction.clone(), interaction.clone(), interaction]
        })
    }

    #[test]
    fn recorded_cassette_guard_refuses_incomplete_inputs_before_replacement() {
        // dsh session-snapshot/tests/suite.spec.ts:244 checks record write-back.
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("candidate.json");
        let target = dir.path().join("existing.json");
        let staged = target.with_extension("json.new");
        let mut cases = Vec::new();
        let mut empty = valid_cassette();
        empty["interactions"] = serde_json::json!([]);
        cases.push(("empty", empty));
        let mut response_only = valid_cassette();
        for interaction in response_only["interactions"].as_array_mut().unwrap() {
            interaction.as_object_mut().unwrap().remove("request");
        }
        cases.push(("response-only", response_only));
        let mut mixed = valid_cassette();
        mixed["interactions"][1].as_object_mut().unwrap().remove("request");
        cases.push(("mixed", mixed));
        let mut non_object = valid_cassette();
        non_object["interactions"][1]["request"] = serde_json::json!("fake-secret-not-an-object");
        cases.push(("request-not-object", non_object));
        let mut invalid_request = valid_cassette();
        invalid_request["interactions"][1]["request"].as_object_mut().unwrap().remove("url");
        cases.push(("request-missing-url", invalid_request));
        let mut short_phases = valid_cassette();
        short_phases["metadata"]["phases"] = serde_json::json!(["turn_1", "turn_2"]);
        cases.push(("phase-count", short_phases));
        let mut missing_compact = valid_cassette();
        missing_compact["metadata"]["phases"] = serde_json::json!(["turn_1", "turn_1", "turn_2"]);
        cases.push(("missing-compact", missing_compact));
        let mut missing_turn = valid_cassette();
        missing_turn["metadata"]["phases"] = serde_json::json!(["turn_1", "compact", "compact"]);
        cases.push(("missing-turn-2", missing_turn));

        let mut bad = Vec::new();
        for (label, candidate) in cases {
            std::fs::write(&source, candidate.to_string()).unwrap();
            std::fs::write(&target, "existing fixture").unwrap();
            let result = publish_recorded_cassette(&source, &target);
            if result.is_ok() || std::fs::read_to_string(&target).unwrap() != "existing fixture" || staged.exists() {
                bad.push(label);
            }
        }
        assert!(bad.is_empty(), "invalid recordings replaced or staged fixtures: {bad:?}");
    }

    #[test]
    fn recorded_cassette_guard_accepts_complete_recording() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("candidate.json");
        let target = dir.path().join("existing.json");
        let input = valid_cassette().to_string();
        std::fs::write(&source, &input).unwrap();
        std::fs::write(&target, "old fixture").unwrap();
        publish_recorded_cassette(&source, &target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), input);
    }

    #[test]
    fn recording_diagnostics_do_not_expose_encoded_fake_key() {
        // Codex oauth/error_tests.rs:57 checks plain and JSON-escaped credentials.
        let key = "fake key+/=record-123";
        let form = "fake%20key%2B%2F%3Drecord-123";
        let encoded = base64::engine::general_purpose::STANDARD.encode(key);
        let diagnostic = redact_key(&format!("raw={key}; form={form}; base64={encoded}"), key);
        for secret in [key, form, encoded.as_str()] {
            assert!(!diagnostic.contains(secret), "record diagnostic exposed a fake credential");
        }
    }

    #[test]
    fn replay_history_diagnostic_does_not_echo_untrusted_call_id() {
        let secret = "fake-call-id-secret-123";
        let body = serde_json::json!({ "messages": [
            { "role": "user", "content": "first prompt" },
            { "role": "assistant", "content": [
                { "type": "tool_use", "name": "read", "id": secret, "input": { "path": "corpus.txt" } }
            ] },
            { "role": "user", "content": "second prompt" }
        ] });
        let error = verify_resume_request_history("anthropic", &body, "first prompt", "second prompt", "reply", false)
            .unwrap_err();
        assert!(error.contains("missing matching tool_result"), "expected a missing tool result error");
        assert!(!error.contains(secret), "history diagnostic leaked a fake credential");
    }

    #[tokio::test]
    async fn recording_child_failure_does_not_forward_untrusted_output() {
        const TEST: &str = "suite::replay_corpus::harness::record_guard_tests::recording_child_failure_does_not_forward_untrusted_output";
        const STAGE: &str = "MARE_TEST_RECORD_DIAGNOSTIC_STAGE";
        const SECRET: &str = "fake-record-child-secret-123";
        const ENCODED: &str = "ZmFrZS1yZWNvcmQtY2hpbGQtc2VjcmV0LTEyMw==";
        match std::env::var(STAGE).ok().as_deref() {
            Some("emit") => {
                println!("{SECRET}");
                eprintln!("{ENCODED}");
                std::process::exit(42);
            }
            Some("wrapper") => {
                let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
                command.args(["--exact", TEST, "--nocapture"]).env(STAGE, "emit").env_remove("OPENCODE_API_KEY");
                let error = run_recording_child(command).await.expect_err("emitter must fail");
                eprintln!("{error}");
            }
            _ => {
                let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture"])
                    .env(STAGE, "wrapper")
                    .env_remove("OPENCODE_API_KEY")
                    .output()
                    .await
                    .unwrap();
                assert!(output.status.success(), "diagnostic wrapper failed");
                let diagnostic =
                    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
                for secret in [SECRET, ENCODED] {
                    assert!(!diagnostic.contains(secret), "child output exposed a fake credential");
                }
            }
        }
    }
}
