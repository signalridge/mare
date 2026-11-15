//! Tool results: resources, prompts, instructions, shaping and spill failures.

use super::*;

/// Resources through the three resource tools, a prompt as `/mcp__<server>__<prompt>`, the
/// server's instructions as its system-prompt line, and result shaping: a long text is cut in
/// the middle with the full text saved to a file, a resource link shows name and address, audio
/// gets a note, structured content is passed along with the text.
#[tokio::test]
async fn mcp_resources_prompts_instructions_and_result_shaping() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "rich");
        let entry = with(
            fake.entry(json!({ "rich": true, "tools": ["echo", "big"], "instructions": "Docs search.\nMore detail." })),
            json!({ "tier": "direct" }),
        );
        let h = env.host().config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__big') ~= nil").await }
        })
        .await;
        let (list, read): (String, String) = eval(
            &h,
            r#"local l = T:execute(nil, { id = "r1", name = "list_mcp_resources", arguments = {} }, {})
               local r = T:execute(nil, { id = "r2", name = "read_mcp_resource", arguments = { server = "fake", uri = "mem://a" } }, {})
               local function text(x) return type(x.content) == "table" and x.content[1].text or tostring(x.content) end
               return text(l), text(r)"#,
        )
        .await;
        assert!(list.contains("mem://a") && list.contains("\"server\":\"fake\""), "{list}");
        assert_eq!(read, "body of mem://a");
        let texts: Vec<String> = eval(
            &h,
            r#"local r = T:execute(nil, { id = "b1", name = "mcp__fake__big", arguments = {} }, {})
               local out = {} for _, c in ipairs(r.content) do out[#out + 1] = c.text or c.type end return out"#,
        )
        .await;
        assert!(texts[0].len() < 25_000 && texts[0].contains("chars truncated") && !texts[0].contains("MIDDLE"), "cut");
        let path = texts[0].split("the full result is in ").nth(1).unwrap().split('…').next().unwrap();
        assert!(std::fs::read_to_string(path).unwrap().contains("MIDDLE"), "full text saved");
        assert!(texts[1].contains("mem://a") && texts[1].contains("read_mcp_resource"), "{}", texts[1]);
        assert!(texts[2].contains("audio") && !texts[2].contains("AAAA"), "{}", texts[2]);
        assert!(texts[3].contains("{\"n\":1}"), "{}", texts[3]);
        let system: String = eval(&h, "return C:service('context'):system_prompt(nil)").await;
        assert!(system.contains("- fake: Docs search. (tools listed below)"), "{system}");
        let submitted: String = eval(
            &h,
            r#"local got
               C:on("input/submit", function(ev) got = ev.text end)
               C:service("commands"):run(nil, "/mcp__fake__greet world")
               return got"#,
        )
        .await;
        assert_eq!(submitted, "Hello world");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_large_result_spill_failure_is_a_tool_error() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "spill-failure");
        let entry = with(fake.entry(json!({ "rich": true, "tools": ["big"] })), json!({ "tier": "direct" }));
        let h = env.host().config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__big') ~= nil").await }
        })
        .await;
        let (is_error, output): (bool, String) = eval(
            &h,
            r#"mare.mcp.spill = function() error("disk full") end
               local r = T:execute(nil, { id = "b1", name = "mcp__fake__big", arguments = {} }, {})
               return r.is_error == true, mare.json.encode(r.content)"#,
        )
        .await;
        assert!(is_error && output.contains("could not be saved") && output.contains("disk full"), "{output}");
        assert!(!output.contains("chars truncated"), "a partial result must not appear successful: {output}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn mcp_resource_errors_and_prompt_unregistration() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "rich");
        let entry = with(fake.entry(json!({ "rich": true, "tools": ["echo"] })), json!({ "tier": "direct" }));
        let broken = json!({ "command": "/nonexistent/mcp-binary-that-fails", "tier": "direct" });
        let h = env.host().config(servers(json!({ "fake": entry, "broken": broken }))).no_session().build().await;
        expose(&h);
        wait_until(15, "fake ready", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__echo') ~= nil").await }
        })
        .await;

        let (list_err, list_msg, tmpl_err, has_cmd_before, has_cmd_after): (bool, String, bool, bool, bool) = eval(
            &h,
            r#"
            local l = T:execute(nil, { id = "r1", name = "list_mcp_resources", arguments = { server = "broken" } }, {})
            local lt = T:execute(nil, { id = "r2", name = "list_mcp_resource_templates", arguments = { server = "broken" } }, {})
            local cmd = C:service("commands")
            local before = cmd:get(nil, "mcp__fake__greet") ~= nil
            C:service("commands"):run(nil, "/mcp disable fake")
            local after = cmd:get(nil, "mcp__fake__greet") ~= nil
            return l.is_error == true, tostring(l.content), lt.is_error == true, before, after
            "#,
        )
        .await;
        assert!(list_err, "explicit broken server must error instead of returning empty: {list_msg}");
        assert!(tmpl_err, "explicit broken server templates must error");
        assert!(has_cmd_before, "prompt command should be registered while connected");
        assert!(!has_cmd_after, "prompt command must be unregistered when server is disabled");
        h.shutdown().await;
    })
    .await
}

/// Real `notifications/progress` from an MCP server reaches both `client:call(..., { progress })`
/// (matching the LuaLS `mare.McpCallOpts.progress` contract) and `t_ctx.update` on tool execution.
/// Scenario ref: pi-mono `packages/mcp/test/client.test.ts:185-208`.
#[tokio::test]
async fn mcp_progress_notification_forwards_through_progress_option_and_tool_update() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "progress");
        let entry = with(fake.entry(json!({ "tools": ["progress"] })), json!({ "tier": "direct" }));
        let spec_json = entry.to_string();
        let h = env.host().config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the progress tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get(nil, 'mcp__fake__progress') ~= nil").await }
        })
        .await;

        let script = format!(
            r#"
            local direct_seen = {{}}
            local spec = mare.json.decode({spec_lit})
            spec.name = "direct-progress"
            local client = mare.mcp.connect(spec)
            local cres = client:call("progress", {{}}, {{
                progress = function(p)
                    direct_seen[#direct_seen + 1] = p
                end,
            }})
            client:close()
            assert(cres and cres.content and cres.content[1].text == "progress-done", "unexpected direct result")

            local updates = {{}}
            local tres = T:execute(nil, {{ id = "p1", name = "mcp__fake__progress", arguments = {{}} }}, {{
                on_update = function(u)
                    updates[#updates + 1] = u
                end,
            }})
            assert(tres and not tres.is_error, "tool execution failed: " .. tostring(tres and tres.content))
            return #direct_seen,
                direct_seen[1] and direct_seen[1].progress or -1,
                direct_seen[1] and direct_seen[1].total or -1,
                direct_seen[1] and direct_seen[1].message or "",
                #updates,
                updates[1] and updates[1].progress or -1,
                updates[1] and updates[1].total or -1,
                updates[1] and updates[1].message or "",
                updates[1] and updates[1].output or ""
            "#,
            spec_lit = serde_json::to_string(&spec_json).unwrap()
        );
        let (d_count, d_prog, d_total, d_msg, u_count, u_prog, u_total, u_msg, u_out): (
            usize,
            f64,
            f64,
            String,
            usize,
            f64,
            f64,
            String,
            String,
        ) = eval(&h, &script).await;
        assert!(d_count >= 1, "client:call({{ progress }}) must receive notifications/progress");
        assert_eq!(d_prog, 1.0);
        assert_eq!(d_total, 2.0);
        assert_eq!(d_msg, "step 1");
        assert!(u_count >= 1, "tool update callback must receive progress via t_ctx.update");
        assert_eq!(u_prog, 1.0);
        assert_eq!(u_total, 2.0);
        assert_eq!(u_msg, "step 1");
        assert_eq!(u_out, "step 1");
        h.shutdown().await;
    })
    .await
}
