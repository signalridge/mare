//! M11-REPLAY (SPEC §3.7.1 row 15): three-layer replay corpus for real provider sessions.
//!
//! 1. Keyless replay (always runs): replays recorded `opencode-go` sessions (`deepseek-v4.1-flash`
//!    and `gpt-5.6-luna` on the Responses wire; `glm-5.3-flash` and `claude-haiku-5-5` on the
//!    Anthropic wire) through `mare -p --json` against `MockServer`, splitting SSE bytes mid-UTF-8
//!    character to exercise cross-byte-boundary Chinese text, thinking blocks, long tool outputs,
//!    and session save + `--resume` recovery (including verifying prior history & thinking enter
//!    the resumed provider request).
//! 2. Re-record (`MARE_RECORD=1`): proxies `mare -p` to `https://opencode.ai/inference/go` using a
//!    key read at runtime from `OPENCODE_API_KEY` in the environment
//!    (never printed, never logged, never written to disk) and updates `tests/fixtures/replay/*.json`.
//! 3. Live check (`suite::live::replay_corpus_live_smoke_skips_without_key`, `#[ignore]`d): runs only via `just live`.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::common::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn default_status_ok() -> u16 {
    200
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum ReplayResponse {
    Sse(String),
    Detailed {
        #[serde(default = "default_status_ok")]
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
        body: String,
    },
}

impl ReplayResponse {
    fn status(&self) -> u16 {
        match self {
            Self::Sse(_) => 200,
            Self::Detailed { status, .. } => *status,
        }
    }

    fn content_type(&self) -> &str {
        match self {
            Self::Sse(_) => "text/event-stream",
            Self::Detailed { status, content_type, .. } => {
                content_type.as_deref().unwrap_or(if *status == 200 { "text/event-stream" } else { "application/json" })
            }
        }
    }

    fn body(&self) -> &str {
        match self {
            Self::Sse(body) | Self::Detailed { body, .. } => body,
        }
    }

    fn to_resp(&self) -> Resp {
        let status = self.status();
        let ct = self.content_type();
        if status == 200 && ct.eq_ignore_ascii_case("text/event-stream") {
            Resp::sse(self.body().to_string())
        } else {
            let mut r = Resp::status(status, self.body().to_string());
            r.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
            r.headers.push(("content-type".into(), ct.to_string()));
            r
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedTurn {
    responses: Vec<ReplayResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReplayCorpus {
    provider: String,
    model: String,
    route: String,
    turns: Vec<RecordedTurn>,
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/replay").join(name)
}

fn is_record_mode() -> bool {
    std::env::var("MARE_RECORD").ok().as_deref() == Some("1")
}

/// Read `OPENCODE_API_KEY` from the environment at runtime without ever printing or persisting it.
fn runtime_opencode_key() -> Option<String> {
    let k = std::env::var("OPENCODE_API_KEY").ok()?;
    let k = k.trim();
    if k.is_empty() || k == "replay-dummy-key" || k == "recording" {
        return None;
    }
    Some(k.to_string())
}

/// Finds a byte offset inside `s` that lands in the middle of a multi-byte UTF-8 sequence
/// (specifically inside a Chinese character) so `MockServer` splits the SSE stream across a
/// UTF-8 codepoint boundary.
fn mid_utf8_split_offset(s: &str) -> Vec<usize> {
    for (idx, ch) in s.char_indices() {
        if !ch.is_ascii() && ch.len_utf8() >= 3 && idx > 0 {
            return vec![idx + 1, idx + 2];
        }
    }
    let mid = s.len() / 2;
    if mid > 0 { vec![mid] } else { vec![] }
}

/// Prepares a deterministic workspace with a >5KB file containing multi-byte Chinese text.
fn prepare_workspace(dir: &Path) {
    let mut content = String::from("中文跨字节边界测试：你好世界，协议回放验证。\n");
    for i in 1..=140 {
        let _ = writeln!(content, "line {i:03}: 边界数据_alpha_beta_gamma_0123456789abcdef");
    }
    std::fs::write(dir.join("corpus.txt"), content).unwrap();
}

fn write_opencode_config(env: &TestEnv, base_url: &str, route: &str, compact_enabled: bool) {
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

/// Runs a local HTTP recording proxy to `https://opencode.ai/inference/go` when `MARE_RECORD=1`.
async fn start_recording_proxy(key: String) -> (String, Arc<Mutex<Vec<ReplayResponse>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let recorded = Arc::new(Mutex::new(Vec::<ReplayResponse>::new()));
    let recorded_ref = recorded.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let key = key.clone();
            let rec = recorded_ref.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head_end, len) = loop {
                    let Ok(n) = sock.read(&mut tmp).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let Ok(n) = sock.read(&mut tmp).await else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let session_hdr = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("x-opencode-session").then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();
                let req_body = buf[head_end..].to_vec();
                let url = format!("https://opencode.ai/inference/go{path}");

                let (status, content_type, resp_body) = tokio::task::spawn_blocking(move || {
                    let mut cmd = Command::new("curl");
                    cmd.args([
                        "-sS",
                        "-N",
                        "--no-buffer",
                        "-w",
                        "\n__MARE_STATUS__:%{http_code}\n__MARE_CT__:%{content_type}",
                        "-X",
                        "POST",
                        &url,
                    ])
                    .args(["-H", "Content-Type: application/json", "-H", "Accept: text/event-stream"])
                    .args(["-K", "-"]);
                    if !session_hdr.is_empty() {
                        cmd.args(["-H", &format!("x-opencode-session: {session_hdr}")]);
                    }
                    let tmp_body = tempfile::NamedTempFile::new().unwrap();
                    std::fs::write(tmp_body.path(), &req_body).unwrap();
                    cmd.arg("--data-binary").arg(format!("@{}", tmp_body.path().display()));
                    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
                    let mut child = cmd.spawn().unwrap();
                    if let Some(mut stdin) = child.stdin.take() {
                        // Pass key via curl stdin config so it never appears in process args.
                        let _ = writeln!(stdin, "header = \"Authorization: Bearer {key}\"");
                    }
                    let out = child.wait_with_output().unwrap();
                    let full = String::from_utf8_lossy(&out.stdout).to_string();
                    if let Some((rest, ct_str)) = full.rsplit_once("\n__MARE_CT__:")
                        && let Some((body, code_str)) = rest.rsplit_once("\n__MARE_STATUS__:")
                    {
                        let code: u16 = code_str.trim().parse().unwrap_or(502);
                        let ct = ct_str.trim();
                        let ct = if ct.is_empty() { "text/event-stream" } else { ct };
                        (code, ct.to_string(), body.to_string())
                    } else {
                        (502, "text/plain".to_string(), full)
                    }
                })
                .await
                .unwrap();

                let entry = if status == 200 && content_type.to_ascii_lowercase().starts_with("text/event-stream") {
                    ReplayResponse::Sse(resp_body.clone())
                } else {
                    ReplayResponse::Detailed {
                        status,
                        content_type: Some(content_type.clone()),
                        body: resp_body.clone(),
                    }
                };
                rec.lock().unwrap().push(entry);
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n{resp_body}"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (base, recorded)
}

fn find_session_file(home: &Path, session_id: &str) -> Option<PathBuf> {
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

fn value_text(v: &Value) -> String {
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

fn verify_resume_request_history(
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

fn redact_key(s: &str, key: &str) -> String {
    if key.is_empty() { s.to_string() } else { s.replace(key, "[REDACTED]") }
}

const HEADLESS_TURN_TIMEOUT: Duration = Duration::from_secs(180);
const RPC_COMPACT_TIMEOUT: Duration = Duration::from_secs(120);
const STDERR_DRAIN_TAIL_BYTES: usize = 64 * 1024;

fn spawn_pipe_drain<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut pipe: R,
    max_bytes: Option<usize>,
) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match pipe.read(&mut tmp).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(cap) = max_bytes
                        && buf.len() > cap
                    {
                        let excess = buf.len() - cap;
                        buf.drain(..excess);
                    }
                }
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    })
}

async fn run_headless_turn_async(
    home: PathBuf,
    cwd: PathBuf,
    model_ref: String,
    prompt: String,
    resume: Option<PathBuf>,
    api_key: String,
) -> (Vec<Value>, String) {
    // replay and MARE_RECORD=1 both talk to a local server (the recorder proxies in-process)
    let mut std_cmd = mare_cmd();
    std_cmd.args(["-p", "--json", "--permission", "auto", "--model", &model_ref, "--effort", "high"]);
    if let Some(p) = resume.as_deref() {
        std_cmd.args(["--resume", &p.to_string_lossy()]);
    }
    std_cmd
        .arg(&prompt)
        .current_dir(&cwd)
        .env("MARE_HOME", &home)
        .env("OPENCODE_API_KEY", &api_key)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let stdout_task = spawn_pipe_drain(child.stdout.take().unwrap(), None);
    let stderr_task = spawn_pipe_drain(child.stderr.take().unwrap(), Some(STDERR_DRAIN_TAIL_BYTES));
    let status = tokio::time::timeout(HEADLESS_TURN_TIMEOUT, child.wait())
        .await
        .unwrap_or_else(|_| panic!("mare -p timed out after {HEADLESS_TURN_TIMEOUT:?}"))
        .unwrap();

    let stdout = stdout_task.await.unwrap();
    let stderr = redact_key(&stderr_task.await.unwrap(), &api_key);
    assert!(status.success(), "mare -p failed (status={status}):\nstderr:\n{stderr}\nstdout:\n{stdout}");
    let events: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSON line ({e}): {l}")))
        .collect();
    (events, stdout)
}

async fn read_rpc_reply_with_deadline<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_id: i64,
    deadline: tokio::time::Instant,
) -> Result<Value, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = tokio::time::timeout_at(deadline, reader.read_line(&mut line))
            .await
            .map_err(|_| format!("timed out waiting for RPC reply id={expected_id}"))?
            .map_err(|e| format!("error reading RPC stdout waiting for id={expected_id}: {e}"))?;
        if n == 0 {
            return Err(format!("mare --rpc closed stdout waiting for id={expected_id}"));
        }
        if line.trim().is_empty() {
            continue;
        }
        let frame: Value = serde_json::from_str(&line).map_err(|e| format!("invalid RPC JSON line ({e}): {line}"))?;
        if frame.get("id").and_then(|v| v.as_i64()) == Some(expected_id) {
            return Ok(frame);
        }
    }
}

async fn run_rpc_compact_async(home: PathBuf, cwd: PathBuf, model_ref: String, sess_path: PathBuf, api_key: String) {
    let mut std_cmd = mare_cmd();
    std_cmd
        .args([
            "--rpc",
            "--permission",
            "auto",
            "--model",
            &model_ref,
            "--effort",
            "high",
            "--resume",
            &sess_path.to_string_lossy(),
        ])
        .current_dir(&cwd)
        .env("MARE_HOME", &home)
        .env("OPENCODE_API_KEY", &api_key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let stderr_task = spawn_pipe_drain(child.stderr.take().unwrap(), Some(STDERR_DRAIN_TAIL_BYTES));
    let deadline = tokio::time::Instant::now() + RPC_COMPACT_TIMEOUT;

    let run_result: Result<std::process::ExitStatus, String> = async {
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .map_err(|e| format!("failed writing initialize: {e}"))?;
        stdin.flush().await.map_err(|e| format!("failed flushing initialize: {e}"))?;
        let init_reply = read_rpc_reply_with_deadline(&mut reader, 1, deadline).await?;
        if init_reply.get("error").is_some() {
            return Err(format!("RPC initialize returned error: {init_reply}"));
        }

        stdin
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"compact\",\"params\":{\"instructions\":\"Preserve the summary of corpus.txt.\"}}\n",
            )
            .await
            .map_err(|e| format!("failed writing compact: {e}"))?;
        stdin.flush().await.map_err(|e| format!("failed flushing compact: {e}"))?;
        let compact_reply = read_rpc_reply_with_deadline(&mut reader, 2, deadline).await?;
        if compact_reply.get("error").is_some() {
            return Err(format!("RPC compact returned error: {compact_reply}"));
        }
        if compact_reply.pointer("/result/ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(format!("RPC compact did not succeed: {compact_reply}"));
        }

        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"shutdown\",\"params\":{}}\n")
            .await
            .map_err(|e| format!("failed writing shutdown: {e}"))?;
        stdin.flush().await.map_err(|e| format!("failed flushing shutdown: {e}"))?;
        let _ = read_rpc_reply_with_deadline(&mut reader, 3, deadline).await?;
        drop(stdin);
        drop(reader);

        tokio::time::timeout_at(deadline, child.wait())
            .await
            .map_err(|_| format!("mare --rpc compact wait timed out after {RPC_COMPACT_TIMEOUT:?}"))?
            .map_err(|e| format!("failed waiting on mare --rpc compact: {e}"))
    }
    .await;

    let (status, raw_stderr) = match run_result {
        Ok(status) => {
            let stderr = stderr_task.await.unwrap_or_else(|e| panic!("failed joining stderr drain task: {e}"));
            (status, stderr)
        }
        Err(err) => {
            let _ = child.kill().await;
            let stderr_tail = tokio::time::timeout(Duration::from_secs(1), stderr_task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let stderr = redact_key(&stderr_tail, &api_key);
            panic!("{err}\nstderr:\n{stderr}");
        }
    };
    let stderr = redact_key(&raw_stderr, &api_key);
    assert!(status.success(), "mare --rpc compact failed (status={status}):\nstderr:\n{stderr}");
}

async fn run_replay_case(
    fixture_name: &str,
    model: &str,
    route: &str,
    route_prefix: &str,
    expect_thinking_on_resume: bool,
) {
    let path = fixture_path(fixture_name);
    run_replay_case_from_path(&path, model, route, route_prefix, expect_thinking_on_resume).await;
}

async fn run_replay_case_from_path(
    path: &Path,
    model: &str,
    route: &str,
    route_prefix: &str,
    expect_thinking_on_resume: bool,
) {
    let env = TestEnv::new().await;
    prepare_workspace(&env.cwd);

    let prompt_turn1 =
        "请使用 read 工具读取相对路径 corpus.txt（不要传绝对路径），简短用中文总结其中包含的中文测试句和最后一行行号。";
    let prompt_turn2 = "请用中文简短确认会话已恢复。";

    if is_record_mode() {
        let key = runtime_opencode_key().expect("MARE_RECORD=1 requires OPENCODE_API_KEY in the environment");
        let (proxy_base, recorded) = start_recording_proxy(key.clone()).await;
        write_opencode_config(&env, &proxy_base, route, false);

        let model_ref = format!("opencode-go/{model}");
        let (events1, _) = run_headless_turn_async(
            env.home.path().to_path_buf(),
            env.cwd.clone(),
            model_ref.clone(),
            prompt_turn1.to_string(),
            None,
            "recording".to_string(),
        )
        .await;
        let sid = events1
            .iter()
            .find(|e| e["type"] == "session")
            .and_then(|e| e["data"]["id"].as_str())
            .expect("session event")
            .to_string();
        let sess_path = find_session_file(env.home.path(), &sid).expect("saved session file");
        let turn1_responses = std::mem::take(&mut *recorded.lock().unwrap());
        assert!(!turn1_responses.is_empty(), "recorded turn 1 must have at least one response");

        let (_events2, _) = run_headless_turn_async(
            env.home.path().to_path_buf(),
            env.cwd.clone(),
            model_ref,
            prompt_turn2.to_string(),
            Some(sess_path),
            "recording".to_string(),
        )
        .await;
        let turn2_responses = std::mem::take(&mut *recorded.lock().unwrap());
        assert!(!turn2_responses.is_empty(), "recorded turn 2 must have at least one response");

        let corpus = ReplayCorpus {
            provider: "opencode-go".to_string(),
            model: model.to_string(),
            route: route.to_string(),
            turns: vec![RecordedTurn { responses: turn1_responses }, RecordedTurn { responses: turn2_responses }],
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_string_pretty(&corpus).unwrap() + "\n").unwrap();
        return;
    }

    let raw =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("missing replay fixture {}: {e}", path.display()));
    let corpus: ReplayCorpus = serde_json::from_str(&raw).unwrap();
    assert_eq!(corpus.model, model);
    assert!(
        corpus.turns.len() == 2 || corpus.turns.len() == 3,
        "expected 2 or 3 recorded turns (initial, [compact], resume), got {}",
        corpus.turns.len()
    );
    let has_compact = corpus.turns.len() == 3;

    let server = MockServer::start().await;
    let mut all_resps = Vec::new();
    for (ti, turn) in corpus.turns.iter().enumerate() {
        for (ri, resp) in turn.responses.iter().enumerate() {
            let mut r = resp.to_resp();
            // Split the final text/thinking response mid-UTF-8 character to verify cross-byte
            // boundary streaming in mare's SSE parser.
            if ti == 0 && ri + 1 == turn.responses.len() && resp.status() == 200 {
                let splits = mid_utf8_split_offset(resp.body());
                if !splits.is_empty() {
                    r = r.chunked(splits, 0);
                }
            }
            all_resps.push(r);
        }
    }
    server.route(route_prefix, all_resps);
    write_opencode_config(&env, &server.base, route, has_compact);

    let model_ref = format!("opencode-go/{model}");
    let (events1, stdout1) = run_headless_turn_async(
        env.home.path().to_path_buf(),
        env.cwd.clone(),
        model_ref.clone(),
        prompt_turn1.to_string(),
        None,
        "replay-dummy-key".to_string(),
    )
    .await;
    assert!(!stdout1.contains('\u{FFFD}'), "UTF-8 replacement char found in turn 1 output: {stdout1}");

    let settled1 =
        events1.iter().rfind(|e| e["type"] == "settled").unwrap_or_else(|| panic!("missing settled event: {stdout1}"));
    assert_ne!(settled1["data"]["reason"], "error", "turn 1 errored: {settled1}");

    let text1 = settled1["data"]["text"].as_str().expect("settled text");
    assert!(!text1.is_empty() && !text1.is_ascii(), "expected Chinese text in turn 1 output: {text1}");

    // Verify tool execution happened (turn 1 had >1 provider request: tool call -> tool result -> final)
    assert!(
        server.count(route_prefix) >= 2,
        "expected tool call round-trip (>=2 requests), got {}",
        server.count(route_prefix)
    );
    let reqs = server.requests();
    assert!(
        reqs.iter().any(|r| r.body.contains("中文跨字节边界测试")),
        "expected long Chinese tool output from corpus.txt to be sent back to provider"
    );

    // Verify session was saved on disk with thinking + tool_call and can be resumed
    let sid = events1
        .iter()
        .find(|e| e["type"] == "session")
        .and_then(|e| e["data"]["id"].as_str())
        .expect("session event")
        .to_string();
    let sess_path = find_session_file(env.home.path(), &sid).expect("saved session .jsonl file");
    let sess_text = std::fs::read_to_string(&sess_path).unwrap();
    assert!(sess_text.contains("corpus.txt"), "saved session must persist the turn history");
    let sess_entries: Vec<Value> = sess_text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let has_tool_call = sess_entries.iter().any(|e| {
        e["message"]["role"] == "assistant"
            && e["message"]["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_call" && b["name"] == "read"))
    });
    assert!(has_tool_call, "expected read tool_call in saved session: {sess_text}");

    let turn1_req_count = server.count(route_prefix);
    let mut compact_summary = None;
    if has_compact {
        run_rpc_compact_async(
            env.home.path().to_path_buf(),
            env.cwd.clone(),
            model_ref.clone(),
            sess_path.clone(),
            "replay-dummy-key".to_string(),
        )
        .await;
        let after_compact_count = server.count(route_prefix);
        assert!(
            after_compact_count > turn1_req_count,
            "expected compaction to consume recorded response (before={turn1_req_count}, after={after_compact_count})"
        );
        let post_compact_sess = std::fs::read_to_string(&sess_path).unwrap();
        let compact_entry = post_compact_sess
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|e| e["type"] == "compaction")
            .unwrap_or_else(|| panic!("expected compaction entry in saved session: {post_compact_sess}"));
        compact_summary = compact_entry["summary"].as_str().map(str::to_string);
        assert!(
            compact_summary.as_deref().is_some_and(|s| !s.is_empty()),
            "expected non-empty compaction summary in saved session: {compact_entry}"
        );
    }
    let before_resume_req_count = server.count(route_prefix);

    let (events2, stdout2) = run_headless_turn_async(
        env.home.path().to_path_buf(),
        env.cwd.clone(),
        model_ref,
        prompt_turn2.to_string(),
        Some(sess_path.clone()),
        "replay-dummy-key".to_string(),
    )
    .await;
    assert!(!stdout2.contains('\u{FFFD}'), "UTF-8 replacement char found in resumed turn: {stdout2}");
    let settled2 = events2
        .iter()
        .rfind(|e| e["type"] == "settled")
        .unwrap_or_else(|| panic!("missing settled event on resume: {stdout2}"));
    assert_ne!(settled2["data"]["reason"], "error", "resumed turn errored: {settled2}");
    let text2 = settled2["data"]["text"].as_str().expect("resumed settled text");
    assert!(!text2.is_empty(), "expected non-empty resumed text: {settled2}");

    // Verify that --resume actually sent prior conversation history (either uncompacted turn 1
    // history or the compaction summary) + turn 2 prompt into the model request.
    let all_reqs = server.requests();
    let resume_reqs: Vec<_> =
        all_reqs.iter().filter(|r| r.path.starts_with(route_prefix)).skip(before_resume_req_count).collect();
    assert!(!resume_reqs.is_empty(), "expected at least one provider request on --resume");
    let resume_body_raw = &resume_reqs[0].body;
    let resume_body: Value = serde_json::from_str(resume_body_raw)
        .unwrap_or_else(|e| panic!("invalid JSON in resumed request ({e}): {resume_body_raw}"));
    if let Some(summary) = compact_summary.as_deref() {
        let body_text = value_text(&resume_body);
        assert!(body_text.contains(prompt_turn2), "resumed request missing turn 2 prompt: {resume_body_raw}");
        assert!(
            body_text.contains(summary),
            "resumed request missing compaction summary ({summary:?}): {resume_body_raw}"
        );
    } else {
        verify_resume_request_history(
            route,
            &resume_body,
            prompt_turn1,
            prompt_turn2,
            text1,
            expect_thinking_on_resume,
        )
        .unwrap_or_else(|err| panic!("resume request history check failed ({route}): {err}\n{resume_body_raw}"));
    }

    let full_sess_text = std::fs::read_to_string(&sess_path).unwrap();
    let full_entries: Vec<Value> = full_sess_text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let has_thinking = full_entries.iter().any(|e| {
        e["message"]["role"] == "assistant"
            && e["message"]["content"].as_array().is_some_and(|c| c.iter().any(|b| b["type"] == "thinking"))
    });
    assert!(has_thinking, "expected thinking block in saved session across turns: {full_sess_text}");
}

#[tokio::test]
async fn replay_corpus_opencode_go_deepseek_v4_1_flash() {
    local(run_replay_case(
        "opencode-go-deepseek-v4.1-flash.json",
        "deepseek-v4.1-flash",
        "responses",
        "/openai/v1",
        true,
    ))
    .await;
}

#[tokio::test]
async fn replay_corpus_opencode_go_glm_5_3_flash() {
    local(run_replay_case("opencode-go-glm-5.3-flash.json", "glm-5.3-flash", "anthropic", "/anthropic", false)).await;
}

#[tokio::test]
async fn replay_corpus_opencode_go_claude_haiku_5_5() {
    local(run_replay_case("opencode-go-claude-haiku-5-5.json", "claude-haiku-5-5", "anthropic", "/anthropic", true))
        .await;
}

#[tokio::test]
async fn replay_corpus_opencode_go_gpt_5_6_luna() {
    local(run_replay_case("opencode-go-gpt-5.6-luna.json", "gpt-5.6-luna", "responses", "/openai/v1", true)).await;
}

/// Replays an external corpus JSON when `MARE_REPLAY_CORPUS_PATH` is set (e.g. from `record_opencode_go.py --self-test`).
#[tokio::test]
async fn replay_corpus_from_env_path() {
    let Ok(raw_path) = std::env::var("MARE_REPLAY_CORPUS_PATH") else {
        return;
    };
    let path = PathBuf::from(raw_path);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing MARE_REPLAY_CORPUS_PATH {}: {e}", path.display()));
    let corpus: ReplayCorpus = serde_json::from_str(&raw).unwrap();
    let route_prefix = match corpus.route.as_str() {
        "anthropic" => "/anthropic",
        "responses" | "openai-completions" => "/openai/v1",
        other => panic!("unexpected route in MARE_REPLAY_CORPUS_PATH: {other}"),
    };
    local(run_replay_case_from_path(&path, &corpus.model, &corpus.route, route_prefix, false)).await;
}

/// Regression for `SESSION-WRITE`: a prompt whose multi-byte Chinese character crosses byte 2000
/// (`changes.lua:80`) must persist cleanly to the session `.jsonl` without UTF-8 byte-slice corruption.
#[tokio::test]
async fn replay_corpus_multibyte_prompt_crossing_2000_bytes() {
    local(async {
        let raw = std::fs::read_to_string(fixture_path("opencode-go-glm-5.3-flash.json")).unwrap();
        let corpus: ReplayCorpus = serde_json::from_str(&raw).unwrap();
        let server = MockServer::start().await;
        let resps: Vec<Resp> = corpus.turns[1].responses.iter().map(ReplayResponse::to_resp).collect();
        server.route("/anthropic", resps);

        let env = TestEnv::new().await;
        write_opencode_config(&env, &server.base, "anthropic", false);

        let prompt = format!("{}中 请简短确认。", "a".repeat(1999));
        let (events, stdout) = run_headless_turn_async(
            env.home.path().to_path_buf(),
            env.cwd.clone(),
            "opencode-go/glm-5.3-flash".to_string(),
            prompt.clone(),
            None,
            "replay-dummy-key".to_string(),
        )
        .await;
        assert!(!stdout.contains('\u{FFFD}'), "UTF-8 replacement char found: {stdout}");
        let settled = events.iter().rfind(|e| e["type"] == "settled").expect("settled event");
        assert_ne!(settled["data"]["reason"], "error", "{settled}");

        let sid = events
            .iter()
            .find(|e| e["type"] == "session")
            .and_then(|e| e["data"]["id"].as_str())
            .expect("session event");
        let sess_path = find_session_file(env.home.path(), sid).expect("saved session .jsonl file");
        let sess_text = std::fs::read_to_string(&sess_path).unwrap();
        let entries: Vec<Value> = sess_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid session JSONL line: {e}: {l}")))
            .collect();

        let changes_turn = entries
            .iter()
            .find(|e| e["type"] == "custom" && e["kind"] == "changes/turn")
            .expect("saved session must contain changes/turn entry");
        let turn_text = changes_turn["data"]["text"].as_str().expect("changes/turn data.text string");
        assert!(!turn_text.contains('\u{FFFD}'), "UTF-8 replacement char found in changes/turn text: {turn_text}");
        assert_eq!(
            turn_text,
            "a".repeat(1999),
            "changes/turn text must truncate cleanly at byte 1999 before '中' (changes.lua:80 -> mare.text.cut(..., 2000))"
        );

        let user_text = entries
            .iter()
            .find(|e| e["type"] == "message" && e["message"]["role"] == "user")
            .and_then(|e| e["message"]["content"].as_array())
            .and_then(|blocks| blocks.iter().find(|b| b["type"] == "text"))
            .and_then(|b| b["text"].as_str())
            .expect("saved session must contain user message text");
        assert!(!user_text.contains('\u{FFFD}'), "UTF-8 replacement char found in user message text: {user_text}");
        assert_eq!(user_text, prompt, "user message text must preserve full multibyte prompt");
    })
    .await;
}

#[test]
fn replay_resume_history_check_rejects_omitted_tool_history() {
    let p1 = "read corpus.txt";
    let p2 = "confirm resumed";
    let reply = "summarized corpus";

    // Anthropic: missing tool_use or mismatched tool_use_id must fail; complete history passes.
    let anthropic_ok = serde_json::json!({
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": p1 }] },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "t", "signature": "sig-1" },
                { "type": "tool_use", "id": "call_1", "name": "read", "input": { "path": "corpus.txt" } }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "call_1", "content": "中文跨字节边界测试", "is_error": false }
            ]},
            { "role": "assistant", "content": [{ "type": "text", "text": reply }] },
            { "role": "user", "content": [{ "type": "text", "text": p2 }] }
        ]
    });
    assert!(verify_resume_request_history("anthropic", &anthropic_ok, p1, p2, reply, true).is_ok());

    let anthropic_no_tool = serde_json::json!({
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": p1 }] },
            { "role": "assistant", "content": [{ "type": "text", "text": reply }] },
            { "role": "user", "content": [{ "type": "text", "text": p2 }] }
        ]
    });
    assert!(verify_resume_request_history("anthropic", &anthropic_no_tool, p1, p2, reply, false).is_err());

    let anthropic_mismatched_id = serde_json::json!({
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": p1 }] },
            { "role": "assistant", "content": [
                { "type": "tool_use", "id": "call_1", "name": "read", "input": { "path": "corpus.txt" } }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "call_other", "content": "中文跨字节边界测试" }
            ]},
            { "role": "assistant", "content": [{ "type": "text", "text": reply }] },
            { "role": "user", "content": [{ "type": "text", "text": p2 }] }
        ]
    });
    assert!(verify_resume_request_history("anthropic", &anthropic_mismatched_id, p1, p2, reply, false).is_err());

    // Responses: missing function_call_output or reasoning must fail; complete history passes.
    let responses_ok = serde_json::json!({
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": p1 }] },
            { "type": "reasoning", "id": "rs_1" },
            { "type": "function_call", "call_id": "fc_1", "name": "read", "arguments": "{\"path\":\"corpus.txt\"}" },
            { "type": "function_call_output", "call_id": "fc_1", "output": "中文跨字节边界测试" },
            { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": reply }] },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": p2 }] }
        ]
    });
    assert!(verify_resume_request_history("responses", &responses_ok, p1, p2, reply, true).is_ok());

    let responses_no_output = serde_json::json!({
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": p1 }] },
            { "type": "function_call", "call_id": "fc_1", "name": "read", "arguments": "{\"path\":\"corpus.txt\"}" },
            { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": reply }] },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": p2 }] }
        ]
    });
    assert!(verify_resume_request_history("responses", &responses_no_output, p1, p2, reply, false).is_err());

    // OpenAI completions: missing tool result must fail; complete history passes.
    let completions_ok = serde_json::json!({
        "messages": [
            { "role": "user", "content": p1 },
            { "role": "assistant", "tool_calls": [{ "id": "tc_1", "function": { "name": "read", "arguments": "{\"path\":\"corpus.txt\"}" } }] },
            { "role": "tool", "tool_call_id": "tc_1", "content": "中文跨字节边界测试" },
            { "role": "assistant", "content": reply },
            { "role": "user", "content": p2 }
        ]
    });
    assert!(verify_resume_request_history("openai-completions", &completions_ok, p1, p2, reply, false).is_ok());

    let completions_no_tool = serde_json::json!({
        "messages": [
            { "role": "user", "content": p1 },
            { "role": "assistant", "content": reply },
            { "role": "user", "content": p2 }
        ]
    });
    assert!(verify_resume_request_history("openai-completions", &completions_no_tool, p1, p2, reply, false).is_err());
}

#[tokio::test]
async fn replay_rpc_reply_deadline_bounds_hung_and_chatty_streams() {
    local(async {
        let (_writer, reader_half) = tokio::io::duplex(256);
        let mut reader = BufReader::new(reader_half);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        let err = read_rpc_reply_with_deadline(&mut reader, 1, deadline).await.unwrap_err();
        assert!(err.contains("timed out"), "expected timeout error, got: {err}");

        let (mut writer, reader_half) = tokio::io::duplex(1024);
        let writer_task = tokio::spawn(async move {
            loop {
                if writer.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"event\",\"params\":{}}\n").await.is_err() {
                    break;
                }
                // sleep-ok: paces an endless event trickle so the read must hit its deadline, not EOF
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let mut reader = BufReader::new(reader_half);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(120);
        let err = read_rpc_reply_with_deadline(&mut reader, 42, deadline).await.unwrap_err();
        assert!(err.contains("timed out"), "expected timeout error on chatty stream, got: {err}");
        writer_task.abort();
    })
    .await;
}

#[tokio::test]
async fn replay_response_preserves_http_status_and_content_type() {
    local(async {
        let json = r#"{
            "provider": "opencode-go",
            "model": "glm-5.3-flash",
            "route": "anthropic",
            "turns": [
                {
                    "responses": [
                        { "status": 429, "content_type": "application/json", "body": "{\"error\":{\"message\":\"rate limited\"}}" },
                        { "status": 503, "body": "service unavailable" },
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    ]
                }
            ]
        }"#;
        let corpus: ReplayCorpus = serde_json::from_str(json).unwrap();
        let resps = &corpus.turns[0].responses;
        assert_eq!(resps[0].status(), 429);
        assert_eq!(resps[0].content_type(), "application/json");
        assert_eq!(resps[1].status(), 503);
        assert_eq!(resps[1].content_type(), "application/json");
        assert_eq!(resps[2].status(), 200);
        assert_eq!(resps[2].content_type(), "text/event-stream");

        let r0 = resps[0].to_resp();
        assert_eq!(r0.status, 429);
        assert!(r0.headers.iter().any(|(k, v)| k == "content-type" && v == "application/json"));
        let r2 = resps[2].to_resp();
        assert_eq!(r2.status, 200);
        assert!(r2.headers.iter().any(|(k, v)| k == "content-type" && v == "text/event-stream"));

        // Verify MockServer + mare retry end-to-end with a 429 before 200 SSE.
        let raw = std::fs::read_to_string(fixture_path("opencode-go-glm-5.3-flash.json")).unwrap();
        let fixture: ReplayCorpus = serde_json::from_str(&raw).unwrap();
        let mut mock_resps = vec![resps[0].to_resp()];
        mock_resps.extend(fixture.turns[1].responses.iter().map(ReplayResponse::to_resp));

        let server = MockServer::start().await;
        server.route("/anthropic", mock_resps);
        let env = TestEnv::new().await;
        write_opencode_config(&env, &server.base, "anthropic", false);

        let (events, _) = run_headless_turn_async(
            env.home.path().to_path_buf(),
            env.cwd.clone(),
            "opencode-go/glm-5.3-flash".to_string(),
            "请简短确认。".to_string(),
            None,
            "replay-dummy-key".to_string(),
        )
        .await;
        let settled = events.iter().rfind(|e| e["type"] == "settled").expect("settled event");
        assert_ne!(settled["data"]["reason"], "error", "{settled}");
        assert!(server.count("/anthropic") >= 2, "expected 429 retry + 200 SSE");
    })
    .await;
}

#[tokio::test]
async fn replay_rpc_concurrent_stderr_drain_does_not_deadlock() {
    local(async {
        let mut std_cmd = Command::new("python3");
        std_cmd
            .arg("-c")
            .arg(
                "import sys\n\
                 sys.stderr.write('x' * 262144)\n\
                 sys.stderr.flush()\n\
                 line = sys.stdin.readline()\n\
                 sys.stdout.write('{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\\n')\n\
                 sys.stdout.flush()\n",
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut cmd = tokio::process::Command::from(std_cmd);
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let stderr_task = spawn_pipe_drain(child.stderr.take().unwrap(), Some(STDERR_DRAIN_TAIL_BYTES));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n").await.unwrap();
        stdin.flush().await.unwrap();
        let reply = read_rpc_reply_with_deadline(&mut reader, 1, deadline).await.unwrap();
        assert_eq!(reply["result"]["ok"], true);
        drop(stdin);
        drop(reader);

        let status = tokio::time::timeout_at(deadline, child.wait()).await.unwrap().unwrap();
        assert!(status.success());
        let stderr_tail = stderr_task.await.unwrap();
        assert_eq!(stderr_tail.len(), STDERR_DRAIN_TAIL_BYTES);
    })
    .await;
}
