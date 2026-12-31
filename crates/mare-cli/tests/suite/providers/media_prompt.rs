//! C2 (prompt attachments over RPC/ACP, `/retry`, queue/steer/resume/fork/model switch) and
//! C3 (OpenAI Responses `input_audio` data URL, Chat Completions `input_audio` wav/mp3,
//! `codex_models` keeps `audio`) integration tests.
//!
//! Reference tests ported:
//! - Codex `codex-rs/core/tests/suite/scenarios_audio_file_tests.rs:283-285` (Responses `input_audio` data URL)
//! - vercel/ai `packages/openai/src/chat/convert-to-openai-chat-messages.test.ts:296-354` (chat `input_audio` wav/mpeg/mp3)

use std::process::Stdio;

use super::*;
use base64::Engine as _;

const GOOGLE_TEXT_SSE: &str = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"heard\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}\n\n";

fn tiny_wav(extra: usize) -> Vec<u8> {
    let data_len = (4 + extra) as u32;
    let riff_len = 36u32 + data_len;
    let mut b = Vec::with_capacity(44 + extra);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&riff_len.to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&8000u32.to_le_bytes());
    b.extend_from_slice(&16000u32.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    b.extend(std::iter::repeat_n(0x42u8, data_len as usize));
    b
}

fn tiny_mp3() -> Vec<u8> {
    // Minimal ID3v2 header + payload bytes (passes container mismatch checks).
    let mut b = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
    b.extend_from_slice(&[0xff, 0xfb, 0x90, 0x64, 0x00, 0x01, 0x02, 0x03]);
    b
}

fn tiny_mp4() -> Vec<u8> {
    vec![
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00, 0x00, 0x00, b'm', b'p',
        b'4', b'2', b'i', b's', b'o', b'm',
    ]
}

fn tiny_png() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .unwrap()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn gemini_parts(req: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    for c in req["contents"].as_array().into_iter().flatten() {
        for p in c["parts"].as_array().into_iter().flatten() {
            out.push(p);
        }
    }
    out
}

fn has_inline_mime(req: &Value, mime: &str) -> bool {
    gemini_parts(req).iter().any(|p| p["inlineData"]["mimeType"] == mime)
}

fn gemini_media_config(server: &MockServer) -> Value {
    let base = &server.base;
    json!({
        "model": "google/gemini-2.5-pro",
        "models": {
            "google/gemini-2.5-pro": {
                "input": ["text", "image", "audio", "video"],
                "context_window": 1000000,
                "max_output": 8192,
            },
            "google/gemini-text-only": {
                "input": ["text"],
                "context_window": 1000000,
                "max_output": 8192,
            },
        },
        "plugins": {
            "provider-google": { "base_url": format!("{base}/google") },
            "llm": { "retries": 0, "retry_base_ms": 1 },
        },
    })
}

fn spawn_rpc(home: &std::path::Path, cwd: &std::path::Path) -> RpcClient {
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--yolo"])
        .env("MARE_HOME", home)
        .env("GEMINI_API_KEY", "test-google")
        .env("OPENAI_API_KEY", "test-openai")
        .env("COMPAT_API_KEY", "test-compat")
        .current_dir(cwd)
        .stderr(Stdio::null());
    RpcClient::spawn_cmd(&mut cmd)
}

fn write_config(home: &std::path::Path, cfg: &Value) {
    let cfg_dir = home.join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let init = format!("local c = mare.json.decode({:?})\nmare.setup(c)\n", cfg.to_string());
    std::fs::write(cfg_dir.join("init.lua"), init).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_mixed_prompt_keeps_order_spills_bytes_and_retry_resends_clip() {
    let server = MockServer::start().await;
    server.route("/google", vec![Resp::sse(GOOGLE_TEXT_SSE), Resp::sse(GOOGLE_TEXT_SSE)]);
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write_config(home.path(), &gemini_media_config(&server));

    let mut rpc = spawn_rpc(home.path(), cwd.path());
    let init = rpc.call("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }));
    let sid = init["session"]["session_id"].as_str().unwrap().to_string();

    let png_b64 = b64(&tiny_png());
    let wav_b64 = b64(&tiny_wav(64));

    let res = rpc.call(
        "agent.prompt",
        json!({
            "session_id": sid,
            "input": [
                { "type": "text", "text": "FIRST-TEXT" },
                { "type": "image", "mime": "image/png", "data": png_b64 },
                { "type": "audio", "mime": "audio/wav", "data": wav_b64, "name": "clip.wav" },
            ],
        }),
    );
    assert!(res.get("error").is_none(), "{res}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while server.requests().iter().filter(|r| r.method == "POST").count() < 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "agent.prompt did not issue a model request: {:?}",
            server.requests()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let post_reqs: Vec<_> = server.requests().into_iter().filter(|r| r.method == "POST").collect();
    assert_eq!(post_reqs.len(), 1, "expected 1 POST request: {post_reqs:?}");
    let body: Value = serde_json::from_str(&post_reqs[0].body).unwrap();
    let parts = gemini_parts(&body);
    assert!(parts.len() >= 3, "expected [text, image, audio] in order: {body}");
    assert_eq!(parts[0]["text"], "FIRST-TEXT");
    assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
    assert_eq!(parts[2]["inlineData"]["mimeType"], "audio/wav");
    assert_eq!(parts[2]["inlineData"]["data"], wav_b64);

    // Session JSONL must contain spill reference, NEVER the raw audio base64.
    let s_path = rpc.call("session.list", json!({ "loaded": true }))["data"][0]["path"].as_str().unwrap().to_string();
    let journal = std::fs::read_to_string(&s_path).unwrap();
    assert!(!journal.contains(&wav_b64), "raw audio base64 must not be persisted in session JSONL");
    assert!(journal.contains("\"spill_id\""), "expected spill_id in session JSONL");

    // /retry must re-send the spill-backed clip inline.
    let retry_res = rpc.call("commands.run", json!({ "session_id": sid, "line": "/retry" }));
    assert!(retry_res.get("error").is_none(), "{retry_res}");
    while server.requests().iter().filter(|r| r.method == "POST").count() < 2 {
        assert!(std::time::Instant::now() < deadline, "/retry did not issue a second model request");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let post_reqs2: Vec<_> = server.requests().into_iter().filter(|r| r.method == "POST").collect();
    let retry_body: Value = serde_json::from_str(&post_reqs2[1].body).unwrap();
    assert!(has_inline_mime(&retry_body, "audio/wav"), "/retry dropped audio clip: {retry_body}");
    let retry_parts = gemini_parts(&retry_body);
    assert!(retry_parts.len() >= 3, "expected [text, image, audio] on /retry: {retry_body}");
    assert_eq!(retry_parts[0]["text"], "FIRST-TEXT");
    assert_eq!(retry_parts[1]["inlineData"]["mimeType"], "image/png");
    assert_eq!(retry_parts[2]["inlineData"]["data"], wav_b64);

    rpc.shutdown_and_wait();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_editor_attachments_accept_audio_and_video_on_capable_and_refuse_on_text_only() {
    let server = MockServer::start().await;
    server.route("/google", vec![Resp::sse(GOOGLE_TEXT_SSE), Resp::sse(GOOGLE_TEXT_SSE)]);
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write_config(home.path(), &gemini_media_config(&server));

    let wav_bytes = tiny_wav(16);
    let wav_b64 = b64(&wav_bytes);
    let mp4_b64 = b64(&tiny_mp4());
    let clip_path = cwd.path().join("note.wav");
    std::fs::write(&clip_path, &wav_bytes).unwrap();

    let mut rpc = spawn_rpc(home.path(), cwd.path());
    let init = rpc.call("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }));
    let sid = init["session"]["session_id"].as_str().unwrap().to_string();

    // Inline data URL + raw video data via ui.send_editor.
    let ok_res = rpc.call(
        "ui.send_editor",
        json!({
            "session_id": sid,
            "text": "check both",
            "attachments": [
                { "kind": "audio", "url": format!("data:audio/wav;base64,{wav_b64}"), "name": "a.wav" },
                { "kind": "video", "mime": "video/mp4", "data": mp4_b64, "name": "v.mp4" },
            ],
        }),
    );
    assert!(ok_res.get("error").is_none(), "{ok_res}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while server.requests().is_empty() {
        assert!(std::time::Instant::now() < deadline, "ui.send_editor did not send request");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let body: Value = serde_json::from_str(&server.requests()[0].body).unwrap();
    assert!(has_inline_mime(&body, "audio/wav"), "{body}");
    assert!(has_inline_mime(&body, "video/mp4"), "{body}");

    // Path-based audio attachment via ui.send_editor.
    let path_res = rpc.call(
        "ui.send_editor",
        json!({
            "session_id": sid,
            "text": "from disk",
            "attachments": [{ "kind": "audio", "path": "note.wav", "mime": "audio/wav" }],
        }),
    );
    assert!(path_res.get("error").is_none(), "{path_res}");
    while server.requests().len() < 2 {
        assert!(std::time::Instant::now() < deadline, "path ui.send_editor did not send request");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let body2: Value = serde_json::from_str(&server.requests()[1].body).unwrap();
    assert!(has_inline_mime(&body2, "audio/wav"), "{body2}");

    // Wait for idle, switch to text-only model, and verify refusal names kind and model.
    while rpc.call("agent.get", json!({ "session_id": sid }))["busy"] == true {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = rpc.call("llm.set_model", json!({ "session_id": sid, "ref": "google/gemini-text-only" }));
    let refused = rpc.call_raw(
        "ui.send_editor",
        json!({
            "session_id": sid,
            "text": "should fail",
            "attachments": [{ "kind": "audio", "mime": "audio/wav", "data": wav_b64 }],
        }),
        |_| json!(null),
    );
    let text = refused.to_string();
    assert!(
        text.contains("audio") && text.contains("google/gemini-text-only"),
        "expected refusal naming audio and model: {refused}"
    );
    assert_eq!(server.requests().len(), 2, "refused attachment must not hit provider");

    rpc.shutdown_and_wait();
}

#[tokio::test]
async fn queued_audio_downgrades_to_placeholder_on_model_switch_and_survives_resume_and_fork() {
    local(async {
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        let mut env = TestEnv::new().await;
        env.set_var("GEMINI_API_KEY", "test-google");
        let h = env
            .host()
            .builtins(&["session", "spill", "compact", "usage", "tools-apply-patch"])
            .config(gemini_media_config(&server))
            .build_exposed()
            .await;
        let wav_b64 = b64(&tiny_wav(32));

        // Turn 1: prompt with audio clip succeeds and is spill-backed.
        let r1 = h
            .prompt(
                "",
                json!({ "content": [{ "type": "text", "text": "keep me" }, { "type": "audio", "mime": "audio/wav", "data": wav_b64, "name": "saved.wav" }] }),
            )
            .await
            .unwrap();
        assert!(r1.get("error").is_none(), "{r1}");
        let body1: Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        assert!(has_inline_mime(&body1, "audio/wav"), "{body1}");

        // Enqueue a second audio prompt while on capable model, then switch to text-only before continuing.
        let sid: String = eval(&h, "return C.cordis:get('session'):info().session_id").await;
        let epoch: String = eval(&h, "return C.cordis:get('session'):info().session_epoch").await;
        let enq_code = format!(
            r#"
            local A = C.cordis:get('agent')
            local LLM = C.cordis:get('llm')
            local enq = A:enqueue("queued audio", {{ session_id = {sid:?}, session_epoch = {epoch:?} }}, {{
                content = {{
                    {{ type = "text", text = "queued audio" }},
                    {{ type = "audio", mime = "audio/wav", data = {wav_b64:?}, name = "q.wav" }},
                }},
            }})
            assert(enq.status == "queued", tostring(enq.status))
            LLM:set_model("google/gemini-text-only")
            local started = A:continue()
            return A:wait(started.turn_id)
            "#
        );
        let r2: Value = mare_shared::lua::lua_to_json(
            h.lua(),
            h.lua().load(&enq_code).into_function().unwrap().call_async(()).await.unwrap(),
        )
        .unwrap();
        assert!(r2.get("error").is_none(), "{r2}");
        let req2 = &server.requests()[1].body;
        assert!(!req2.contains(&wav_b64), "downgraded queued prompt must not send audio bytes: {req2}");
        assert!(req2.contains("does not take audio input"), "expected placeholder after model switch: {req2}");

        // Switch back to audio-capable model and verify the resumed clip re-hydrates from spill.
        h.shutdown().await;

        let h2 = env
            .host()
            .builtins(&["session", "spill", "compact", "usage", "tools-apply-patch"])
            .config(gemini_media_config(&server))
            .resume()
            .build_exposed()
            .await;
        let _: Value = mare_shared::lua::lua_to_json(
            h2.lua(),
            h2.lua()
                .load("C.cordis:get('llm'):set_model('google/gemini-2.5-pro'); return true")
                .into_function()
                .unwrap()
                .call_async(())
                .await
                .unwrap(),
        )
        .unwrap();
        let r3 = h2.prompt("still hear it?", json!({})).await.unwrap();
        assert!(r3.get("error").is_none(), "{r3}");
        let body3: Value = serde_json::from_str(&server.requests()[2].body).unwrap();
        assert!(has_inline_mime(&body3, "audio/wav"), "resumed session must re-hydrate prompt audio: {body3}");

        // Fork inherits spill ownership and keeps the audio clip hydrated on the forked request.
        let fork_ok: bool = eval(
            &h2,
            r#"
            local S = C.cordis:get('session')
            local SP = C.cordis:get('spill')
            local A = C.cordis:get('agent')
            local LLM = C.cordis:get('llm')
            local parent_id = S:info().session_id
            S:switch({ kind = "fork", session_id = parent_id })
            local child_id = S:info().session_id
            assert(SP:inherits(child_id, parent_id), "forked session must inherit parent spill")
            local m = assert(LLM:resolve("google/gemini-2.5-pro"))
            LLM:stream({ model = m, purpose = "agent", messages = A:messages() }, function() end)
            return true
            "#,
        )
        .await;
        assert!(fork_ok);
        let body4: Value = serde_json::from_str(&server.requests()[3].body).unwrap();
        assert!(has_inline_mime(&body4, "audio/wav"), "forked session must hydrate inherited spill audio: {body4}");
        h2.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn validation_rejects_bad_audio_atomically_without_spilling_earlier_block() {
    local(async {
        let server = MockServer::start().await;
        let mut env = TestEnv::new().await;
        env.set_var("GEMINI_API_KEY", "test-google");
        let h = env
            .host()
            .builtins(&["session", "spill", "compact", "usage", "tools-apply-patch"])
            .config(gemini_media_config(&server))
            .build_exposed()
            .await;
        let wav_b64 = b64(&tiny_wav(16));
        let count_files = |root: &std::path::Path| -> usize {
            fn walk(dir: &std::path::Path, acc: &mut usize) {
                if let Ok(rd) = std::fs::read_dir(dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.is_dir() {
                            walk(&p, acc);
                        } else if p.is_file() {
                            *acc += 1;
                        }
                    }
                }
            }
            let mut n = 0;
            walk(root, &mut n);
            n
        };
        let spill_root = env.home.path().join("data").join("spill");
        let before = count_files(&spill_root);
        let ok: bool = eval(
            &h,
            &format!(
                r#"
                local A = C.cordis:get('agent')
                local ok_p, err = pcall(A.prompt, A, "", {{
                    content = {{
                        {{ type = "audio", mime = "audio/wav", data = {wav_b64:?}, name = "first.wav" }},
                        {{ type = "audio", mime = "audio/wav", data = "!!!invalid!!!" }},
                    }},
                }})
                assert(not ok_p, "expected validation failure on second clip")
                assert(tostring(err):find("invalid_arguments", 1, true), tostring(err))
                return true
                "#
            ),
        )
        .await;
        assert!(ok);
        let after = count_files(&spill_root);
        assert_eq!(after, before, "first clip must not be spilled when second clip is invalid");
        assert!(server.requests().is_empty());
        h.shutdown().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_mixed_prompt_with_audio_is_accepted_on_capable_model_and_keeps_order() {
    let server = MockServer::start().await;
    server.route("/google", vec![Resp::sse(GOOGLE_TEXT_SSE)]);
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &gemini_media_config(&server));

    let mut cmd = mare_cmd();
    cmd.args(["acp"])
        .env("MARE_HOME", home.path())
        .env("GEMINI_API_KEY", "test-google")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);
    let init = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["agentCapabilities"]["promptCapabilities"]["audio"], true, "{init}");
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let session = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = session["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{session}")).to_string();

    let png_b64 = b64(&tiny_png());
    let wav_b64 = b64(&tiny_wav(24));
    let res = rpc.call_raw(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [
                { "type": "text", "text": "ACP-ORDER" },
                { "type": "image", "data": png_b64, "mimeType": "image/png" },
                { "type": "audio", "data": wav_b64, "mimeType": "audio/wav" },
            ],
        }),
        |_| json!(null),
    );
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");

    let reqs: Vec<_> = server.requests().into_iter().filter(|r| r.method == "POST").collect();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    let parts = gemini_parts(&body);
    assert!(parts.len() >= 3, "{body}");
    assert_eq!(parts[0]["text"], "ACP-ORDER");
    assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
    assert_eq!(parts[2]["inlineData"]["mimeType"], "audio/wav");
    assert_eq!(parts[2]["inlineData"]["data"], wav_b64);

    rpc.kill_and_wait();
}

/// Port of Codex `scenarios_audio_file_tests.rs:283-285` and `models.json` audio modality.
#[tokio::test]
async fn openai_responses_encodes_input_audio_data_url_and_codex_models_keeps_audio() {
    local(async {
        let server = MockServer::start().await;
        server.route("/openai", vec![Resp::sse(responses_text("heard-responses"))]);
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "test-openai");
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "models": {
                    "openai/gpt-6.3-astra": {
                        "input": ["text", "image", "audio"],
                        "context_window": 200000,
                        "max_output": 8192,
                    }
                }
            }),
        )
        .await;
        let wav_b64 = b64(&tiny_wav(16));
        let ok: bool = eval(
            &h,
            &format!(
                r#"
                local cm = require("provider-openai.codex_models")
                local e = cm.entry({{ slug = "gpt-6.3-astra", input_modalities = {{ "text", "image", "audio", "unknown" }} }})
                assert(e and table.concat(e.input, ",") == "text,image,audio", mare.json.encode(e))

                local m = assert(LLM:resolve("openai/gpt-6.3-astra"))
                assert(LLM:accepts("audio", m.ref) == true, "Responses wire + audio model must accept audio")
                assert(LLM:accepts("video", m.ref) == false, "Responses wire must NOT accept video")

                local msg = LLM:stream({{
                    model = m,
                    purpose = "agent",
                    messages = {{
                        {{ role = "user", content = {{
                            {{ type = "text", text = "listen" }},
                            {{ type = "audio", mime = "audio/wav", data = {wav_b64:?} }},
                        }} }},
                        {{ role = "assistant", content = {{
                            {{ type = "tool_call", id = "call_a1", name = "fetch_clip", arguments = {{}} }},
                        }} }},
                        {{ role = "tool_result", tool_call_id = "call_a1", tool_name = "fetch_clip", content = {{
                            {{ type = "audio", mime = "audio/wav", data = {wav_b64:?} }},
                        }} }},
                    }},
                }}, function() end)
                assert(msg.stop_reason ~= "error", tostring(msg.error))
                return true
                "#
            ),
        )
        .await;
        assert!(ok);
        let body: Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        let expected_url = format!("data:audio/wav;base64,{wav_b64}");
        let input = body["input"].as_array().unwrap();
        let user_audio = input
            .iter()
            .filter(|it| it["role"] == "user")
            .flat_map(|it| it["content"].as_array().into_iter().flatten())
            .find(|p| p["type"] == "input_audio")
            .expect("user input_audio");
        assert_eq!(user_audio, &json!({ "type": "input_audio", "audio_url": expected_url }));
        let tool_out = input
            .iter()
            .find(|it| it["type"] == "function_call_output" && it["call_id"] == "call_a1")
            .expect("function_call_output");
        assert_eq!(tool_out["output"], json!([{ "type": "input_audio", "audio_url": expected_url }]));
        h.shutdown().await;
    })
    .await;
}

/// Port of vercel/ai `convert-to-openai-chat-messages.test.ts:296-354`.
#[tokio::test]
async fn openai_chat_encodes_input_audio_wav_and_mp3_only_when_provider_declares_media_audio() {
    local(async {
        let server = MockServer::start().await;
        server.route("/chat-audio", vec![Resp::sse(compat_events(&[compat_text("ok"), compat_stop()]))]);
        let mut env = TestEnv::new().await;
        env.set_var("COMPAT_API_KEY", "test-compat");
        let base = &server.base;
        let h = provider_host(
            &mut env,
            &server,
            json!({
                "providers": {
                    "chat-audio": {
                        "wire": "openai-chat",
                        "base_url": format!("{base}/chat-audio"),
                        "api_key_env": "COMPAT_API_KEY",
                        "list_models": false,
                        "media": { "audio": true },
                        "models": [
                            { "model_id": "audio-model", "context_window": 128000, "max_output": 4096, "input": ["text", "audio"] },
                        ],
                    },
                    "chat-no-audio": {
                        "wire": "openai-chat",
                        "base_url": format!("{base}/chat-no-audio"),
                        "api_key_env": "COMPAT_API_KEY",
                        "list_models": false,
                        "models": [
                            { "model_id": "audio-model", "context_window": 128000, "max_output": 4096, "input": ["text", "audio"] },
                        ],
                    },
                }
            }),
        )
        .await;
        let wav_b64 = b64(&tiny_wav(8));
        let mp3_b64 = b64(&tiny_mp3());
        let ok: bool = eval(
            &h,
            &format!(
                r#"
                local cw = require("provider-openai-compat.wire")
                local wav = {wav_b64:?}
                local mp3 = {mp3_b64:?}

                -- Direct wire check without media.audio never emits input_audio.
                local without_opt = cw.convert_messages("", {{
                    {{ role = "user", content = {{ {{ type = "audio", mime = "audio/wav", data = wav, name = "a.wav" }} }} }},
                }}, "chat-no-audio", {{}})
                assert(type(without_opt[1].content) == "string" and without_opt[1].content:find("omitted", 1, true), mare.json.encode(without_opt))

                -- Direct wire check with media.audio maps wav, mpeg, mp3 and omits ogg.
                local with_opt = cw.convert_messages("", {{
                    {{ role = "user", content = {{
                        {{ type = "audio", mime = "audio/wav", data = wav }},
                        {{ type = "audio", mime = "audio/mpeg", data = mp3 }},
                        {{ type = "audio", mime = "audio/mp3", data = mp3 }},
                        {{ type = "audio", mime = "audio/ogg", data = "T2dnUw==", name = "skip.ogg" }},
                    }} }},
                }}, "chat-audio", {{ media = {{ audio = true }} }})
                local c = with_opt[1].content
                assert(c[1].type == "input_audio" and c[1].input_audio.format == "wav" and c[1].input_audio.data == wav)
                assert(c[2].type == "input_audio" and c[2].input_audio.format == "mp3" and c[2].input_audio.data == mp3)
                assert(c[3].type == "input_audio" and c[3].input_audio.format == "mp3" and c[3].input_audio.data == mp3)
                assert(c[4].type == "text" and c[4].text:find("wav and mp3", 1, true), mare.json.encode(c[4]))

                -- Provider without media.audio is refused by LLM:accepts even if model.input lists audio.
                assert(LLM:accepts("audio", "chat-no-audio/audio-model") == false)
                assert(LLM:accepts("audio", "chat-audio/audio-model") == true)

                local m = assert(LLM:resolve("chat-audio/audio-model"))
                local msg = LLM:stream({{
                    model = m,
                    purpose = "agent",
                    messages = {{
                        {{ role = "user", content = {{
                            {{ type = "audio", mime = "audio/wav", data = wav }},
                            {{ type = "audio", mime = "audio/mpeg", data = mp3 }},
                        }} }},
                    }},
                }}, function() end)
                assert(msg.stop_reason ~= "error", tostring(msg.error))
                return true
                "#
            ),
        )
        .await;
        assert!(ok);
        let body: Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                { "type": "input_audio", "input_audio": { "data": wav_b64, "format": "wav" } },
                { "type": "input_audio", "input_audio": { "data": mp3_b64, "format": "mp3" } },
            ])
        );
        h.shutdown().await;
    })
    .await;
}
