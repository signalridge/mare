//! Round-2 & C1c integration tests: occurrence-keyed sticky drops, preserving the newest clip
//! within the shared budget, image offloading when images + clip exceed the limit, placeholder
//! wording, persistent `media/rejected-v1` records with one-shot retry, resume/fork/compaction/
//! provider-switch/interrupt edges, and subagent clip inheritance + refusal recovery.
//!
//! Reference tests:
//! - Codex `codex-rs/core/tests/suite/scenarios_audio_file_tests.rs:1238`
//!   (`rejected_uploaded_audio_does_not_poison_follow_up_or_resume`)
//! - Codex `scenarios_audio_file_tests.rs:1731`
//!   (`persistently_invalid_recording_is_removed_on_follow_up_and_resume`)

use super::*;
use base64::Engine as _;

const GOOGLE_TEXT_SSE: &str = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"seen\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}\n\n";

fn google_tool_read_sse(call_id: &str, path: &str) -> String {
    format!(
        "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"functionCall\":{{\"id\":\"{call_id}\",\"name\":\"read\",\"args\":{{\"path\":\"{path}\"}}}}}}]}},\"finishReason\":\"STOP\"}}],\"usageMetadata\":{{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}}}\n\n"
    )
}

fn tiny_mp4(extra: usize, marker: u8) -> Vec<u8> {
    let mut b = vec![
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00, 0x00, 0x00, b'm', b'p',
        b'4', b'2', b'i', b's', b'o', b'm',
    ];
    b.extend(std::iter::repeat_n(marker, extra));
    b
}

fn tiny_mkv(extra: usize, marker: u8) -> Vec<u8> {
    let mut b = vec![0x1a, 0x45, 0xdf, 0xa3, 0x9f, 0x42, 0x86, 0x81, 0x01, 0x42, 0xf7, 0x81, 0x01];
    for i in 0..extra {
        b.push(match i % 4 {
            0 => 0x00,
            1 => marker,
            2 => 0xff,
            _ => 0x80,
        });
    }
    b
}

fn recovery_config(server: &MockServer, extra: Value) -> Value {
    let base = &server.base;
    let mut cfg = json!({
        "model": "google/gemini-2.5-pro",
        "models": {
            "google/gemini-2.5-pro": {
                "input": ["text", "image", "audio", "video"],
                "context_window": 1000000,
                "max_output": 8192,
            },
            "google-alt/gemini-alt": {
                "input": ["text", "image", "audio", "video"],
                "context_window": 1000000,
                "max_output": 8192,
            },
        },
        "providers": {
            "google-alt": {
                "api_key": "test-alt",
                "wire": "google-generate",
                "base_url": format!("{base}/alt-google"),
                "models": [
                    {
                        "model_id": "gemini-alt",
                        "input": ["text", "image", "audio", "video"],
                        "context_window": 1000000,
                        "max_output": 8192,
                    }
                ],
            }
        },
        "plugins": {
            "provider-google": { "base_url": format!("{base}/google") },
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

async fn recovery_host(env: &mut TestEnv, server: &MockServer, extra: Value) -> Arc<Host> {
    env.set_var("GEMINI_API_KEY", "test-google");
    let h = env
        .host()
        .builtins(&["session", "spill", "compact", "usage", "tools-apply-patch", "subagent", "agents"])
        .config(recovery_config(server, extra))
        .build_exposed()
        .await;
    global(&h, "LLM", h.service_table("llm").unwrap());
    global(&h, "TOOLS", h.service_table("tools").unwrap());
    global(&h, "SESSION", h.service_table("session").unwrap());
    global(&h, "AGENT", h.service_table("agent").unwrap());
    global(&h, "SPILL", h.service_table("spill").unwrap());
    global(&h, "SUBAGENT", h.service_table("subagent").unwrap());
    h
}

async fn eval_json(h: &Host, code: &str) -> Value {
    let v: mlua::Value = eval(h, code).await;
    mare_shared::lua::lua_to_json(h.lua(), v).unwrap()
}

async fn read_tool(h: &Host, path: &str) -> Value {
    let code = format!(
        r#"return TOOLS:execute({{ id = "read_" .. mare.crypto.random_hex(6), name = "read", arguments = {{ path = {p} }} }}, {{ on_state = function() return true end }})"#,
        p = serde_json::to_string(path).unwrap()
    );
    eval_json(h, &code).await
}

fn collect_inline_data(req: &Value) -> Vec<String> {
    req["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["parts"].as_array().into_iter().flatten())
        .filter_map(|p| p["inlineData"]["data"].as_str().map(str::to_owned))
        .collect()
}

fn collect_texts(req: &Value) -> Vec<String> {
    req["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["parts"].as_array().into_iter().flatten())
        .filter_map(|p| {
            if let Some(t) = p["text"].as_str() {
                Some(t.to_owned())
            } else if p["functionResponse"].is_object() {
                Some(p["functionResponse"]["response"].to_string())
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn two_8mib_clips_keep_newest_and_reread_sends_first_again() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::sse(google_tool_read_sse("c1", "a.mp4")),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(google_tool_read_sse("c2", "b.mp4")),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(google_tool_read_sse("c3", "a.mp4")),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        // Default 20 MiB budget: each 8 MiB clip is ~10.7 MiB on the wire (> half of 20 MiB).
        let h = recovery_host(&mut env, &server, json!({})).await;

        let size = 8 * 1024 * 1024;
        let a_bytes = tiny_mp4(size - 24, 0x41);
        let b_bytes = tiny_mp4(size - 24, 0x42);
        let a_b64 = base64::engine::general_purpose::STANDARD.encode(&a_bytes);
        let b_b64 = base64::engine::general_purpose::STANDARD.encode(&b_bytes);
        std::fs::write(env.work.path().join("a.mp4"), &a_bytes).unwrap();
        std::fs::write(env.work.path().join("b.mp4"), &b_bytes).unwrap();

        // Turn 1: read a.mp4 -> sent inline.
        eval_json(&h, r#"local r = AGENT:prompt("read a.mp4"); return AGENT:wait(r.turn_id)"#).await;
        // Turn 2: read b.mp4 -> a.mp4 dropped, b.mp4 MUST stay inline.
        eval_json(&h, r#"local r = AGENT:prompt("read b.mp4"); return AGENT:wait(r.turn_id)"#).await;
        // Turn 3: read a.mp4 again (new spill_id) -> old a.mp4 stays dropped, b.mp4 dropped, new a.mp4 sent inline.
        eval_json(&h, r#"local r = AGENT:prompt("read a.mp4 again"); return AGENT:wait(r.turn_id)"#).await;

        let reqs = server.requests();
        assert_eq!(reqs.len(), 6, "3 turns x (tool_call + post-read)");

        let r1_inline = collect_inline_data(&reqs[1].json());
        assert_eq!(r1_inline.len(), 1, "turn 1 must send a.mp4 inline");
        assert_eq!(r1_inline[0], a_b64, "turn 1 inline data must match a.mp4");

        let r2_json = reqs[3].json();
        let r2_inline = collect_inline_data(&r2_json);
        assert_eq!(r2_inline.len(), 1, "turn 2 must keep newest clip b.mp4 inline");
        assert_eq!(r2_inline[0], b_b64, "turn 2 inline data must match b.mp4");
        let r2_texts = collect_texts(&r2_json).join("\n");
        assert!(!r2_texts.contains("omitted: omitted"), "placeholder must not repeat omitted: {r2_texts}");
        assert!(
            r2_texts.contains("a.mp4")
                && r2_texts.contains("to keep the request within the media size limit; read the file again if you still need it"),
            "dropped a.mp4 placeholder must tell model it can re-read: {r2_texts}"
        );

        let r3_json = reqs[5].json();
        let r3_inline = collect_inline_data(&r3_json);
        assert_eq!(r3_inline.len(), 1, "turn 3 must send the re-read a.mp4 inline");
        assert_eq!(r3_inline[0], a_b64, "turn 3 inline data must match a.mp4");
        let r3_texts = collect_texts(&r3_json).join("\n");
        assert!(!r3_texts.contains("omitted: omitted"), "placeholder must not repeat omitted: {r3_texts}");
        assert!(
            r3_texts.contains("b.mp4") && r3_texts.contains("read the file again if you still need it"),
            "dropped b.mp4 placeholder must tell model it can re-read: {r3_texts}"
        );

        // A block without `path` must not instruct the model to read the file again.
        let no_path_text: String = eval(
            &h,
            r#"
            local media = require("llm.media")
            local m = assert(LLM:resolve("google/gemini-2.5-pro"))
            local b = media.hydrate_block(
                { type = "video", mime = "video/mp4", spill_id = "spill:v1:abc", sha256 = string.rep("0", 64), size = 100, name = "clip.mp4" },
                m,
                { purpose = "agent", wire_media = { video = true }, media_omit = { ["spill:v1:abc"] = "budget" } }
            )
            return b.text
            "#,
        )
        .await;
        assert!(!no_path_text.contains("omitted: omitted"), "{no_path_text}");
        assert!(!no_path_text.contains("read the file again"), "pathless block must not say re-read: {no_path_text}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn images_plus_clip_over_limit_offloads_images_and_keeps_newest_clip() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(GOOGLE_TEXT_SSE)]);
        let h = recovery_host(&mut env, &server, json!({ "plugins": { "agent": { "max_image_wire_bytes": 20000 } } }))
            .await;

        // Image = 14_000 wire bytes, clip = 7_500 raw (~10_000 wire bytes). Total = 24_000 > 20_000.
        // Clip fits alone (10_000 <= 20_000), so image must be offloaded and clip kept inline.
        let img_b64 = "A".repeat(14_000);
        let clip_bytes = tiny_mp4(7500 - 24, 0x55);
        let clip_b64 = base64::engine::general_purpose::STANDARD.encode(&clip_bytes);
        std::fs::write(env.work.path().join("only.mp4"), &clip_bytes).unwrap();
        let clip_res = read_tool(&h, "only.mp4").await;
        assert_ne!(clip_res["is_error"], true, "{clip_res}");
        let clip_json = serde_json::to_string(&clip_res["content"][1]).unwrap();

        eval_json(
            &h,
            &format!(
                r#"
                AGENT:append({{ role = "user", content = {{
                    {{ type = "text", text = "check both" }},
                    {{ type = "image", mime = "image/png", data = "{img_b64}" }},
                    mare.json.decode({clip_q}),
                }} }})
                local r = AGENT:prompt("describe")
                return AGENT:wait(r.turn_id)
                "#,
                clip_q = serde_json::to_string(&clip_json).unwrap(),
            ),
        )
        .await;

        let req = server.requests()[0].json();
        let inlines = collect_inline_data(&req);
        assert_eq!(inlines.len(), 1, "only clip.mp4 should remain inline after offloading image: {req}");
        assert_eq!(inlines[0], clip_b64, "inline data must be clip.mp4");
        let texts = collect_texts(&req).join("\n");
        assert!(!texts.contains("media size limit"), "newest clip must not be budget-dropped: {texts}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn refused_clip_retries_once_persists_across_resume_fork_compaction_and_provider_switch() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let refused_body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Unsupported MIME type: video/x-matroska"
            }
        })
        .to_string();
        server.route(
            "/google",
            vec![
                // Turn 1: good.mp4 accepted
                Resp::sse(google_tool_read_sse("g1", "good.mp4")),
                Resp::sse(GOOGLE_TEXT_SSE),
                // Turn 2: bad.mkv refused once, then retried with placeholder
                Resp::sse(google_tool_read_sse("b1", "bad.mkv")),
                Resp::status(400, refused_body.clone()),
                Resp::sse(GOOGLE_TEXT_SSE),
                // Turn 3: re-read bad.mkv on google -> tool returns error, no inline bytes
                Resp::sse(google_tool_read_sse("rr1", "bad.mkv")),
                Resp::sse(GOOGLE_TEXT_SSE),
                // Turn 4: re-read bad-copy.mkv (same sha256) on google -> tool returns error
                Resp::sse(google_tool_read_sse("rr2", "bad-copy.mkv")),
                Resp::sse(GOOGLE_TEXT_SSE),
                // Compaction request (side/compact)
                Resp::sse(GOOGLE_TEXT_SSE),
                // Resume (h2) on google
                Resp::sse(GOOGLE_TEXT_SSE),
                // Fork on google: re-read bad.mkv -> refused, keeps good.mp4 inline
                Resp::sse(google_tool_read_sse("fr1", "bad.mkv")),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        server
            .route("/alt-google", vec![Resp::sse(google_tool_read_sse("ar1", "bad.mkv")), Resp::sse(GOOGLE_TEXT_SSE)]);
        let h = recovery_host(&mut env, &server, json!({})).await;

        let good_bytes = tiny_mp4(64, 0x31);
        let bad_bytes = tiny_mkv(64, 0x32);
        let good_b64 = base64::engine::general_purpose::STANDARD.encode(&good_bytes);
        let bad_b64 = base64::engine::general_purpose::STANDARD.encode(&bad_bytes);
        std::fs::write(env.work.path().join("good.mp4"), &good_bytes).unwrap();
        std::fs::write(env.work.path().join("bad.mkv"), &bad_bytes).unwrap();
        std::fs::write(env.work.path().join("bad-copy.mkv"), &bad_bytes).unwrap();

        // Capture host/notice events.
        eval_json(
            &h,
            r#"
            NOTICES = {}
            C.cordis:on("host/notice", function(ev) NOTICES[#NOTICES + 1] = ev end)
            return true
            "#,
        )
        .await;

        // Turn 1: good.mp4 is accepted by google.
        eval_json(&h, r#"local r = AGENT:prompt("read good.mp4"); return AGENT:wait(r.turn_id)"#).await;

        // Turn 2: bad.mkv is refused with 400 Unsupported MIME type, retried once with placeholder.
        let t2 = eval_json(&h, r#"local r = AGENT:prompt("read bad.mkv"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t2["termination_reason"], "completed", "turn 2 must recover via retry: {t2}");

        let notices = eval_json(&h, r#"return NOTICES"#).await;
        assert!(
            notices.as_array().unwrap().iter().any(|n| {
                n["level"] == "info"
                    && n["text"].as_str().unwrap_or("").contains("bad.mkv")
                    && n["text"].as_str().unwrap_or("").contains("refused")
            }),
            "expected info host/notice naming bad.mkv: {notices}"
        );

        let reqs = server.requests();
        assert_eq!(reqs.len(), 5, "turn1(2) + turn2(tool_call + 400 + retry)");
        let retry_req = reqs[4].json();
        let retry_inlines = collect_inline_data(&retry_req);
        assert_eq!(
            retry_inlines,
            vec![good_b64.clone()],
            "accepted good.mp4 must stay inline while bad.mkv is omitted"
        );
        let retry_texts = collect_texts(&retry_req).join("\n");
        assert!(
            retry_texts.contains("bad.mkv") && retry_texts.contains("the provider refused it"),
            "retry must replace bad.mkv with refused placeholder: {retry_texts}"
        );

        // Verify media/rejected-v1 record was persisted with provider = "google".
        let records = eval_json(
            &h,
            r#"return require("mare_lib").all_records(SESSION, "media/rejected-v1", { branch = "current" })"#,
        )
        .await;
        let recs = records.as_array().unwrap();
        assert_eq!(recs.len(), 1, "expected 1 media/rejected-v1 record: {records}");
        assert_eq!(recs[0]["provider"], "google");
        assert_eq!(recs[0]["kind"], "video");
        assert!(recs[0]["key"].as_str().unwrap().starts_with("spill:v1:"));
        assert_eq!(recs[0]["sha256"].as_str().unwrap().len(), 64);

        // Re-reading bad.mkv or a renamed copy with identical bytes on google MUST be refused.
        let t3 = eval_json(&h, r#"local r = AGENT:prompt("re-read bad.mkv"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t3["termination_reason"], "completed", "{t3}");
        let rr1_msg = t3["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool_result" && m["tool_call_id"] == "rr1")
            .expect("rr1 tool_result");
        assert_eq!(rr1_msg["is_error"], true, "re-reading refused clip on same provider must fail: {rr1_msg}");
        let rr1_text = rr1_msg["content"][0]["text"].as_str().unwrap_or("");
        assert!(rr1_text.contains("google") && rr1_text.contains("previously refused"), "{rr1_text}");

        let t4 = eval_json(&h, r#"local r = AGENT:prompt("re-read bad-copy.mkv"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t4["termination_reason"], "completed", "{t4}");
        let rr2_msg = t4["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool_result" && m["tool_call_id"] == "rr2")
            .expect("rr2 tool_result");
        assert_eq!(rr2_msg["is_error"], true, "renamed copy with same sha256 must also fail: {rr2_msg}");

        // Follow-up request kept good.mp4 inline and bad.mkv as placeholder.
        let req3 = server.requests()[6].json();
        assert_eq!(collect_inline_data(&req3), vec![good_b64.clone()]);
        assert!(collect_texts(&req3).join("\n").contains("the provider refused it"));

        // Compaction request sends placeholders (never bytes).
        eval_json(
            &h,
            r#"
            local m = assert(LLM:resolve("google/gemini-2.5-pro"))
            LLM:stream({ model = m, purpose = "compact", messages = AGENT:messages() }, function() end)
            return true
            "#,
        )
        .await;
        let compact_req = server.requests()[9].json();
        assert!(collect_inline_data(&compact_req).is_empty(), "compaction must never send inline media");

        // Save session path & id for resume + fork.
        let info = eval_json(&h, r#"return SESSION:info()"#).await;
        let session_file = info["path"].as_str().unwrap().to_owned();
        let parent_id = info["session_id"].as_str().unwrap().to_owned();
        h.shutdown().await;

        // Resume original session in fresh host h2 -> bad.mkv stays placeholder, good.mp4 stays inline.
        let h2 = recovery_host(&mut env, &server, json!({})).await;
        eval_json(
            &h2,
            &format!(
                r#"SESSION:switch({{ kind = "load", path = {p} }}); return true"#,
                p = serde_json::to_string(&session_file).unwrap()
            ),
        )
        .await;
        let t_resume = eval_json(&h2, r#"local r = AGENT:prompt("after resume"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t_resume["termination_reason"], "completed", "{t_resume}");
        let resume_req = server.requests()[10].json();
        assert_eq!(collect_inline_data(&resume_req), vec![good_b64.clone()]);
        assert!(collect_texts(&resume_req).join("\n").contains("the provider refused it"));

        // Fork the session after refusal -> inherits media/rejected-v1, keeps bad.mkv as placeholder and refuses re-read.
        let pid_q = serde_json::to_string(&parent_id).unwrap();
        eval_json(&h2, &format!(r#"SESSION:switch({{ kind = "fork", session_id = {pid_q} }}); return true"#)).await;
        let t_fork = eval_json(&h2, r#"local r = AGENT:prompt("in fork"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t_fork["termination_reason"], "completed", "{t_fork}");
        let fr1_msg = t_fork["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool_result" && m["tool_call_id"] == "fr1")
            .expect("fr1 tool_result");
        assert_eq!(fr1_msg["is_error"], true, "fork must inherit refusal: {fr1_msg}");
        let fork_req = server.requests()[12].json();
        assert_eq!(collect_inline_data(&fork_req), vec![good_b64]);
        assert!(collect_texts(&fork_req).join("\n").contains("the provider refused it"));

        // Switch to another provider (google-alt) that accepts video -> read succeeds and clip is sent inline!
        eval_json(&h2, r#"assert(LLM:set_model("google-alt/gemini-alt")); return true"#).await;
        let t_alt = eval_json(&h2, r#"local r = AGENT:prompt("check alt"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t_alt["termination_reason"], "completed", "{t_alt}");
        let ar1_msg = t_alt["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool_result" && m["tool_call_id"] == "ar1")
            .expect("ar1 tool_result");
        assert_ne!(ar1_msg["is_error"], true, "different provider must allow reading bad.mkv: {ar1_msg}");
        let alt_req = server.requests()[14].json();
        let alt_inlines = collect_inline_data(&alt_req);
        assert!(alt_inlines.contains(&bad_b64), "google-alt must receive bad.mkv inline: {alt_req}");

        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn refused_retry_stops_after_one_attempt_and_interrupt_preserves_rejection() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let refused_body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Unsupported MIME type: video/x-matroska"
            }
        })
        .to_string();
        let release_retry = Arc::new(tokio::sync::Notify::new());
        server.route(
            "/google",
            vec![
                // Part A: refusal on initial AND retry -> stops after 2 requests (no loop).
                Resp::status(400, refused_body.clone()),
                Resp::status(400, refused_body.clone()),
                // Part B: refusal triggers retry, retry is held and interrupted.
                Resp::status(400, refused_body),
                Resp::sse(GOOGLE_TEXT_SSE).hold(release_retry.clone()),
                // Follow-up after interrupt succeeds with placeholder.
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        let h = recovery_host(&mut env, &server, json!({})).await;

        std::fs::write(env.work.path().join("bad1.mkv"), tiny_mkv(64, 0x11)).unwrap();
        std::fs::write(env.work.path().join("bad2.mkv"), tiny_mkv(64, 0x22)).unwrap();
        let bad1 = read_tool(&h, "bad1.mkv").await;
        assert_ne!(bad1["is_error"], true, "{bad1}");
        let bad1_json = serde_json::to_string(&bad1["content"][1]).unwrap();
        let bad2 = read_tool(&h, "bad2.mkv").await;
        assert_ne!(bad2["is_error"], true, "{bad2}");
        let bad2_json = serde_json::to_string(&bad2["content"][1]).unwrap();

        let res_a = eval_json(
            &h,
            &format!(
                r#"
                AGENT:append({{ role = "user", content = {{ {{ type = "text", text = "a" }}, mare.json.decode({q}) }} }})
                local r = AGENT:prompt("run a")
                return AGENT:wait(r.turn_id)
                "#,
                q = serde_json::to_string(&bad1_json).unwrap(),
            ),
        )
        .await;
        assert_eq!(server.requests().len(), 2, "must stop after 1 retry when retry is also refused");
        assert_eq!(res_a["termination_reason"], "error", "{res_a}");
        assert!(
            res_a["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("Unsupported MIME type: video/x-matroska"),
            "error must be shown to user: {res_a}"
        );

        // Part B: interrupt during the retry leaves rejection persisted for the next turn.
        let turn_id: String = eval(
            &h,
            &format!(
                r#"
                AGENT:append({{ role = "user", content = {{ {{ type = "text", text = "b" }}, mare.json.decode({q}) }} }})
                local r = AGENT:prompt("run b")
                return r.turn_id
                "#,
                q = serde_json::to_string(&bad2_json).unwrap(),
            ),
        )
        .await;

        // Wait until the held retry request (index 3, 4th total request) has arrived at the mock server.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while server.requests().len() < 4 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(server.requests().len(), 4, "retry request must have started before abort");
        assert!(collect_inline_data(&server.requests()[3].json()).is_empty(), "held retry must already omit bad2.mkv");

        h.abort().await.unwrap();
        release_retry.notify_waiters();
        let res_b = eval_json(&h, &format!(r#"return AGENT:wait({t})"#, t = serde_json::to_string(&turn_id).unwrap())).await;
        assert_eq!(res_b["termination_reason"], "interrupted", "{res_b}");

        // Next turn sends bad2.mkv as placeholder and succeeds cleanly (no repeat 400).
        let res_after = eval_json(&h, r#"local r = AGENT:prompt("after interrupt"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(res_after["termination_reason"], "completed", "{res_after}");
        let req_after = server.requests()[4].json();
        assert!(collect_inline_data(&req_after).is_empty(), "bad2.mkv must stay omitted after interrupt");
        assert!(collect_texts(&req_after).join("\n").contains("the provider refused it"));

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn subagent_refusal_retries_with_placeholder() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let refused_body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Unsupported MIME type: video/x-matroska"
            }
        })
        .to_string();
        server.route(
            "/google",
            vec![
                Resp::sse(google_tool_read_sse("s1", "sub.mkv")),
                Resp::status(400, refused_body),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        let h = recovery_host(&mut env, &server, json!({})).await;
        std::fs::write(env.work.path().join("sub.mkv"), tiny_mkv(64, 0x77)).unwrap();

        let out = eval_json(
            &h,
            r#"
            local run = SUBAGENT:start({ prompt = "read sub.mkv", model = "google/gemini-2.5-pro", fork = "none" })
            return SUBAGENT:wait(run.subagent_id, { timeout_ms = 15000 })
            "#,
        )
        .await;
        assert_eq!(out["status"], "completed", "subagent must recover from refused clip: {out}");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 3, "subagent: tool_call + 400 + retry");
        assert_eq!(collect_inline_data(&reqs[1].json()).len(), 1, "first attempt sent sub.mkv inline");
        assert!(collect_inline_data(&reqs[2].json()).is_empty(), "retry must omit sub.mkv");
        assert!(
            collect_texts(&reqs[2].json()).join("\n").contains("the provider refused it"),
            "retry must carry refused placeholder"
        );

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn forked_subagent_inherits_parent_clip_from_spill() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::sse(google_tool_read_sse("p1", "parent.mp4")),
                Resp::sse(GOOGLE_TEXT_SSE),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        let h = recovery_host(&mut env, &server, json!({})).await;
        let mp4_bytes = tiny_mp4(64, 0x44);
        let mp4_b64 = base64::engine::general_purpose::STANDARD.encode(&mp4_bytes);
        std::fs::write(env.work.path().join("parent.mp4"), &mp4_bytes).unwrap();

        let t1 = eval_json(&h, r#"local r = AGENT:prompt("read parent.mp4"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t1["termination_reason"], "completed", "{t1}");

        let out = eval_json(
            &h,
            r#"
            local run = SUBAGENT:start({ prompt = "inspect parent.mp4", model = "google/gemini-2.5-pro", fork = "all" })
            return SUBAGENT:wait(run.subagent_id, { timeout_ms = 15000 })
            "#,
        )
        .await;
        assert_eq!(out["status"], "completed", "{out}");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 3, "parent(2) + forked subagent(1)");
        let child_req = reqs[2].json();
        assert_eq!(
            collect_inline_data(&child_req),
            vec![mp4_b64],
            "forked subagent must inherit parent spill ownership and send parent.mp4 inline: {child_req}"
        );

        h.shutdown().await;
    })
    .await
}

fn google_two_read_sse(c1: &str, p1: &str, c2: &str, p2: &str) -> String {
    format!(
        "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"functionCall\":{{\"id\":\"{c1}\",\"name\":\"read\",\"args\":{{\"path\":\"{p1}\"}}}}}},{{\"functionCall\":{{\"id\":\"{c2}\",\"name\":\"read\",\"args\":{{\"path\":\"{p2}\"}}}}}}]}},\"finishReason\":\"STOP\"}}],\"usageMetadata\":{{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}}}\n\n"
    )
}

#[tokio::test]
async fn named_mime_refusal_only_rejects_matching_clip_and_keeps_good_clip_inline() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let refused_body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Unsupported MIME type: video/X-Matroska; codecs=vp9"
            }
        })
        .to_string();
        server.route(
            "/google",
            vec![
                // Turn 1: read s.mp4 and t.mkv together; provider rejects video/x-matroska, retry keeps s.mp4 inline.
                Resp::sse(google_two_read_sse("nm1", "s.mp4", "nm2", "t.mkv")),
                Resp::status(400, refused_body),
                Resp::sse(GOOGLE_TEXT_SSE),
                // Turn 2: follow-up still sends s.mp4 inline and t.mkv as placeholder.
                Resp::sse(GOOGLE_TEXT_SSE),
                // Turn 3: re-read s.mp4 succeeds (not blocked).
                Resp::sse(google_tool_read_sse("nm3", "s.mp4")),
                Resp::sse(GOOGLE_TEXT_SSE),
                // Turn 4: re-read t.mkv is refused (blocked by exact MIME match).
                Resp::sse(google_tool_read_sse("nm4", "t.mkv")),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        let h = recovery_host(&mut env, &server, json!({})).await;
        let s_bytes = tiny_mp4(64, 0x61);
        let t_bytes = tiny_mkv(64, 0x62);
        let s_b64 = base64::engine::general_purpose::STANDARD.encode(&s_bytes);
        std::fs::write(env.work.path().join("s.mp4"), &s_bytes).unwrap();
        std::fs::write(env.work.path().join("t.mkv"), &t_bytes).unwrap();

        eval_json(
            &h,
            r#"NOTICES = {}; C.cordis:on("host/notice", function(ev) NOTICES[#NOTICES + 1] = ev end); return true"#,
        )
        .await;

        let t1 = eval_json(&h, r#"local r = AGENT:prompt("read s and t"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t1["termination_reason"], "completed", "{t1}");

        // Notice must name t.mkv and must not blame s.mp4.
        let notices = eval_json(&h, r#"return NOTICES"#).await;
        assert!(
            notices.as_array().unwrap().iter().any(|n| {
                let text = n["text"].as_str().unwrap_or("");
                n["level"] == "info" && text.contains("t.mkv") && !text.contains("s.mp4")
            }),
            "expected notice naming only t.mkv: {notices}"
        );

        let reqs = server.requests();
        // Retry (index 2): s.mp4 stays inline, t.mkv is replaced.
        let retry = reqs[2].json();
        assert_eq!(collect_inline_data(&retry), vec![s_b64.clone()], "retry must keep good s.mp4 inline: {retry}");
        let retry_texts = collect_texts(&retry).join("\n");
        assert!(retry_texts.contains("t.mkv") && retry_texts.contains("the provider refused it"), "{retry_texts}");

        // Only 1 media/rejected-v1 record, for t.mkv with block_reread = true.
        let recs = eval_json(
            &h,
            r#"return require("mare_lib").all_records(SESSION, "media/rejected-v1", { branch = "current" })"#,
        )
        .await;
        let arr = recs.as_array().unwrap();
        assert_eq!(arr.len(), 1, "only matching clip may be recorded: {recs}");
        assert_eq!(arr[0]["name"], "t.mkv");
        assert_eq!(arr[0]["block_reread"], true);

        // Turn 2: s.mp4 still inline, t.mkv still placeholder.
        let t2 = eval_json(&h, r#"local r = AGENT:prompt("next"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t2["termination_reason"], "completed", "{t2}");
        assert_eq!(collect_inline_data(&reqs_at(&server, 3)), vec![s_b64.clone()]);
        assert!(collect_texts(&reqs_at(&server, 3)).join("\n").contains("the provider refused it"));

        // Turn 3: re-reading s.mp4 succeeds.
        let t3 = eval_json(&h, r#"local r = AGENT:prompt("reread s"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t3["termination_reason"], "completed", "{t3}");
        let nm3 = t3["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool_result" && m["tool_call_id"] == "nm3")
            .expect("nm3");
        assert_ne!(nm3["is_error"], true, "good s.mp4 must stay readable: {nm3}");

        // Turn 4: re-reading t.mkv is refused.
        let t4 = eval_json(&h, r#"local r = AGENT:prompt("reread t"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t4["termination_reason"], "completed", "{t4}");
        let nm4 = t4["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool_result" && m["tool_call_id"] == "nm4")
            .expect("nm4");
        assert_eq!(nm4["is_error"], true, "refused t.mkv must stay blocked: {nm4}");
        let nm4_text = nm4["content"][0]["text"].as_str().unwrap_or("");
        assert!(nm4_text.contains("google") && nm4_text.contains("previously refused"), "{nm4_text}");

        h.shutdown().await;
    })
    .await
}

fn reqs_at(server: &MockServer, idx: usize) -> Value {
    server.requests()[idx].json()
}

#[tokio::test]
async fn unnamed_mime_multi_clip_refusal_replaces_both_without_blocking_reread() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let refused_body = json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Unsupported video input."
            }
        })
        .to_string();
        server.route(
            "/google",
            vec![
                // Turn 1: two video clips, unnamed refusal -> both replaced on retry.
                Resp::sse(google_two_read_sse("um1", "u.mp4", "um2", "v.mkv")),
                Resp::status(400, refused_body),
                Resp::sse(GOOGLE_TEXT_SSE),
                // Turn 2: re-read u.mp4 succeeds and fresh occurrence is sent inline.
                Resp::sse(google_tool_read_sse("um3", "u.mp4")),
                Resp::sse(GOOGLE_TEXT_SSE),
            ],
        );
        let h = recovery_host(&mut env, &server, json!({})).await;
        let u_bytes = tiny_mp4(64, 0x71);
        let v_bytes = tiny_mkv(64, 0x72);
        let u_b64 = base64::engine::general_purpose::STANDARD.encode(&u_bytes);
        std::fs::write(env.work.path().join("u.mp4"), &u_bytes).unwrap();
        std::fs::write(env.work.path().join("v.mkv"), &v_bytes).unwrap();

        let t1 = eval_json(&h, r#"local r = AGENT:prompt("read u and v"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t1["termination_reason"], "completed", "{t1}");

        // Retry (index 2): both occurrences replaced.
        let retry = reqs_at(&server, 2);
        assert!(collect_inline_data(&retry).is_empty(), "both ambiguous suspects must be omitted on retry: {retry}");
        let retry_texts = collect_texts(&retry).join("\n");
        assert!(retry_texts.contains("u.mp4") && retry_texts.contains("v.mkv"), "{retry_texts}");

        // Both records exist with block_reread = false.
        let recs = eval_json(
            &h,
            r#"return require("mare_lib").all_records(SESSION, "media/rejected-v1", { branch = "current" })"#,
        )
        .await;
        let arr = recs.as_array().unwrap();
        assert_eq!(arr.len(), 2, "expected 2 records: {recs}");
        assert!(
            arr.iter().all(|r| r["block_reread"] == false),
            "ambiguous multi-suspect records must not block re-read: {recs}"
        );

        // Turn 2: re-reading u.mp4 succeeds and sends the new occurrence inline.
        let t2 = eval_json(&h, r#"local r = AGENT:prompt("reread u"); return AGENT:wait(r.turn_id)"#).await;
        assert_eq!(t2["termination_reason"], "completed", "{t2}");
        let um3 = t2["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool_result" && m["tool_call_id"] == "um3")
            .expect("um3");
        assert_ne!(um3["is_error"], true, "re-reading u.mp4 must be allowed after ambiguous refusal: {um3}");
        let after_reread = reqs_at(&server, 4);
        assert_eq!(
            collect_inline_data(&after_reread),
            vec![u_b64],
            "new u.mp4 occurrence must be sent inline: {after_reread}"
        );

        h.shutdown().await;
    })
    .await
}
