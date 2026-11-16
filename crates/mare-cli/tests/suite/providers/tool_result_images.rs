//! Regression tests for PROV-I1: `tool_result` images are preserved across all provider wires
//! (Anthropic Messages, Google Gemini >= 3 and < 3, and OpenAI-compatible Chat Completions).
//!
//! Reference tests & implementations:
//! - Anthropic: pi `packages/ai/src/api/anthropic-messages.ts:161-198` & `:1603-1610`
//! - Google: pi `packages/ai/src/api/google-shared.ts:285-340`
//! - OpenAI-compat: pi `packages/ai/src/api/openai-completions.ts:1405-1470`

use super::*;

async fn stream_history(h: &Host, model: &str, history_lua: &str) {
    let code = format!(
        r#"
local ref = ...
local m = assert(LLM:resolve(nil, ref), "unknown model " .. ref)
local history = {history_lua}
return LLM:stream(nil, {{
  model = m,
  system = "SYSTEM-PROMPT",
  messages = history,
  tools = {{ {{ name = "read", description = "Read a file", parameters = {{ type = "object", properties = {{ path = {{ type = "string" }} }}, required = {{ "path" }} }} }} }},
}}, function() end)
"#
    );
    let f = h.lua().load(&code).into_function().unwrap();
    let _: mlua::Value = f.call_async(model).await.unwrap_or_else(|e| panic!("{model}: {e}"));
}

#[tokio::test]
async fn anthropic_non_error_tool_result_with_text_and_image_emits_content_array() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        stream_history(
            &h,
            "anthropic/claude-sonnet-5-5",
            r#"{
              { role = "user", content = { { type = "text", text = "look at this" } } },
              { role = "assistant", provider = "anthropic", content = {
                  { type = "tool_call", id = "call_1", name = "read", arguments = { path = "shot.png" } } } },
              { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
                  { type = "text", text = "Image shot.png (800x600)" },
                  { type = "image", data = "AAAA", mime = "image/png" } } },
            }"#,
        )
        .await;

        let body = server.requests().pop().unwrap().json();
        let msgs = body["messages"].as_array().unwrap();
        let user_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(user_blocks.len(), 1, "should not displace non-error tool_result images: {user_blocks:?}");
        let tr = &user_blocks[0];
        assert_eq!(tr["type"], "tool_result");
        assert_eq!(tr["is_error"], false);
        let content = tr["content"].as_array().expect("tool_result content must be block array");
        assert_eq!(
            content,
            &vec![
                json!({ "type": "text", "text": "Image shot.png (800x600)" }),
                json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } }),
            ]
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn anthropic_non_error_tool_result_image_only_adds_placeholder_text() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic-text.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        stream_history(
            &h,
            "anthropic/claude-sonnet-5-5",
            r#"{
              { role = "user", content = { { type = "text", text = "look" } } },
              { role = "assistant", provider = "anthropic", content = {
                  { type = "tool_call", id = "call_1", name = "read", arguments = { path = "shot.jpg" } } } },
              { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
                  { type = "image", data = "BBBB", mime = "image/jpeg" } } },
            }"#,
        )
        .await;

        let body = server.requests().pop().unwrap().json();
        let tr = &body["messages"][2]["content"][0];
        let content = tr["content"].as_array().expect("tool_result content must be block array");
        assert_eq!(
            content,
            &vec![
                json!({ "type": "text", "text": "(see attached image)" }),
                json!({ "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": "BBBB" } }),
            ]
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn google_gemini_3_embeds_tool_result_images_in_function_response_parts() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        stream_history(
            &h,
            "google/gemini-3-pro-preview",
            r#"{
              { role = "user", content = { { type = "text", text = "look" } } },
              { role = "assistant", provider = "other", content = {
                  { type = "tool_call", id = "call_1", name = "read", arguments = { path = "a.png" } },
                  { type = "tool_call", id = "call_2", name = "read", arguments = { path = "b.png" } } } },
              { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
                  { type = "text", text = "Image a.png" },
                  { type = "image", data = "AAAA", mime = "image/png" } } },
              { role = "tool_result", tool_call_id = "call_2", tool_name = "read", content = {
                  { type = "image", data = "BBBB", mime = "image/jpeg" } } },
            }"#,
        )
        .await;

        let body = server.requests().pop().unwrap().json();
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3, "Gemini 3 must not append separate user image turn: {contents:?}");
        let parts = contents[2]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0]["functionResponse"],
            json!({
                "id": "call_1",
                "name": "read",
                "response": { "output": "Image a.png" },
                "parts": [{ "inlineData": { "mimeType": "image/png", "data": "AAAA" } }]
            })
        );
        assert_eq!(
            parts[1]["functionResponse"],
            json!({
                "id": "call_2",
                "name": "read",
                "response": { "output": "(see attached image)" },
                "parts": [{ "inlineData": { "mimeType": "image/jpeg", "data": "BBBB" } }]
            })
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn google_gemini_2_5_appends_separate_user_turn_for_tool_result_images() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        stream_history(
            &h,
            "google/gemini-2.5-pro",
            r#"{
              { role = "user", content = { { type = "text", text = "look" } } },
              { role = "assistant", provider = "other", content = {
                  { type = "tool_call", id = "call_1", name = "read", arguments = { path = "a.png" } },
                  { type = "tool_call", id = "call_2", name = "read", arguments = { path = "b.png" } } } },
              { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
                  { type = "text", text = "Image a.png" },
                  { type = "image", data = "AAAA", mime = "image/png" } } },
              { role = "tool_result", tool_call_id = "call_2", tool_name = "read", content = {
                  { type = "image", data = "BBBB", mime = "image/jpeg" } } },
            }"#,
        )
        .await;

        let body = server.requests().pop().unwrap().json();
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 4, "Gemini 2.5 must append a separate user image turn: {contents:?}");
        let fn_parts = contents[2]["parts"].as_array().unwrap();
        assert!(fn_parts[0]["functionResponse"].get("parts").is_none());
        assert_eq!(fn_parts[0]["functionResponse"]["response"], json!({ "output": "Image a.png" }));
        assert!(fn_parts[1]["functionResponse"].get("parts").is_none());
        assert_eq!(fn_parts[1]["functionResponse"]["response"], json!({ "output": "(see attached image)" }));

        assert_eq!(contents[3]["role"], "user");
        assert_eq!(
            contents[3]["parts"],
            json!([
                { "text": "Tool result image:" },
                { "inlineData": { "mimeType": "image/png", "data": "AAAA" } },
                { "inlineData": { "mimeType": "image/jpeg", "data": "BBBB" } },
            ])
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn google_non_vision_model_downgrades_tool_result_images_to_text() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/google", vec![Resp::sse(fixture("google.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "models": { "google/gemini-2.5-pro": { "images": false } } }))
            .await;

        stream_history(
            &h,
            "google/gemini-2.5-pro",
            r#"{
              { role = "user", content = { { type = "text", text = "look" } } },
              { role = "assistant", provider = "other", content = {
                  { type = "tool_call", id = "call_1", name = "read", arguments = { path = "/tmp/shot.png" } } } },
              { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
                  { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
            }"#,
        )
        .await;

        let body = server.requests().pop().unwrap().json();
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3, "no-image model must not emit trailing image turn: {contents:?}");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["response"]["output"], "Attachment: /tmp/shot.png");
        assert!(!body.to_string().contains("inlineData"), "no-image model must not emit inlineData: {body}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_compat_tool_result_images_emit_trailing_user_message() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(&mut env, &server, json!({})).await;

        stream_history(
            &h,
            "deepseek/deepseek-reasoner",
            r#"{
              { role = "user", content = { { type = "text", text = "look" } } },
              { role = "assistant", provider = "other", content = {
                  { type = "tool_call", id = "call_1", name = "read", arguments = { path = "a.png" } },
                  { type = "tool_call", id = "call_2", name = "read", arguments = { path = "b.webp" } } } },
              { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
                  { type = "text", text = "Image a.png" },
                  { type = "image", data = "AAAA", mime = "image/png" } } },
              { role = "tool_result", tool_call_id = "call_2", tool_name = "read", content = {
                  { type = "image", data = "BBBB", mime = "image/webp" } } },
            }"#,
        )
        .await;

        let body = server.requests().pop().unwrap().json();
        let msgs = body["messages"].as_array().unwrap();
        // system, user, assistant, tool(call_1), tool(call_2), user(images)
        assert_eq!(msgs.len(), 6, "expected trailing user image message: {msgs:?}");
        assert_eq!(msgs[3], json!({ "role": "tool", "tool_call_id": "call_1", "content": "Image a.png" }));
        assert_eq!(msgs[4], json!({ "role": "tool", "tool_call_id": "call_2", "content": "(see attached image)" }));
        assert_eq!(
            msgs[5],
            json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "Attached image(s) from tool result:" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                    { "type": "image_url", "image_url": { "url": "data:image/webp;base64,BBBB" } },
                ]
            })
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn openai_compat_non_vision_model_downgrades_tool_result_images_to_text() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/compat", vec![Resp::sse(fixture("openai-compat.sse"))]);
        let h = provider_host(
            &mut env,
            &server,
            json!({ "models": { "deepseek/deepseek-reasoner": { "images": false } } }),
        )
        .await;

        stream_history(
            &h,
            "deepseek/deepseek-reasoner",
            r#"{
              { role = "user", content = { { type = "text", text = "look" } } },
              { role = "assistant", provider = "other", content = {
                  { type = "tool_call", id = "call_1", name = "read", arguments = { path = "/tmp/shot.png" } } } },
              { role = "tool_result", tool_call_id = "call_1", tool_name = "read", content = {
                  { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
            }"#,
        )
        .await;

        let body = server.requests().pop().unwrap().json();
        let msgs = body["messages"].as_array().unwrap();
        // system, user, assistant, tool(call_1)
        assert_eq!(msgs.len(), 4, "no-image model must not emit trailing user image message: {msgs:?}");
        assert_eq!(
            msgs[3],
            json!({ "role": "tool", "tool_call_id": "call_1", "content": "Attachment: /tmp/shot.png" })
        );
        assert!(!body.to_string().contains("image_url"), "no-image model must not emit image_url: {body}");
        h.shutdown().await;
    })
    .await
}
