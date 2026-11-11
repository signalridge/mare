//! Model switching and the model catalogue.

use super::*;

#[tokio::test]
async fn switching_models_converts_the_history_without_touching_it() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/anthropic", vec![Resp::sse(fixture("anthropic.sse"))]);
        let h = provider_host(&mut env, &server, json!({ "models": { "anthropic/claude-sonnet-5-5": { "images": false } } })).await;
        let (unchanged, n): (bool, i64) = eval(
            &h,
            r#"
local m = assert(LLM:resolve(nil, "anthropic/claude-sonnet-5-5"))
local long_id = "fc_" .. string.rep("x", 70) .. "|rs_1"
local history = {
  { role = "user", content = { { type = "text", text = "look" }, { type = "image", data = "AAAA", mime = "image/png", path = "/tmp/shot.png" } } },
  { role = "assistant", provider = "openai", model = "gpt-6.1-terra", content = {
      { type = "thinking", text = "Earlier reasoning.", signature = "enc-openai" },
      { type = "tool_call", id = long_id, name = "read", arguments = { path = "a" } },
      { type = "tool_call", id = "call_2", name = "apply_patch", arguments = { input = "*** Begin Patch" } } } },
  { role = "tool_result", tool_call_id = long_id, tool_name = "read", content = { { type = "text", text = "A" } } },
  { role = "tool_result", tool_call_id = "call_2", tool_name = "apply_patch", content = { { type = "text", text = "applied" } } },
  { role = "user", content = { { type = "text", text = "go on" } } },
}
local before = mare.json.encode(history)
LLM:stream(nil, { model = m, messages = history,
  tools = { { name = "read", description = "r", parameters = { type = "object", properties = {} } } } }, function() end)
return mare.json.encode(history) == before, #history
"#,
        )
        .await;
        assert!(unchanged, "the caller's (session's) history must not be rewritten");
        assert_eq!(n, 5);
        let body = server.requests().pop().unwrap().json();
        let text = body.to_string();
        assert!(text.contains("Earlier reasoning."), "other model's thinking becomes text: {text}");
        assert!(!text.contains("enc-openai"), "never another provider's signature");
        assert!(text.contains("Attachment: /tmp/shot.png"), "images → paths when unsupported");
        assert!(text.contains("called tool apply_patch"), "a tool no longer offered becomes text");
        let ids: Vec<String> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter_map(|b| b["id"].as_str().or(b["tool_use_id"].as_str()).map(str::to_string))
            .collect();
        assert!(!ids.is_empty() && ids.iter().all(|id| id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')), "{ids:?}");
        h.shutdown().await;
    })
    .await
}

/// Model catalogue (SPEC §4): a provider that lists models gets its cached list at registration
/// (no request on the startup path); after ui/ready a stale cache is refreshed in the background,
/// new models are added and the cache rewritten; the static table's entries are never replaced.
#[tokio::test]
async fn model_catalogue_reads_the_disk_cache_and_refreshes_in_the_background() {
    local(async {
        let mut env = TestEnv::new().await;
        let dir = env.home.path().join("state/models-cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("deepseek.json"), r#"{"fetched_at": 1, "models": [{"id": "cached-1"}]}"#).unwrap();
        let server = MockServer::start().await;
        server.route(
            "/compat/models",
            vec![Resp::status(
                200,
                r#"{"object":"list","data":[{"id":"deepseek-chat","context_length":1},{"id":"listed-2","context_length":65536}]}"#,
            )],
        );
        let h = provider_host(&mut env, &server, json!({ "plugins": { "llm": { "catalog_refresh_ms": 0 } } })).await;
        global(&h, "C", mare_kernel::root_ctx(&h.kernel).unwrap());
        let cached: bool = eval(&h, "local m = LLM:resolve(nil, 'deepseek/cached-1'); return m.listed == true").await;
        assert!(cached, "the cached list is read at registration");
        assert_eq!(server.count("/compat/models"), 0, "no listing request on the startup path");
        exec(&h, "C:emit('ui/ready')").await;
        wait_until(10, "the refreshed model", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "local m = LLM:resolve(nil, 'deepseek/listed-2'); return m.listed == true").await }
        })
        .await;
        let (ctx_listed, ctx_static, name_static): (i64, i64, String) = eval(
            &h,
            r#"local l, s = LLM:resolve(nil, 'deepseek/listed-2'), LLM:resolve(nil, 'deepseek/deepseek-chat')
               return l.context_window, s.context_window, s.name"#,
        )
        .await;
        assert_eq!(ctx_listed, 65536);
        assert_eq!((ctx_static, name_static.as_str()), (128000, "DeepSeek V3.2"), "the static entry wins");
        let req = server.requests().into_iter().find(|r| r.path.starts_with("/compat/models")).unwrap();
        assert_eq!(req.header("authorization"), Some("Bearer test-deepseek"));
        let cache = std::fs::read_to_string(dir.join("deepseek.json")).unwrap();
        assert!(cache.contains("listed-2"), "the cache is rewritten: {cache}");
        h.shutdown().await;
    })
    .await
}
