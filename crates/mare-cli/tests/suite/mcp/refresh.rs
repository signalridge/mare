//! Tool refresh on list_changed and when a refresh may land relative to a turn.

use super::*;

/// tools/list_changed: three notifications in a burst are one refresh (300 ms debounce); new
/// tools are declared, withdrawn ones removed.
#[tokio::test]
async fn mcp_list_changed_refreshes_tools_once_per_burst() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "changed");
        let entry =
            fake.entry(json!({ "tools": ["echo", "change", "gone"], "changed_tools": ["echo", "change", "added"] }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__gone') ~= nil").await }
        })
        .await;
        exec(&h, r#"T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#).await;
        wait_until(10, "the refreshed list", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    "return T:get(nil, 'mcp__fake__added') ~= nil and T:get(nil, 'mcp__fake__gone') == nil",
                )
                .await
            }
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(fake.count("tools/list"), 2, "initial + one debounced refresh: {:?}", fake.lines());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_list_changed_updates_existing_tool_schema_and_safety() {
    local(async {
      for tier in ["direct", "deferred"] {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "changed-definition");
        let entry = fake.entry(json!({ "tools": ["echo", "change"], "changed_tools": ["echo", "change"],
            "change_definition": true }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": tier })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        if tier == "deferred" {
            exec(&h, r#"T:execute(nil, { id = "search", name = "tool_search", arguments = { query = "select:echo,change" } }, {})"#).await;
        }
        wait_until(15, "the initial read-only tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:readonly(nil, 'mcp__fake__echo')").await }
        })
        .await;
        exec(&h, r#"T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#).await;
        wait_until(10, "the updated schema and safety classification", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local t = T:get(nil, "mcp__fake__echo")
                       return t ~= nil and t.side_effect == "external" and t.parameters.required ~= nil
                         and t.parameters.required[1] == "text""#,
                )
                .await
            }
        })
        .await;
        h.shutdown().await;
      }
    })
    .await
}

#[tokio::test]
async fn mcp_refresh_detects_empty_array_versus_empty_object_in_schema() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "empty-default");
        let entry = fake.entry(json!({ "tools": ["echo", "change"], "changed_tools": ["echo", "change"],
            "change_empty_default": true }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__echo') ~= nil").await }
        })
        .await;
        let before: String = eval(&h, r#"return mare.json.encode(T:get(nil, "mcp__fake__echo").parameters.properties.text.default)"#).await;
        assert_eq!(before, "{}");
        exec(&h, r#"T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#).await;
        wait_until(10, "the updated default", || {
            let h = h.clone();
            async move {
                eval::<bool>(&h, r#"return mare.json.encode(T:get(nil, "mcp__fake__echo").parameters.properties.text.default) == "[]""#).await
            }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_refresh_with_unchanged_definitions_keeps_tool_generation() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "unchanged-definition");
        let entry = fake.entry(json!({ "tools": ["echo", "change"], "changed_tools": ["echo", "change"] }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__change') ~= nil").await }
        })
        .await;
        exec(
            &h,
            r#"BEFORE = T:generation(nil) CHANGED = false
               C:on("mcp/changed", function() CHANGED = true end)
               T:execute(nil, { id = "c1", name = "mcp__fake__change", arguments = {} }, {})"#,
        )
        .await;
        wait_until(10, "the refresh", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return CHANGED").await }
        })
        .await;
        let unchanged: bool = eval(&h, "return BEFORE == T:generation(nil)").await;
        assert!(unchanged, "an identical tool list must not invalidate cached definitions");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_tool_refresh_waits_for_the_current_turn_to_finish() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "turn-boundary");
        let entry = fake.entry(json!({ "tools": ["echo", "change", "gone"],
            "changed_tools": ["echo", "change", "added"], "change_definition": true }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__gone') ~= nil").await }
        })
        .await;
        exec(
            &h,
            r#"CHANGED = false
               C:on("mcp/changed", function() CHANGED = true end)
               C:emit("agent/turn-start", {})
               T:execute(nil, { id = "change", name = "mcp__fake__change", arguments = {} }, {})"#,
        )
        .await;
        wait_until(10, "the server refresh", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return CHANGED").await }
        })
        .await;
        let stable: bool = eval(
            &h,
            "return T:get(nil, 'mcp__fake__gone') ~= nil and T:get(nil, 'mcp__fake__added') == nil and T:readonly(nil, 'mcp__fake__echo')",
        )
        .await;
        assert!(stable, "the in-flight turn still sees its original tool definitions");
        let updated: bool = eval(
            &h,
            r#"C:emit("agent/turn-end", {})
               return T:get(nil, "mcp__fake__gone") == nil and T:get(nil, "mcp__fake__added") ~= nil
                 and not T:readonly(nil, "mcp__fake__echo")"#,
        )
        .await;
        assert!(updated, "the refresh is applied at the turn boundary");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_refresh_during_request_build_waits_for_the_real_turn_boundary() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "request-build");
        let entry = fake.entry(json!({ "tools": ["echo", "change", "gone"],
            "changed_tools": ["echo", "change", "added"], "change_definition": true }));
        let h = env
            .host()
            .faux(json!([{ "text": "done" }]))
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "the initial tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__gone') ~= nil").await }
        })
        .await;
        exec(
            &h,
            r#"CHANGED = false
               C:on("mcp/changed", function() CHANGED = true end)
               C:on("request/build", function()
                 T:execute(nil, { id = "change", name = "mcp__fake__change", arguments = {} }, {})
                 local deadline = mare.task.clock() + 5000
                 while not CHANGED and mare.task.clock() < deadline do mare.task.sleep(20) end
                 BUILD_STABLE = CHANGED and T:get(nil, "mcp__fake__gone") ~= nil
                   and T:get(nil, "mcp__fake__added") == nil and T:readonly(nil, "mcp__fake__echo")
               end)"#,
        )
        .await;
        let result = h.prompt("test", json!({})).await.unwrap();
        assert_eq!(result["text"], "done");
        let (stable, updated): (bool, bool) = eval(
            &h,
            r#"return BUILD_STABLE, T:get(nil, "mcp__fake__gone") == nil
                 and T:get(nil, "mcp__fake__added") ~= nil and not T:readonly(nil, "mcp__fake__echo")"#,
        )
        .await;
        assert!(stable, "the request-build hook must see the original definitions");
        assert!(updated, "the refresh must be applied after the turn");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_late_startup_waits_until_interrupted_turn_ends() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "late-startup");
        let entry = fake.entry(json!({ "tools": ["echo"], "list_delay": 1 }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"READY, CHANGED = false, false
               C:on("mcp/ready", function() READY = true end)
               C:on("mcp/changed", function(ev) CHANGED = T:get(nil, 'mcp__fake__echo') ~= nil and ev.server end)
               C:emit("agent/turn-start", {})"#,
        )
        .await;
        wait_until(10, "the delayed server", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return READY").await }
        })
        .await;
        let before: bool = eval(&h, "return T:get(nil, 'mcp__fake__echo') == nil").await;
        assert!(before, "the late connection must not add tools during a request");
        let after: bool = eval(&h, r#"C:emit("agent/end", {}) return T:get(nil, 'mcp__fake__echo') ~= nil"#).await;
        assert!(after, "an interrupted request applies pending tools at agent/end");
        // mcp/ready came with no tools (deferred): mcp/changed tells listeners once they exist
        let changed: String = eval(&h, "return tostring(CHANGED)").await;
        assert_eq!(changed, "fake", "mcp/changed after the deferred tools were registered");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_invalid_schemas_are_isolated_and_refresh_withdraws_the_old_schema() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "invalid-schema");
        let entry = fake.entry(json!({ "tools": ["echo", "change", "broken", "huge"],
            "changed_tools": ["echo", "change", "broken", "huge"], "invalid_initial": true, "invalid_large": true, "invalid_after_change": true }));
        let h = env
            .host()
            .config(servers(json!({ "fake": with(entry, json!({ "tier": "direct" })) })))
            .no_session()
            .build()
            .await;
        expose(&h);
        wait_until(15, "valid tools survive an invalid schema", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    "return T:get(nil, 'mcp__fake__echo') ~= nil and T:get(nil, 'mcp__fake__change') ~= nil",
                )
                .await
            }
        })
        .await;
        let bad_present: bool = eval(&h, "return T:get(nil, 'mcp__fake__broken') ~= nil or T:get(nil, 'mcp__fake__huge') ~= nil").await;
        assert!(!bad_present);
        exec(
            &h,
            r#"CHANGED = false C:on("mcp/changed", function() CHANGED = true end)
            T:execute(nil, { id = "change", name = "mcp__fake__change", arguments = {} }, {})"#,
        )
        .await;
        wait_until(15, "invalid replacement withdraws the prior schema", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return CHANGED and T:get(nil, 'mcp__fake__echo') == nil").await }
        })
        .await;
        let unaffected: bool = eval(&h, "return T:get(nil, 'mcp__fake__change') ~= nil").await;
        assert!(unaffected);
        h.shutdown().await;
    })
    .await
}
