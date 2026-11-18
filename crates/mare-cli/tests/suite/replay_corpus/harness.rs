use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::common::cassette::Cassette;
use crate::common::*;
use serde_json::Value;

pub(super) fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cassettes/mare-record").join(name)
}

/// The recorded interactions of one session phase, as `MockServer` responses.
pub(super) fn phase(c: &Cassette, name: &str) -> Vec<Resp> {
    let phases = c.metadata["phases"].as_array().expect("metadata.phases");
    assert_eq!(phases.len(), c.interactions.len(), "cassette {}: one phase per interaction", c.name());
    let out: Vec<Resp> = c
        .interactions
        .iter()
        .zip(phases)
        .filter(|(_, p)| p.as_str() == Some(name))
        .map(|(it, _)| it.response.to_resp())
        .collect();
    assert!(!out.is_empty(), "cassette {}: no {name} interactions", c.name());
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
                .ok_or_else(|| {
                    format!("anthropic resume request missing matching tool_result for call_id={call_id}")
                })?;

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
                .ok_or_else(|| {
                    format!("responses resume request missing matching function_call_output for call_id={call_id}")
                })?;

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
                .ok_or_else(|| {
                    format!("openai-completions resume request missing matching tool result for call_id={call_id}")
                })?;

            let has_reply = msgs.iter().enumerate().any(|(i, m)| {
                i > tr_idx && i < u2_idx && m["role"] == "assistant" && value_text(&m["content"]).contains(text1)
            });
            if !has_reply {
                return Err("openai-completions resume request missing turn 1 assistant reply".to_string());
            }
            Ok(())
        }
        other => Err(format!("unexpected route {other}")),
    }
}

pub(super) fn redact_key(s: &str, key: &str) -> String {
    if key.is_empty() { s.to_string() } else { s.replace(key, "[REDACTED]") }
}
