//! Generic deferred tools and their search sources (pi agent-session-mcp.test.ts:889,975).

use super::*;
use crate::suite::kernel::write_plugin;

const DEFERRED_TOOL: &str = r#"return { name = "deferred-test", inject = { "tools" }, apply = function(ctx)
  ctx.tools:register("mytool", { description = "A plugin tool", exposure = "deferred",
    search = { aliases = { "raw" }, text = "extra words" }, side_effect = "read",
    parameters = { type = "object", properties = {} },
    execute = function() return { content = "mytool ok" } end })
end }"#;

const SOURCE: &str = r#"return { name = "source-test", inject = { "tools" }, apply = function(ctx)
  mare._prepares = {}
  if ctx.tools.register_search_source then
    mare._remove_first = ctx.tools:register_search_source({ prepare = function()
      table.insert(mare._prepares, "first")
      error("source failed")
    end })
    mare._remove_second = ctx.tools:register_search_source({ prepare = function()
      table.insert(mare._prepares, "second")
      mare._remove_tool = ctx.tools:register("late_tool", { description = "Late tool", exposure = "deferred",
        side_effect = "read", parameters = { type = "object", properties = {} },
        execute = function() return { content = "late ok" } end })
    end })
  end
end }"#;

const DEFINITION_NAMES: &str = r#"local names = {}
  for _, d in ipairs(T:definitions({})) do names[d.name] = true end
  return names.mytool == true, names.tool_search == true"#;

#[tokio::test]
async fn a_plugin_tool_with_deferred_exposure_is_found_and_declared_from_the_next_step() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "deferred-test", DEFERRED_TOOL);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let before: (bool, bool) = eval(&h, DEFINITION_NAMES).await;
        assert_eq!(before, (false, true), "only tool_search is initially declared");
        let native: bool = eval(
            &h,
            r#"for _, d in ipairs(T:definitions({ defer_loading = true })) do
          if d.name == "mytool" then return d.defer_loading == true end end return false"#,
        )
        .await;
        assert!(native, "native deferred-loading models receive the tool with defer_loading");
        exec(&h, r#"C.cordis:on("tools/loaded", function(ev) mare._loaded = ev.tools end)"#).await;
        let generation: i64 = eval(&h, "return T:generation()").await;
        let found = call(&h, "tool_search", json!({ "query": "mytool" })).await;
        assert_eq!(found["details"]["loaded_tools"], json!(["mytool"]), "{found}");
        let (loaded, next_generation): (String, i64) = eval(&h, "return mare._loaded[1], T:generation()").await;
        assert_eq!(loaded, "mytool");
        assert_eq!(next_generation, generation + 1, "one generation bump for a newly loaded tool");
        let after: (bool, bool) = eval(&h, DEFINITION_NAMES).await;
        assert_eq!(after, (true, true), "the next request declares the loaded tool");
        call(&h, "tool_search", json!({ "query": "mytool" })).await;
        assert_eq!(eval::<i64>(&h, "return T:generation()").await, next_generation, "reloading is cache-friendly");
        h.shutdown().await;

        let h = env
            .host()
            .faux(json!([
                { "tool_calls": [{ "name": "tool_search", "arguments": { "query": "mytool" } }] },
                { "tool_calls": [{ "name": "mytool", "arguments": {} }] },
                { "text": "done" }
            ]))
            .user_plugins()
            .no_session()
            .build()
            .await;
        let result = h.prompt("find and call the tool", json!({})).await.unwrap();
        h.shutdown().await;
        assert!(result["error"].is_null(), "{result}");
        let results: Vec<_> =
            result["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool_result").collect();
        assert_eq!(results.len(), 2, "{result}");
        assert_eq!(results[1]["content"][0]["text"], "mytool ok", "{result}");
    })
    .await
}

#[tokio::test]
async fn tool_search_is_not_declared_when_nothing_is_deferred() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (_, search): (bool, bool) = eval(&h, DEFINITION_NAMES).await;
        assert!(!search, "tool_search needs a deferred tool or source");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn search_sources_prepare_before_the_catalog_is_read() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "source-test", SOURCE);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let (_, search): (bool, bool) = eval(&h, DEFINITION_NAMES).await;
        assert!(search, "a search source declares tool_search before it supplies any tools");
        let found = call(&h, "tool_search", json!({ "query": "late_tool" })).await;
        assert_eq!(found["details"]["loaded_tools"], json!(["late_tool"]), "{found}");
        let order: String = eval(&h, "return table.concat(mare._prepares, ',')").await;
        assert_eq!(order, "first,second", "a failed source does not prevent later sources from preparing");
        exec(&h, "mare._remove_first(); mare._remove_second(); mare._remove_tool()").await;
        let (_, search): (bool, bool) = eval(&h, DEFINITION_NAMES).await;
        assert!(!search, "removing all sources and tools withdraws tool_search");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn select_matches_search_aliases() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "deferred-test", DEFERRED_TOOL);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let found = call(&h, "tool_search", json!({ "query": "select:raw" })).await;
        assert_eq!(found["details"]["loaded_tools"], json!(["mytool"]), "{found}");
        let (declared, _): (bool, bool) = eval(&h, DEFINITION_NAMES).await;
        assert!(declared, "selecting an alias declares its tool");
        let by_text = call(&h, "tool_search", json!({ "query": "extra" })).await;
        assert_eq!(by_text["details"]["loaded_tools"], json!(["mytool"]), "{by_text}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tool_search_description_does_not_name_mcp() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "deferred-test", DEFERRED_TOOL);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let description: String = eval(
            &h,
            r#"for _, d in ipairs(T:definitions({})) do if d.name == "tool_search" then return d.description end end
               return """#,
        )
        .await;
        assert_eq!(description, "Find tools that aren't loaded yet and load them. Query with keywords (e.g. \"github issues\"), or \"select:<tool>,<tool>\" for exact names. Loaded tools can be called from your next step.");
        h.shutdown().await;
    })
    .await
}

/// A deferred tool the user turned off is never declared, so tool_search does not report it as
/// loaded (Kimi Code packages/agent-core-v2/test/agent/toolSelect/toolSelectService.test.ts:1291
/// reports such names as policy-denied instead of selected).
#[tokio::test]
async fn tool_search_does_not_load_a_tool_the_user_disabled() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(&env, "deferred-test", DEFERRED_TOOL);
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        exec(&h, r#"T:disable("mytool")"#).await;
        let found = call(&h, "tool_search", json!({ "query": "select:mytool" })).await;
        assert!(found["details"]["loaded_tools"].is_null(), "{found}");
        assert!(found["content"].as_str().unwrap_or_default().starts_with("No tools match"), "{found}");
        let (_, search): (bool, bool) = eval(&h, DEFINITION_NAMES).await;
        assert!(!search, "a disabled deferred tool alone does not declare tool_search");
        h.shutdown().await;
    })
    .await
}

/// `select:` loads every named tool; `max_results` limits keyword search only (as before TOOL-DEFER).
#[tokio::test]
async fn select_loads_every_named_tool_past_the_result_limit() {
    local(async {
        let env = TestEnv::new().await;
        write_plugin(
            &env,
            "many-deferred",
            r#"return { name = "many-deferred", inject = { "tools" }, apply = function(ctx)
  for i = 1, 6 do
    ctx.tools:register("t" .. i, { description = "tool " .. i, exposure = "deferred", side_effect = "read",
      parameters = { type = "object", properties = {} }, execute = function() return { content = "ok" } end })
  end
end }"#,
        );
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let found = call(&h, "tool_search", json!({ "query": "select:t1,t2,t3,t4,t5,t6" })).await;
        assert_eq!(found["details"]["loaded_tools"], json!(["t1", "t2", "t3", "t4", "t5", "t6"]), "{found}");
        h.shutdown().await;
    })
    .await
}
