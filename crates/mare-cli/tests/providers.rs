//! Offline replay of recorded SSE fixtures through each provider plugin (no tokens burned).

use std::sync::{Arc, Mutex};

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Requests = Arc<Mutex<Vec<(String, String)>>>;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// Tiny HTTP server: routes by path prefix to a fixture, records (path, body).
async fn serve(reqs: Requests) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let reqs = reqs.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                // read headers, then content-length bytes of body
                let (head_end, len) = loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                let name = if path.starts_with("/openai/") {
                    "openai-responses.sse"
                } else if path.starts_with("/anthropic/") {
                    "anthropic.sse"
                } else if path.starts_with("/compat/") {
                    "openai-compat.sse"
                } else {
                    "google.sse"
                };
                reqs.lock().unwrap().push((path, body));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{}",
                    fixture(name)
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    port
}

const CHUNK: &str = r#"
local ref = ...
local names = {}
for _, p in pairs(LLM:providers(nil)) do names[#names + 1] = p.name end
local m = assert(LLM:resolve(nil, ref), "unknown model " .. ref .. " providers: " .. table.concat(names, ","))
local history = {
  { role = "user", content = { { type = "text", text = "hi" } } },
  { role = "assistant", provider = "other", content = {
      { type = "text", text = "ok" },
      { type = "tool_call", id = "call_0", name = "read", arguments = { path = "a.txt" } } } },
  { role = "tool_result", tool_call_id = "call_0", tool_name = "read", content = { { type = "text", text = "FILE-A-CONTENT" } } },
  { role = "user", content = { { type = "text", text = "now read main" } } },
}
local events = {}
local msg = LLM:stream(nil, {
  model = m, system = "SYSTEM-PROMPT", messages = history, effort = "high",
  tools = { { name = "read", description = "Read a file", parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } } } },
}, function(ev) events[#events + 1] = ev.type end)
msg.events = events
return msg
"#;

#[tokio::test]
async fn providers_replay_fixtures() {
    // Lua is !Send: everything touching the VM runs on a LocalSet (actor model)
    tokio::task::LocalSet::new().run_until(providers_replay_fixtures_inner()).await
}

async fn providers_replay_fixtures_inner() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: single test in this binary; set before any threads read the env.
    unsafe {
        std::env::set_var("MARE_HOME", home.path());
        std::env::set_var("OPENAI_API_KEY", "test-openai");
        std::env::set_var("ANTHROPIC_API_KEY", "test-anthropic");
        std::env::set_var("DEEPSEEK_API_KEY", "test-deepseek");
        std::env::set_var("GEMINI_API_KEY", "test-google");
    }
    let reqs: Requests = Arc::default();
    let port = serve(reqs.clone()).await;
    let base = format!("http://127.0.0.1:{port}");
    let config = serde_json::json!({
        "plugins": {
            "provider-openai": { "base_url": format!("{base}/openai") },
            "provider-anthropic": { "base_url": format!("{base}/anthropic") },
            "provider-openai-compat": { "endpoints": { "deepseek": { "base_url": format!("{base}/compat") } } },
            "provider-google": { "base_url": format!("{base}/google") },
        }
    });
    let host = Host::new(HostOptions {
        cwd: home.path().to_path_buf(),
        mode: Mode::Print,
        config,
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({ "no_session": true }),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    assert!(host.kernel.problems().is_empty(), "plugin problems: {:?}", host.kernel.problems());
    let lua = host.lua();
    lua.globals().set("LLM", host.service_table("llm").expect("llm service")).unwrap();
    let f = lua.load(CHUNK).into_function().unwrap();

    // (model ref, expected cache_write, path marker, request body markers)
    let cases = [
        (
            "openai/gpt-6.1-terra",
            0,
            "/openai/responses",
            vec!["\"instructions\":\"SYSTEM-PROMPT\"", "function_call_output", "FILE-A-CONTENT"],
        ),
        (
            "anthropic/claude-sonnet-5-5",
            5,
            "/anthropic/v1/messages",
            vec!["cache_control", "tool_result", "FILE-A-CONTENT"],
        ),
        (
            "deepseek/deepseek-reasoner",
            0,
            "/compat/chat/completions",
            vec!["stream_options", "\"role\":\"tool\"", "FILE-A-CONTENT"],
        ),
        (
            "google/gemini-2.5-pro",
            0,
            "/google/models/gemini-2.5-pro:streamGenerateContent",
            vec!["functionResponse", "systemInstruction", "FILE-A-CONTENT"],
        ),
    ];
    for (model, cache_write, path, markers) in cases {
        let v: mlua::Value = f.call_async(model).await.unwrap_or_else(|e| panic!("{model}: {e}"));
        let msg = mare_shared::lua::lua_to_json(lua, v).unwrap();
        assert!(msg.get("error").is_none(), "{model}: {msg}");
        let content = msg["content"].as_array().unwrap();
        let find =
            |t: &str| content.iter().find(|b| b["type"] == t).unwrap_or_else(|| panic!("{model}: no {t} in {msg}"));
        assert_eq!(find("text")["text"], "Reading it now.", "{model}");
        assert_eq!(find("thinking")["text"].as_str().unwrap().trim(), "Need to read the file.", "{model}");
        let tc = find("tool_call");
        assert_eq!(tc["name"], "read", "{model}");
        assert_eq!(tc["arguments"]["path"], "src/main.rs", "{model}");
        assert_eq!(msg["stop_reason"], "tool_use", "{model}");
        assert_eq!(msg["usage"]["input"], 100, "{model}: {}", msg["usage"]);
        assert_eq!(msg["usage"]["output"], 45, "{model}");
        assert_eq!(msg["usage"]["cache_read"], 20, "{model}");
        assert_eq!(msg["usage"]["cache_write"], cache_write, "{model}");
        let events: Vec<&str> = msg["events"].as_array().unwrap().iter().filter_map(|e| e.as_str()).collect();
        for e in ["text_delta", "thinking_delta", "tool_call_start"] {
            assert!(events.contains(&e), "{model}: missing {e} in {events:?}");
        }
        let (p, body) = reqs.lock().unwrap().last().cloned().expect("request recorded");
        assert!(p.starts_with(path), "{model}: path {p}");
        for m in markers {
            assert!(body.contains(m), "{model}: request body lacks {m}: {body}");
        }
    }
    host.shutdown().await;
}
