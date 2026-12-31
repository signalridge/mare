//! C1a classifier tests for `llm/media_errors.lua` and `stream_result.lua` propagation.
//!
//! Reference tests:
//! - `codex-rs/core/tests/suite/scenarios_audio_file_tests.rs:1233-1235`
//!   (`audio_too_large` / `"The audio input is too long."`, HTTP 400 and SSE error).

use super::*;

#[tokio::test]
async fn codex_audio_refusal_bodies_classify_as_audio_not_overflow_or_image_limit() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai",
            vec![
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "type": "invalid_request_error",
                            "code": "audio_too_large",
                            "message": "The audio input is too long."
                        }
                    }).to_string(),
                ),
                Resp::status(
                    400,
                    json!({
                        "error": {
                            "type": "invalid_request_error",
                            "message": "The audio input is too long."
                        }
                    }).to_string(),
                ),
                Resp::sse(
                    "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"invalid_request_error\",\"code\":\"audio_too_large\",\"message\":\"The audio input is too long.\"}}}\n\n",
                ),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        for label in ["http_with_code", "http_without_code", "sse_with_code"] {
            let v: mlua::Value = eval(
                &h,
                r#"
                local m = assert(LLM:resolve("openai/gpt-6.1-terra"))
                return LLM:stream({
                    model = m,
                    messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                    purpose = "agent",
                }, function() end)
                "#,
            )
            .await;
            let msg = mare_shared::lua::lua_to_json(h.lua(), v).unwrap();
            assert_eq!(msg["stop_reason"], "error", "{label}: {msg}");
            assert_eq!(msg["error_kind"], "invalid", "{label} must stay invalid (not image_limit/overflow): {msg}");
            assert_eq!(
                msg["error_data"]["media_unsupported"], "audio",
                "{label} must propagate error_data.media_unsupported = audio: {msg}"
            );
            assert!(
                msg["error_data"]["image_unsupported"].is_null(),
                "{label} must not set image_unsupported: {msg}"
            );
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn media_classifier_distinguishes_audio_video_image_and_generation_errors() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/google",
            vec![
                Resp::status(
                    400,
                    json!({ "error": { "code": 400, "status": "INVALID_ARGUMENT", "message": "Unsupported MIME type: audio/flac" } }).to_string(),
                ),
                Resp::status(
                    400,
                    json!({ "error": { "code": 400, "status": "INVALID_ARGUMENT", "message": "Unsupported MIME type: video/x-msvideo" } }).to_string(),
                ),
                Resp::status(
                    400,
                    json!({ "error": { "code": 400, "status": "INVALID_ARGUMENT", "message": "video generation is not supported for this model" } }).to_string(),
                ),
                Resp::status(
                    400,
                    json!({ "error": { "code": 400, "status": "INVALID_ARGUMENT", "message": "this model does not support image input" } }).to_string(),
                ),
            ],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "retries": 0 } } })).await;

        let call = r#"
            local m = assert(LLM:resolve("google/gemini-2.5-pro"))
            return LLM:stream({
                model = m,
                messages = { { role = "user", content = { { type = "text", text = "hi" } } } },
                purpose = "agent",
            }, function() end)
        "#;

        let audio = mare_shared::lua::lua_to_json(h.lua(), eval::<mlua::Value>(&h, call).await).unwrap();
        assert_eq!(audio["error_kind"], "invalid", "{audio}");
        assert_eq!(audio["error_data"]["media_unsupported"], "audio", "{audio}");

        let video = mare_shared::lua::lua_to_json(h.lua(), eval::<mlua::Value>(&h, call).await).unwrap();
        assert_eq!(video["error_kind"], "invalid", "{video}");
        assert_eq!(video["error_data"]["media_unsupported"], "video", "{video}");

        let gen_err = mare_shared::lua::lua_to_json(h.lua(), eval::<mlua::Value>(&h, call).await).unwrap();
        assert!(gen_err["error_data"]["media_unsupported"].is_null(), "video generation must not classify: {gen_err}");

        let img = mare_shared::lua::lua_to_json(h.lua(), eval::<mlua::Value>(&h, call).await).unwrap();
        assert_eq!(img["error_kind"], "image_limit", "moved image refusal must still classify: {img}");
        assert_eq!(img["error_data"]["image_unsupported"], true, "{img}");
        assert!(img["error_data"]["media_unsupported"].is_null(), "{img}");

        h.shutdown().await;
    })
    .await
}
