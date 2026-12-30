//! C1b integration tests for Gemini audio/video input via `read`, spill storage, capability
//! gating, shared inline-media budget with sticky drops, resume/fork inheritance, missing/corrupt
//! spill placeholders, compaction/side-request placeholders, and fallback to text-only models.
//!
//! Reference tests ported:
//! - Kimi `packages/agent-core-v2/test/agent/media/mediaResolver.test.ts:450` (incapable model hint)
//! - Kimi `mediaResolver.test.ts:856` (inline only when provider accepts format)
//! - Kimi `mediaResolver.test.ts:1984`, `:1996` (oldest omitted in one batch over shared budget)
//! - Kimi `mediaResolver.test.ts:2031`, `:2058` (sticky drop set, evict next batch only when exceeded again)
//! - Kimi `mediaResolver.test.ts:2190` (media inside a tool result)
//! - Codex `codex-rs/core/tests/suite/scenarios_audio_file_tests.rs:322` (survives follow-up and resume)
//! - Codex `scenarios_audio_file_tests.rs:1233-1238` (unknown/missing file placeholder)
//! - Kimi `mediaResolverService.ts:98-103` (unavailable placeholder wording)

use super::*;
use base64::Engine as _;

const GOOGLE_TEXT_SSE: &str = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"seen\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}\n\n";

fn tiny_mp4(extra: usize) -> Vec<u8> {
    let mut b = vec![
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00, 0x00, 0x00, b'm', b'p',
        b'4', b'2', b'i', b's', b'o', b'm',
    ];
    b.extend(std::iter::repeat_n(0u8, extra));
    b
}

fn tiny_wav(extra: usize) -> Vec<u8> {
    let data_len = (4 + extra) as u32;
    let riff_len = 36u32 + data_len;
    let mut b = Vec::with_capacity(44 + extra);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&riff_len.to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&8000u32.to_le_bytes());
    b.extend_from_slice(&16000u32.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    b.extend(std::iter::repeat_n(0u8, data_len as usize));
    b
}

fn tiny_png() -> Vec<u8> {
    // 1x1 transparent PNG
    base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
        .unwrap()
}

fn gemini_config(server: &MockServer, extra: Value) -> Value {
    let base = &server.base;
    let mut cfg = json!({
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
            "google/gemini-unknown-input": {
                "context_window": 1000000,
                "max_output": 8192,
            },
            "anthropic/claude-with-video-input": {
                "input": ["text", "image", "video"],
                "context_window": 200000,
                "max_output": 8192,
            },
        },
        "plugins": {
            "provider-google": { "base_url": format!("{base}/google") },
            "provider-anthropic": { "base_url": format!("{base}/anthropic") },
            "llm": { "retries": 0, "retry_base_ms": 1 },
        },
    });
    fn merge_json(dst: &mut Value, src: &Value) {
        match (dst, src) {
            (Value::Object(d), Value::Object(s)) => {
                for (k, v) in s {
                    merge_json(d.entry(k.clone()).or_insert(Value::Null), v);
                }
            }
            (d, s) => *d = s.clone(),
        }
    }
    merge_json(&mut cfg, &extra);
    cfg
}

async fn media_host(env: &mut TestEnv, server: &MockServer, extra: Value) -> Arc<Host> {
    env.set_var("GEMINI_API_KEY", "test-google");
    env.set_var("ANTHROPIC_API_KEY", "test-anthropic");
    let h = env
        .host()
        .builtins(&["session", "spill", "compact", "usage", "tools-apply-patch"])
        .config(gemini_config(server, extra))
        .build_exposed()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    global(&h, "TOOLS", h.service_table("tools").unwrap());
    global(&h, "SESSION", h.service_table("session").unwrap());
    global(&h, "AGENT", h.service_table("agent").unwrap());
    global(&h, "SPILL", h.service_table("spill").unwrap());
    h
}

async fn eval_json(h: &Host, code: &str) -> Value {
    let v: mlua::Value = eval(h, code).await;
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

async fn read_tool(h: &Host, args_json: &str) -> Value {
    let code = format!(
        r#"return TOOLS:execute({{ id = "read_media_call", name = "read", arguments = {args_json} }}, {{ on_state = function() return true end }})"#
    );
    eval_json(h, &code).await
}

#[tokio::test]
async fn gemini_read_mp4_and_wav_send_sibling_inline_data_and_store_in_spill_only() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(GOOGLE_TEXT_SSE), Resp::sse(GOOGLE_TEXT_SSE)]);
        let h = media_host(&mut env, &server, json!({})).await;

        let mp4_bytes = tiny_mp4(128);
        let wav_bytes = tiny_wav(128);
        let mp4_b64 = base64::engine::general_purpose::STANDARD.encode(&mp4_bytes);
        let wav_b64 = base64::engine::general_purpose::STANDARD.encode(&wav_bytes);
        std::fs::write(env.work.path().join("repro.mp4"), &mp4_bytes).unwrap();
        std::fs::write(env.work.path().join("note.wav"), &wav_bytes).unwrap();

        let mp4_res = read_tool(&h, r#"{ path = "repro.mp4" }"#).await;
        assert_ne!(mp4_res["is_error"], true, "read repro.mp4 failed: {mp4_res}");
        let mp4_text = mp4_res["content"][0]["text"].as_str().unwrap();
        assert!(mp4_text.contains("repro.mp4") && mp4_text.contains("video/mp4") && mp4_text.contains("B"), "{mp4_text}");
        let mp4_block = &mp4_res["content"][1];
        assert_eq!(mp4_block["type"], "video");
        assert!(mp4_block["spill_id"].is_string(), "{mp4_block}");
        assert!(mp4_block["data"].is_null(), "media block must store spill_id, never inline data: {mp4_block}");

        let wav_res = read_tool(&h, r#"{ path = "note.wav" }"#).await;
        assert_ne!(wav_res["is_error"], true, "read note.wav failed: {wav_res}");
        let wav_block = &wav_res["content"][1];
        assert_eq!(wav_block["type"], "audio");
        assert!(wav_block["data"].is_null(), "{wav_block}");

        // Verify spill objects on disk have 0600 permissions (Unix).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut found = 0usize;
            for entry in walkdir(env.home.path()) {
                let s = entry.to_string_lossy();
                if let Ok(meta) = std::fs::metadata(&entry)
                    && meta.is_file()
                    && s.contains("spill-results")
                    && !s.ends_with(".json")
                    && !s.ends_with(".sqlite")
                    && !s.ends_with(".sqlite-wal")
                    && !s.ends_with(".sqlite-shm")
                {
                    let mode = meta.permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "spill file {} must be 0600, got {:o}", entry.display(), mode);
                    found += 1;
                }
            }
            assert!(found >= 2, "expected at least 2 spill files under spill-results");
        }

        // Persist tool results in the session and confirm session JSONL has no base64 payload.
        let sid = eval_json(&h, r#"return SESSION:info().session_id"#).await;
        let path_val = eval_json(&h, r#"return SESSION:info().path"#).await;
        assert!(sid.is_string());

        let mp4_lua = serde_json::to_string(mp4_block).unwrap();
        let wav_lua = serde_json::to_string(wav_block).unwrap();
        eval_json(
            &h,
            &format!(
                r#"
                local m = assert(LLM:resolve("google/gemini-2.5-pro"))
                local mp4 = mare.json.decode({mp4_lua_q})
                local wav = mare.json.decode({wav_lua_q})
                local msg_mp4 = {{
                    role = "tool_result", tool_call_id = "c1", tool_name = "read",
                    content = {{ {{ type = "text", text = "Video repro.mp4 (video/mp4, 152 B)" }}, mp4 }},
                }}
                SESSION:persist_message({{ message = {{ role = "user", content = {{ {{ type = "text", text = "watch" }} }} }} }})
                SESSION:persist_message({{ message = {{ role = "assistant", provider_id = "google", model_id = "gemini-2.5-pro",
                    content = {{ {{ type = "tool_call", id = "c1", name = "read", arguments = {{ path = "repro.mp4" }} }} }} }} }})
                SESSION:persist_message({{ message = msg_mp4 }})
                LLM:stream({{
                    model = m,
                    purpose = "agent",
                    messages = {{
                        {{ role = "user", content = {{ {{ type = "text", text = "watch" }} }} }},
                        {{ role = "assistant", provider_id = "google", model_id = "gemini-2.5-pro",
                            content = {{ {{ type = "tool_call", id = "c1", name = "read", arguments = {{ path = "repro.mp4" }} }} }} }},
                        msg_mp4,
                    }},
                }}, function() end)
                LLM:stream({{
                    model = m,
                    purpose = "agent",
                    messages = {{
                        {{ role = "user", content = {{ {{ type = "text", text = "listen" }} }} }},
                        {{ role = "assistant", provider_id = "google", model_id = "gemini-2.5-pro",
                            content = {{ {{ type = "tool_call", id = "c2", name = "read", arguments = {{ path = "note.wav" }} }} }} }},
                        {{ role = "tool_result", tool_call_id = "c2", tool_name = "read",
                            content = {{ {{ type = "text", text = "Audio note.wav (audio/wav, 176 B)" }}, wav }} }},
                    }},
                }}, function() end)
                return true
                "#,
                mp4_lua_q = serde_json::to_string(&mp4_lua).unwrap(),
                wav_lua_q = serde_json::to_string(&wav_lua).unwrap(),
            ),
        )
        .await;

        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);

        // Video tool_result: sibling inlineData after functionResponse in the SAME user turn (Kimi :856, :2190).
        let vbody = reqs[0].json();
        let vparts = vbody["contents"][2]["parts"].as_array().expect("tool_result user turn parts");
        assert_eq!(vparts.len(), 2, "video must be sibling part after functionResponse: {vparts:?}");
        assert!(vparts[0]["functionResponse"].is_object(), "{vparts:?}");
        assert_eq!(vparts[1]["inlineData"]["mimeType"], "video/mp4", "{vparts:?}");
        assert_eq!(vparts[1]["inlineData"]["data"], mp4_b64);

        // Audio tool_result: sibling inlineData after functionResponse.
        let abody = reqs[1].json();
        let aparts = abody["contents"][2]["parts"].as_array().expect("audio tool_result user turn parts");
        assert_eq!(aparts.len(), 2, "audio must be sibling part after functionResponse: {aparts:?}");
        assert!(aparts[0]["functionResponse"].is_object(), "{aparts:?}");
        assert_eq!(aparts[1]["inlineData"]["mimeType"], "audio/wav", "{aparts:?}");
        assert_eq!(aparts[1]["inlineData"]["data"], wav_b64);

        // Session JSONL contains NO base64 payload.
        if let Some(p) = path_val.as_str() {
            let jsonl = std::fs::read_to_string(p).unwrap_or_default();
            assert!(!jsonl.contains(&mp4_b64), "session JSONL must not contain mp4 base64");
            assert!(!jsonl.contains(&wav_b64), "session JSONL must not contain wav base64");
        }

        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
fn walkdir(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

#[tokio::test]
async fn text_only_unknown_and_non_media_wire_refuse_read_and_placeholder_history() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(GOOGLE_TEXT_SSE)]);
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = media_host(&mut env, &server, json!({})).await;

        std::fs::write(env.work.path().join("repro.mp4"), tiny_mp4(64)).unwrap();

        // Read description mentions audio/video ONLY for accepting models.
        let desc_check = eval_json(
            &h,
            r#"
            local g = assert(LLM:resolve("google/gemini-2.5-pro"))
            local t = assert(LLM:resolve("google/gemini-text-only"))
            local u = assert(LLM:resolve("google/gemini-unknown-input"))
            local a = assert(LLM:resolve("anthropic/claude-with-video-input"))
            local dg = TOOLS:get("read").description(g)
            local dt = TOOLS:get("read").description(t)
            return {
                gemini_accepts_video = LLM:accepts("video", { model = g }),
                text_accepts_video = LLM:accepts("video", { model = t }),
                unknown_accepts_video = LLM:accepts("video", { model = u }),
                anthropic_wire_accepts_video = LLM:accepts("video", { model = a }),
                gemini_desc = dg,
                text_desc = dt,
            }
            "#,
        )
        .await;
        assert_eq!(desc_check["gemini_accepts_video"], true);
        assert_eq!(desc_check["text_accepts_video"], false);
        assert_eq!(desc_check["unknown_accepts_video"], false, "unknown input ability must mean no");
        assert_eq!(desc_check["anthropic_wire_accepts_video"], false, "wire without media.video must refuse");
        assert!(desc_check["gemini_desc"].as_str().unwrap().contains("video"));
        assert!(!desc_check["text_desc"].as_str().unwrap().contains("video"));

        // Capture a valid spill-backed block while on Gemini.
        let clip_res = read_tool(&h, r#"{ path = "repro.mp4" }"#).await;
        let clip_block = &clip_res["content"][1];
        assert_eq!(clip_block["type"], "video");

        // Switch to text-only model: `read` refuses with capability reason (Kimi :450).
        eval_json(&h, r#"LLM:set_model("google/gemini-text-only"); return true"#).await;
        let refused = read_tool(&h, r#"{ path = "repro.mp4" }"#).await;
        assert_eq!(refused["is_error"], true, "{refused}");
        assert!(
            refused["content"].as_str().unwrap().contains("does not accept video"),
            "expected capability reason: {refused}"
        );

        // Replaying clip history to text-only model sends placeholder naming the file, no inlineData.
        let clip_json = serde_json::to_string(clip_block).unwrap();
        let replay_code = format!(
            r#"
            local ref = ...
            local m = assert(LLM:resolve(ref))
            local clip = mare.json.decode({clip_q})
            return LLM:stream({{
                model = m,
                purpose = "agent",
                messages = {{ {{ role = "user", content = {{ {{ type = "text", text = "check" }}, clip }} }} }},
            }}, function() end)
            "#,
            clip_q = serde_json::to_string(&clip_json).unwrap(),
        );
        let f = h.lua().load(&replay_code).into_function().unwrap();
        let _: mlua::Value = f.call_async("google/gemini-text-only").await.unwrap();
        let _: mlua::Value = f.call_async("anthropic/claude-with-video-input").await.unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let g_str = reqs[0].json().to_string();
        assert!(g_str.contains("repro.mp4") && g_str.contains("omitted"), "{g_str}");
        assert!(!g_str.contains("inlineData"), "{g_str}");

        let a_str = reqs[1].json().to_string();
        assert!(a_str.contains("repro.mp4") && a_str.contains("omitted"), "{a_str}");
        assert!(!a_str.contains("video/mp4\", \"data"), "{a_str}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn read_media_edge_cases() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let h = media_host(&mut env, &server, json!({})).await;

        std::fs::write(env.work.path().join("empty.mp4"), b"").unwrap();
        std::fs::write(env.work.path().join("valid.mp4"), tiny_mp4(32)).unwrap();
        std::fs::write(env.work.path().join("notes.mp4"), b"hello, this is just plain UTF-8 text\n").unwrap();
        std::fs::write(env.work.path().join("png_named_mp4.mp4"), tiny_png()).unwrap();
        std::fs::write(env.work.path().join("wav_named_mp4.mp4"), tiny_wav(32)).unwrap();

        // Create an oversized file (8 MiB + 1 byte) as a sparse file on Unix (or real bytes).
        let big_path = env.work.path().join("huge.mp4");
        let f = std::fs::File::create(&big_path).unwrap();
        f.set_len(8 * 1024 * 1024 + 1).unwrap();
        drop(f);

        let empty = read_tool(&h, r#"{ path = "empty.mp4" }"#).await;
        assert_eq!(empty["is_error"], true);
        assert!(empty["content"].as_str().unwrap().contains("empty"), "{empty}");

        let ranged = read_tool(&h, r#"{ path = "valid.mp4", offset = 1, limit = 5 }"#).await;
        assert_eq!(ranged["is_error"], true);
        assert!(ranged["content"].as_str().unwrap().contains("offset/limit"), "{ranged}");

        let huge = read_tool(&h, r#"{ path = "huge.mp4" }"#).await;
        assert_eq!(huge["is_error"], true);
        assert!(huge["content"].as_str().unwrap().contains("8.0 MiB"), "{huge}");
        assert!(huge["content"].as_str().unwrap().contains("ffmpeg"), "{huge}");

        let text_mp4 = read_tool(&h, r#"{ path = "notes.mp4" }"#).await;
        assert_eq!(text_mp4["is_error"], true);
        assert!(text_mp4["content"].as_str().unwrap().contains("text"), "{text_mp4}");

        let png_mp4 = read_tool(&h, r#"{ path = "png_named_mp4.mp4" }"#).await;
        assert_eq!(png_mp4["is_error"], true);
        assert!(png_mp4["content"].as_str().unwrap().contains("PNG"), "{png_mp4}");

        let wav_mp4 = read_tool(&h, r#"{ path = "wav_named_mp4.mp4" }"#).await;
        assert_eq!(wav_mp4["is_error"], true);
        assert!(wav_mp4["content"].as_str().unwrap().contains("audio/wav"), "{wav_mp4}");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(env.work.path().join("valid.mp4"), env.work.path().join("link.mp4")).unwrap();
            let sym = read_tool(&h, r#"{ path = "link.mp4" }"#).await;
            assert_ne!(sym["is_error"], true, "symlink to valid clip should work: {sym}");
            assert_eq!(sym["content"][1]["type"], "video");
        }

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn shared_inline_media_budget_drops_oldest_clips_to_low_water_and_stays_sticky() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server
            .route("/google", vec![Resp::sse(GOOGLE_TEXT_SSE), Resp::sse(GOOGLE_TEXT_SSE), Resp::sse(GOOGLE_TEXT_SSE)]);
        // Shared budget = 20_000 bytes (low-water = 10_000 bytes).
        let h =
            media_host(&mut env, &server, json!({ "plugins": { "agent": { "max_image_wire_bytes": 20000 } } })).await;
        let cfg_check = eval_json(&h, r#"return mare.config.plugins and mare.config.plugins.agent"#).await;
        let _ = cfg_check;

        // c1, c2, c3: 4500 raw -> 6000 wire; c4: 1500 raw -> 2000 wire; c5: 3000 raw -> 4000 wire;
        // c6: 6000 raw -> 8000 wire; plus an inline image (2000 wire bytes).
        // Turn 1: img (2000) + c1 (6000) + c2 (6000) + c3 (6000) + c4 (2000) = 22000 > 20000.
        // Drop c1 -> 16000 (> 10000); drop c2 -> 10000 (<= 10000, stop). Kept: img, c3, c4.
        let img_b64 = "A".repeat(2000);
        let mut blocks = Vec::new();
        for (idx, (name, extra)) in [
            ("c1.mp4", 4500 - 24),
            ("c2.mp4", 4500 - 24),
            ("c3.mp4", 4500 - 24),
            ("c4.mp4", 1500 - 24),
            ("c5.mp4", 3000 - 24),
            ("c6.mp4", 6000 - 24),
        ]
        .into_iter()
        .enumerate()
        {
            let mut bytes = tiny_mp4(extra);
            // Give every clip distinct content so each has its own sha256.
            let last = bytes.len() - 1;
            bytes[last] = (idx + 1) as u8;
            std::fs::write(env.work.path().join(name), &bytes).unwrap();
            let res = read_tool(&h, &format!(r#"{{ path = "{name}" }}"#)).await;
            assert_ne!(res["is_error"], true, "{name}: {res}");
            blocks.push(res["content"][1].clone());
        }

        // Turn 1 via agent loop (exercises agent/media_request.lua + llm/media.lua + provider-google).
        let b1 = serde_json::to_string(&blocks[0]).unwrap();
        let b2 = serde_json::to_string(&blocks[1]).unwrap();
        let b3 = serde_json::to_string(&blocks[2]).unwrap();
        let b4 = serde_json::to_string(&blocks[3]).unwrap();
        let b5 = serde_json::to_string(&blocks[4]).unwrap();
        let b6 = serde_json::to_string(&blocks[5]).unwrap();

        let append_and_prompt = |b_json: Vec<&str>, with_img: bool, tag: &str| {
            use std::fmt::Write as _;
            let mut entries = String::new();
            if with_img {
                let _ = write!(entries, r#"{{ type = "image", mime = "image/png", data = "{img_b64}" }},"#);
            }
            for j in b_json {
                let _ = write!(entries, "mare.json.decode({}),", serde_json::to_string(j).unwrap());
            }
            format!(
                r#"
                AGENT:append({{ role = "user", content = {{ {{ type = "text", text = "{tag}" }}, {entries} }} }})
                local r = AGENT:prompt("continue {tag}")
                if r and r.turn_id then
                    AGENT:wait(r.turn_id)
                end
                return r
                "#
            )
        };

        eval_json(&h, &append_and_prompt(vec![&b1, &b2, &b3, &b4], true, "turn1")).await;
        let req1 = server.requests()[0].json();
        let p1 = req1["contents"][0]["parts"].as_array().unwrap();
        let s1 = req1.to_string();
        assert!(s1.contains("c1.mp4") && s1.contains("media size limit"), "c1 must be dropped: {s1}");
        assert!(s1.contains("c2.mp4") && s1.contains("media size limit"), "c2 must be dropped: {s1}");
        let inline_count_1 = p1.iter().filter(|p| p["inlineData"].is_object()).count();
        assert_eq!(inline_count_1, 3, "turn 1 must keep img + c3 + c4 inline (got {inline_count_1}): {p1:?}");

        // Turn 2: add c5 (4000 wire bytes). Active total = 10000 + 4000 = 14000 <= 20000.
        // Sticky: c1 and c2 STAY dropped! (Kimi :2031)
        eval_json(&h, &append_and_prompt(vec![&b5], false, "turn2")).await;

        let req2 = server.requests()[1].json();
        let s2 = req2.to_string();
        assert!(s2.contains("c1.mp4") && s2.contains("media size limit"), "c1 must stay dropped: {s2}");
        assert!(s2.contains("c2.mp4") && s2.contains("media size limit"), "c2 must stay dropped: {s2}");
        let inline_count_2 = req2["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| c["parts"].as_array().into_iter().flatten())
            .filter(|p| p["inlineData"].is_object())
            .count();
        assert_eq!(inline_count_2, 4, "turn 2 must keep img + c3 + c4 + c5 inline: {req2}");

        // Turn 3: add c6 (8000 wire bytes). Active total = 14000 + 8000 = 22000 > 20000.
        // Drops c3 (-6000 -> 16000), c4 (-2000 -> 14000), c5 (-4000 -> 10000 <= 10000, stop).
        // Kept inline: img + c6. (Kimi :2058)
        eval_json(&h, &append_and_prompt(vec![&b6], false, "turn3")).await;

        let req3 = server.requests()[2].json();
        let s3 = req3.to_string();
        assert!(s3.contains("c3.mp4") && s3.contains("media size limit"), "c3 must be evicted in batch 2: {s3}");
        assert!(s3.contains("c4.mp4") && s3.contains("media size limit"), "c4 must be evicted in batch 2: {s3}");
        assert!(s3.contains("c5.mp4") && s3.contains("media size limit"), "c5 must be evicted in batch 2: {s3}");
        let inline_count_3 = req3["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| c["parts"].as_array().into_iter().flatten())
            .filter(|p| p["inlineData"].is_object())
            .count();
        assert_eq!(inline_count_3, 2, "turn 3 must keep img + c6 inline: {req3}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn clip_survives_resume_and_fork_and_missing_or_corrupt_spill_becomes_placeholder() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        let h = media_host(&mut env, &server, json!({})).await;

        let mp4_bytes = tiny_mp4(64);
        let mp4_b64 = base64::engine::general_purpose::STANDARD.encode(&mp4_bytes);
        std::fs::write(env.work.path().join("repro.mp4"), &mp4_bytes).unwrap();

        let res = read_tool(&h, r#"{ path = "repro.mp4" }"#).await;
        assert_ne!(res["is_error"], true, "read repro.mp4 failed: {res}");
        let clip_block = res["content"][1].clone();
        let clip_json = serde_json::to_string(&clip_block).unwrap();
        let session_id = eval_json(&h, r#"return SESSION:info().session_id"#).await.as_str().unwrap().to_string();

        // Record clip + a real completed agent turn in session A so session.fork has a valid turn boundary.
        eval_json(
            &h,
            &format!(
                r#"
                local clip = mare.json.decode({clip_q})
                AGENT:append({{ role = "user", content = {{ {{ type = "text", text = "check" }}, clip }} }})
                local r = AGENT:prompt("describe")
                if r and r.turn_id then AGENT:wait(r.turn_id) end
                return true
                "#,
                clip_q = serde_json::to_string(&clip_json).unwrap(),
            ),
        )
        .await;
        let session_path = eval_json(&h, r#"return SESSION:info().path"#).await.as_str().unwrap().to_string();
        assert_eq!(server.requests()[0].json()["contents"][0]["parts"][1]["inlineData"]["data"], mp4_b64);
        h.shutdown().await;

        // 1. Resume session A -> clip re-hydrates from spill (Codex :322).
        let h2 = media_host(&mut env, &server, json!({})).await;
        eval_json(
            &h2,
            &format!(
                r#"
                SESSION:switch({{ kind = "load", path = {sp} }})
                local m = assert(LLM:resolve("google/gemini-2.5-pro"))
                LLM:stream({{ model = m, purpose = "agent", messages = AGENT:messages() }}, function() end)
                return true
                "#,
                sp = serde_json::to_string(&session_path).unwrap(),
            ),
        )
        .await;
        assert_eq!(server.requests()[1].json()["contents"][0]["parts"][1]["inlineData"]["data"], mp4_b64);

        // 2. Fork session A -> child session inherits spill ownership and hydrates clip.
        let fork_ok = eval_json(
            &h2,
            &format!(
                r#"
                SESSION:switch({{ kind = "fork", session_id = {parent_id} }})
                local child_id = SESSION:info().session_id
                local inherited = SPILL:inherits(child_id, {parent_id})
                local m = assert(LLM:resolve("google/gemini-2.5-pro"))
                LLM:stream({{ model = m, purpose = "agent", messages = AGENT:messages() }}, function() end)
                return inherited
                "#,
                parent_id = serde_json::to_string(&session_id).unwrap(),
            ),
        )
        .await;
        assert_eq!(fork_ok, true, "forked session must inherit parent spill");
        assert_eq!(server.requests()[2].json()["contents"][0]["parts"][1]["inlineData"]["data"], mp4_b64);

        // 2b. Foreign session (created fresh, no spill.share) referencing session A's spill_id gets placeholder.
        let foreign_check = eval_json(
            &h2,
            &format!(
                r#"
                SESSION:switch({{ kind = "new" }})
                local foreign_id = SESSION:info().session_id
                local inherited = SPILL:inherits(foreign_id, {parent_id})
                local clip = mare.json.decode({clip_q})
                local m = assert(LLM:resolve("google/gemini-2.5-pro"))
                LLM:stream({{ model = m, purpose = "agent", messages = {{ {{ role = "user", content = {{ {{ type = "text", text = "check" }}, clip }} }} }} }}, function() end)
                return inherited
                "#,
                parent_id = serde_json::to_string(&session_id).unwrap(),
                clip_q = serde_json::to_string(&clip_json).unwrap(),
            ),
        )
        .await;
        assert_eq!(foreign_check, false, "unrelated session must not inherit parent spill");
        let foreign_req = server.requests()[3].json().to_string();
        assert!(foreign_req.contains("no longer available") && foreign_req.contains("repro.mp4"), "{foreign_req}");
        assert!(!foreign_req.contains("inlineData"), "{foreign_req}");

        // Reload session A before corrupt/missing checks.
        eval_json(
            &h2,
            &format!(
                r#"SESSION:switch({{ kind = "load", path = {sp} }}); return true"#,
                sp = serde_json::to_string(&session_path).unwrap(),
            ),
        )
        .await;

        // 3. Corrupt spill object (digest mismatch) -> placeholder, no error.
        let mut spill_files = Vec::new();
        #[cfg(unix)]
        for p in walkdir(env.home.path()) {
            if let Ok(b) = std::fs::read(&p)
                && b == mp4_bytes
            {
                spill_files.push(p);
            }
        }
        assert!(!spill_files.is_empty(), "must locate saved spill file");
        let mut corrupted = mp4_bytes.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        for p in &spill_files {
            std::fs::write(p, &corrupted).unwrap();
        }
        eval_json(
            &h2,
            r#"
            local m = assert(LLM:resolve("google/gemini-2.5-pro"))
            LLM:stream({ model = m, purpose = "agent", messages = AGENT:messages() }, function() end)
            return true
            "#,
        )
        .await;
        let corrupt_req = server.requests()[4].json().to_string();
        assert!(corrupt_req.contains("no longer available") && corrupt_req.contains("repro.mp4"), "{corrupt_req}");
        assert!(!corrupt_req.contains("inlineData"), "{corrupt_req}");

        // 4. Delete spill object (missing object) -> placeholder, no error (Codex :1233-1238, Kimi :98-103).
        for p in &spill_files {
            std::fs::remove_file(p).unwrap();
        }
        eval_json(
            &h2,
            r#"
            local m = assert(LLM:resolve("google/gemini-2.5-pro"))
            LLM:stream({ model = m, purpose = "agent", messages = AGENT:messages() }, function() end)
            return true
            "#,
        )
        .await;
        let missing_req = server.requests()[5].json().to_string();
        assert!(missing_req.contains("no longer available") && missing_req.contains("repro.mp4"), "{missing_req}");
        assert!(!missing_req.contains("inlineData"), "{missing_req}");

        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn compaction_side_requests_and_fallback_send_placeholder_not_bytes() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::status(503, json!({ "error": { "code": 503, "message": "unavailable" } }).to_string()),
            ],
        );
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h =
            media_host(&mut env, &server, json!({ "fallback_models": ["anthropic/claude-with-video-input"] })).await;

        std::fs::write(env.work.path().join("repro.mp4"), tiny_mp4(64)).unwrap();
        let res = read_tool(&h, r#"{ path = "repro.mp4" }"#).await;
        let clip_json = serde_json::to_string(&res["content"][1]).unwrap();

        eval_json(
            &h,
            &format!(
                r#"
                local m = assert(LLM:resolve("google/gemini-2.5-pro"))
                local clip = mare.json.decode({clip_q})
                local msgs = {{ {{ role = "user", content = {{ {{ type = "text", text = "check" }}, clip }} }} }}
                LLM:stream({{ model = m, purpose = "compact", messages = msgs }}, function() end)
                LLM:stream({{ model = m, purpose = "title", messages = msgs }}, function() end)
                LLM:stream({{ model = m, purpose = "agent", messages = msgs }}, function() end)
                return true
                "#,
                clip_q = serde_json::to_string(&clip_json).unwrap(),
            ),
        )
        .await;

        let reqs = server.requests();
        assert_eq!(reqs.len(), 4, "compact + title + gemini(503) + anthropic fallback");
        // Compact request: placeholder, no inlineData.
        let compact_s = reqs[0].json().to_string();
        assert!(compact_s.contains("repro.mp4") && compact_s.contains("omitted"), "{compact_s}");
        assert!(!compact_s.contains("inlineData"), "{compact_s}");
        // Side request (title): placeholder, no inlineData.
        let title_s = reqs[1].json().to_string();
        assert!(title_s.contains("repro.mp4") && title_s.contains("omitted"), "{title_s}");
        assert!(!title_s.contains("inlineData"), "{title_s}");
        // Primary Gemini agent attempt got inlineData.
        assert!(reqs[2].json().to_string().contains("inlineData"));
        // Anthropic fallback got placeholder, no video bytes.
        let fb_s = reqs[3].json().to_string();
        assert!(fb_s.contains("repro.mp4") && fb_s.contains("omitted"), "{fb_s}");
        assert!(!fb_s.contains("inlineData") && !fb_s.contains("base64"), "{fb_s}");

        h.shutdown().await;
    })
    .await
}
