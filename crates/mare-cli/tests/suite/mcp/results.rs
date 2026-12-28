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
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tools", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__big') ~= nil").await }
        })
        .await;
        let (list, read): (String, String) = eval(
            &h,
            r#"local l = T:execute({ id = "r1", name = "list_mcp_resources", arguments = {} }, {})
               local r = T:execute({ id = "r2", name = "read_mcp_resource", arguments = { server = "fake", uri = "mem://a" } }, {})
               local function text(x) return type(x.content) == "table" and x.content[1].text or tostring(x.content) end
               return text(l), text(r)"#,
        )
        .await;
        assert!(list.contains("mem://a") && list.contains("\"server\":\"fake\""), "{list}");
        assert_eq!(read, "body of mem://a");
        let texts: Vec<String> = eval(
            &h,
            r#"local r = T:execute({ id = "b1", name = "mcp__fake__big", arguments = {} }, {})
               local out = {} for _, c in ipairs(r.content) do out[#out + 1] = c.text or c.type end return out"#,
        )
        .await;
        assert!(texts[0].len() < 25_000 && texts[0].contains("chars truncated") && !texts[0].contains("MIDDLE"), "cut");
        let path = texts[0].split("the full result is in ").nth(1).unwrap().split('…').next().unwrap();
        assert!(std::fs::read_to_string(path).unwrap().contains("MIDDLE"), "full text saved");
        assert!(texts[1].contains("mem://a") && texts[1].contains("read_mcp_resource"), "{}", texts[1]);
        assert!(texts[2].contains("audio") && !texts[2].contains("AAAA"), "{}", texts[2]);
        assert!(texts[3].contains("{\"n\":1}"), "{}", texts[3]);
        let system: String = eval(&h, "return C.cordis:get('context'):system_prompt()").await;
        assert!(
            system.contains("- fake (tools already loaded)")
                && system.contains("<mcp-instructions server=\"fake\">\nDocs search.\nMore detail.\n</mcp-instructions>"),
            "{system}"
        );
        let submitted: String = eval(
            &h,
            r#"local got
               C.cordis:on("input/submit", function(ev) got = ev.text end)
               C.cordis:get("commands"):run("/mcp__fake__greet world")
               return got"#,
        )
        .await;
        assert_eq!(submitted, "Hello world");
        h.shutdown().await;
    })
    .await
}

/// A successful result whose text block is the JSON form of its structuredContent (what the MCP
/// spec asks servers to send) reaches the model once; a text that differs in value, type, order
/// or fields, carries more than the JSON, or belongs to an error result keeps both.
#[tokio::test]
async fn mcp_structured_content_with_its_json_text_copy_is_sent_once() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "dual");
        let entry = with(fake.entry(json!({ "tools": ["dual"] })), json!({ "tier": "direct" }));
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__dual') ~= nil").await }
        })
        .await;
        let reformatted = "{\n  \"total\": 1,\n  \"rows\": [ { \"id\": 1 } ]\n}";
        let cases = json!([
            { "text": "{\"n\":1}", "structured": { "n": 1 } },
            { "text": reformatted, "structured": { "rows": [{ "id": 1 }], "total": 1 } },
            { "text": "{\"n\":1}", "structured": { "n": 1 }, "error": true },
            { "text": "{\"n\":2}", "structured": { "n": 1 } },
            { "text": "{\"id\":9007199254740993}", "structured": { "id": 9_007_199_254_740_992_u64 } },
            { "text": "{\"id\":\"1\"}", "structured": { "id": 1 } },
            { "text": "{\"ids\":[2,1]}", "structured": { "ids": [1, 2] } },
            { "text": "{\"id\":1}", "structured": { "id": 1, "name": "Example" } },
            { "text": "{\"n\":1} notes", "structured": { "n": 1 } },
            { "text": "```json\n{\"n\":1}\n```", "structured": { "n": 1 } },
        ]);
        let got: Vec<Vec<String>> = eval(
            &h,
            &format!(
                r#"local out = {{}}
                   for i, args in ipairs(mare.json.decode([==[{cases}]==])) do
                     local r = T:execute({{ id = "d" .. i, name = "mcp__fake__dual", arguments = args }}, {{}})
                     local texts = {{}}
                     for _, c in ipairs(r.content) do texts[#texts + 1] = c.text or c.type end
                     out[i] = texts
                   end
                   return out"#
            ),
        )
        .await;
        let text = |i: usize| cases[i]["text"].as_str().unwrap().to_string();
        assert_eq!(got[0], vec![text(0)], "an exact copy is sent once");
        assert_eq!(got[1], vec![text(1)], "a reformatted copy is sent once");
        for (i, parts) in got.iter().enumerate().skip(2) {
            assert_eq!(parts.len(), 2, "case {i} keeps both: {parts:?}");
            assert_eq!(parts[0], text(i), "case {i}");
            assert!(parts[1].starts_with("structuredContent: "), "case {i}: {parts:?}");
        }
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
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__big') ~= nil").await }
        })
        .await;
        let (is_error, output): (bool, String) = eval(
            &h,
            r#"mare.mcp.spill = function() error("disk full") end
               local r = T:execute({ id = "b1", name = "mcp__fake__big", arguments = {} }, {})
               return r.is_error == true, mare.json.encode(r.content)"#,
        )
        .await;
        assert!(is_error && output.contains("could not be saved") && output.contains("disk full"), "{output}");
        assert!(!output.contains("chars truncated"), "a partial result must not appear successful: {output}");
        h.shutdown().await;
    })
    .await
}

/// With the spill service, the full text of a cut result goes to the session's spill store
/// (swept after `cleanup_period_days` and released with the session), not `<state>/mcp-output`,
/// which nothing removes.
#[tokio::test]
async fn mcp_large_result_spill_is_owned_by_the_session() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "session-spill");
        let entry = with(fake.entry(json!({ "rich": true, "tools": ["big"] })), json!({ "tier": "direct" }));
        let h =
            env.host().builtins(&["mcp", "spill"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__big') ~= nil").await }
        })
        .await;
        let (owner_key, text): (String, String) = eval(
            &h,
            r#"local r = T:execute({ id = "b1", name = "mcp__fake__big", arguments = {} }, {})
               local text = type(r.content) == "table" and r.content[1].text or mare.json.encode(r)
               return mare.crypto.sha256(S:info().session_id), text"#,
        )
        .await;
        let path = text.split("the full result is in ").nth(1).expect(&text).split('…').next().unwrap();
        let path = std::path::Path::new(path);
        let state = mare_shared::paths::state_dir();
        assert_eq!(path.parent(), Some(state.join("spill-results").join(owner_key).as_path()), "{}", path.display());
        assert!(std::fs::read_to_string(path).unwrap().contains("MIDDLE"), "full text saved");
        assert!(!state.join("mcp-output").exists(), "nothing written to the unowned MCP output directory");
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
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry, "broken": broken }))).no_session().build().await;
        expose(&h);
        wait_until(15, "fake ready", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__echo') ~= nil").await }
        })
        .await;

        let (list_err, list_msg, tmpl_err, has_cmd_before, has_cmd_after): (bool, String, bool, bool, bool) = eval(
            &h,
            r#"
            local l = T:execute({ id = "r1", name = "list_mcp_resources", arguments = { server = "broken" } }, {})
            local lt = T:execute({ id = "r2", name = "list_mcp_resource_templates", arguments = { server = "broken" } }, {})
            local cmd = C.cordis:get("commands")
            local before = cmd:get("mcp__fake__greet") ~= nil
            C.cordis:get("commands"):run("/mcp disable fake")
            local after = cmd:get("mcp__fake__greet") ~= nil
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
#[tokio::test]
async fn mcp_progress_notification_forwards_through_progress_option_and_tool_update() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "progress");
        let entry = with(fake.entry(json!({ "tools": ["progress"] })), json!({ "tier": "direct" }));
        let spec_json = entry.to_string();
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "the progress tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__progress') ~= nil").await }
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
            local tres = T:execute({{ id = "p1", name = "mcp__fake__progress", arguments = {{}} }}, {{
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

/// Item 2 (self-written): MCP prompt images must carry `type = "image"` so `agent/inputs`
/// and provider serialization include the image block in the outgoing provider request.
#[tokio::test]
async fn mcp_prompt_image_preserves_type_and_reaches_provider_request() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/openai",
            vec![Resp::sse(
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n\n\
                 event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n\
                 event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"delta\":\"saw image\"}\n\n\
                 event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"m1\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"saw image\"}]}}\n\n\
                 event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n",
            )],
        );
        env.set_var("OPENAI_API_KEY", "test-key");
        let fake = Fake::new(&env, "imgp");
        let entry = with(fake.entry(json!({ "rich": true, "tools": ["echo"] })), json!({ "tier": "direct" }));
        let mut cfg = servers(json!({ "fake": entry }));
        merge(
            &mut cfg,
            json!({
                "model": "openai/gpt-6.1-terra",
                "plugins": { "provider-openai": { "base_url": format!("{}/openai", server.base) } }
            }),
        );
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "img_prompt command", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__echo') ~= nil").await }
        })
        .await;
        let seen_block_type: String = eval(
            &h,
            r#"
            local seen_type = ""
            local agent_err = ""
            local off_err = C.cordis:on("turn/completed", function(ev)
                if ev.error then agent_err = tostring(ev.error) end
            end)
            local off = C.cordis:on("input/submit", function(ev)
                if ev.images and ev.images[1] then
                    seen_type = tostring(ev.images[1].type)
                end
                ev.handled = true
                local ag = C.cordis:get("agent")
                ag:wait(ag:prompt(ev.text, { images = ev.images }).turn_id)
            end)
            assert(C.cordis:get("commands"):run("/mcp__fake__img_prompt"))
            off()
            off_err()
            return seen_type .. "|" .. agent_err
            "#,
        )
        .await;
        wait_until(15, "openai provider request", || async { !server.requests().is_empty() }).await;
        assert_eq!(seen_block_type, "image|", "MCP prompt image must carry type = 'image'");
        let reqs = server.requests();
        let req_body = &reqs[0].body;
        assert!(
            req_body.contains("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg=="),
            "provider request must contain the prompt image: {req_body}"
        );
        assert!(req_body.contains("input_image"), "openai request must serialize image block as input_image: {req_body}");
        h.shutdown().await;
    })
    .await
}

/// Item 7 (self-written): high-frequency burst of 100 progress notifications over a bounded
/// channel must deliver all notifications without dropping the final ones.
#[tokio::test]
async fn mcp_progress_burst_delivers_all_notifications() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "burst");
        let entry = with(fake.entry(json!({ "rich": true, "tools": ["progress_burst"] })), json!({ "tier": "direct" }));
        let spec_json = entry.clone();
        let h = env.host().builtins(&["mcp"]).config(servers(json!({ "fake": entry }))).no_session().build().await;
        expose(&h);
        wait_until(15, "progress_burst tool", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__progress_burst') ~= nil").await }
        })
        .await;
        let script = format!(
            r#"
            local count, last_prog = 0, 0
            local spec = mare.json.decode({spec_lit})
            spec.name = "direct-burst"
            local client = mare.mcp.connect(spec)
            local res = client:call("progress_burst", {{}}, {{
                progress = function(p)
                    count = count + 1
                    last_prog = p.progress
                end,
            }})
            client:close()
            assert(res and res.content and res.content[1].text == "burst-done")
            return count, last_prog
            "#,
            spec_lit = serde_json::to_string(&spec_json.to_string()).unwrap()
        );
        let (count, last_prog): (usize, f64) = eval(&h, &script).await;
        assert_eq!(count, 100, "all 100 burst progress notifications must arrive");
        assert_eq!(last_prog, 100.0);
        h.shutdown().await;
    })
    .await
}

/// Item 8 (self-written): `list_mcp_resources` and `list_mcp_resource_templates` without `server`
/// must surface connection failures (is_error when all fail, `errors` field on partial success).
#[tokio::test]
async fn list_mcp_resources_and_templates_without_server_surface_connection_failures() {
    local(async {
        let offline =
            json!({ "command": "/nonexistent/mcp-binary-that-fails", "tier": "direct", "startup_timeout_ms": 500 });
        {
            let env = TestEnv::new().await;
            let h = env
                .host()
                .builtins(&["mcp"])
                .config(servers(json!({ "dead": offline.clone() })))
                .no_session()
                .build()
                .await;
            expose(&h);
            let (res_err, res_msg, tpl_err, tpl_msg): (bool, String, bool, String) = eval(
                &h,
                r#"
                local r = T:execute({ id = "r1", name = "list_mcp_resources", arguments = {} }, {})
                local t = T:execute({ id = "t1", name = "list_mcp_resource_templates", arguments = {} }, {})
                return r.is_error == true, tostring(r.content), t.is_error == true, tostring(t.content)
                "#,
            )
            .await;
            assert!(res_err, "all-offline list_mcp_resources must return is_error: {res_msg}");
            assert!(res_msg.contains("dead"), "{res_msg}");
            assert!(tpl_err, "all-offline list_mcp_resource_templates must return is_error: {tpl_msg}");
            assert!(tpl_msg.contains("dead"), "{tpl_msg}");
            h.shutdown().await;
        }

        // Partial success: 1 live + 1 offline server -> returns live resources + errors array.
        let env2 = TestEnv::new().await;
        let fake = Fake::new(&env2, "partial");
        let live = with(fake.entry(json!({ "rich": true, "tools": ["echo"] })), json!({ "tier": "direct" }));
        let h2 = env2
            .host()
            .builtins(&["mcp"])
            .config(servers(json!({ "live": live, "dead": offline })))
            .no_session()
            .build()
            .await;
        expose(&h2);
        wait_until(15, "live mcp tool", || {
            let h2 = h2.clone();
            async move { eval::<bool>(&h2, "return T:get('mcp__live__echo') ~= nil").await }
        })
        .await;
        let (r_json, t_json): (String, String) = eval(
            &h2,
            r#"
            local r = T:execute({ id = "r2", name = "list_mcp_resources", arguments = {} }, {})
            local t = T:execute({ id = "t2", name = "list_mcp_resource_templates", arguments = {} }, {})
            assert(not r.is_error, tostring(r.content))
            assert(not t.is_error, tostring(t.content))
            return tostring(r.content), tostring(t.content)
            "#,
        )
        .await;
        let r_val: serde_json::Value = serde_json::from_str(&r_json).unwrap();
        let t_val: serde_json::Value = serde_json::from_str(&t_json).unwrap();
        assert_eq!(r_val["errors"][0]["server"], "dead", "{r_val}");
        assert_eq!(t_val["errors"][0]["server"], "dead", "{t_val}");
        h2.shutdown().await;
    })
    .await
}

/// When the active model does not accept images, MCP image
/// tool results are replaced with an explanatory text block; when the model accepts images, the
/// image block is preserved.
#[tokio::test]
async fn mcp_image_result_is_replaced_with_text_when_model_lacks_image_support() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "img-model");
        let entry = with(fake.entry(json!({ "tools": ["image"] })), json!({ "tier": "direct" }));
        let cfg = json!({
            "models": {
                "faux/text-only": { "context_window": 100000, "max_output": 4096, "input": ["text"] },
                "faux/vision": { "context_window": 100000, "max_output": 4096, "input": ["text", "image"] }
            },
            "plugins": {
                "mcp": { "servers": { "fake": entry } }
            }
        });
        let h = env.host().builtins(&["mcp"]).faux(json!([])).config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "image tool ready", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__image') ~= nil").await }
        })
        .await;

        let (no_img_type, no_img_text, img_type, img_mime): (String, String, String, String) = eval(
            &h,
            r#"local llm = C.cordis:get("llm")
               llm:set_model("faux/text-only", { save = false })
               local r1 = T:execute({ id = "i1", name = "mcp__fake__image", arguments = {} }, {})
               llm:set_model("faux/vision", { save = false })
               local r2 = T:execute({ id = "i2", name = "mcp__fake__image", arguments = {} }, {})
               return tostring(r1.content[1].type), tostring(r1.content[1].text or ""),
                      tostring(r2.content[1].type), tostring(r2.content[1].mime or "")"#,
        )
        .await;
        assert_eq!(no_img_type, "text", "text-only model must not receive image block: {no_img_text}");
        assert!(
            no_img_text.contains("[image (image/png) omitted: the current model doesn't accept images]"),
            "{no_img_text}"
        );
        assert_eq!((img_type.as_str(), img_mime.as_str()), ("image", "image/png"));
        h.shutdown().await;
    })
    .await
}

/// Final provider request for MCP image tool results sends the sniffed real format for a
/// mislabelled image, replaces corrupt data with a text placeholder so history is not poisoned,
/// and preserves a correctly labelled image.
#[tokio::test]
async fn mcp_validates_image_mime_types_in_final_provider_request() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "img-mime-93");
        let entry = with(fake.entry(json!({ "tools": ["image"] })), json!({ "tier": "direct" }));
        let cfg = json!({
            "plugins": {
                "mcp": { "servers": { "fake": entry } }
            }
        });
        let mut jpg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([12, 34, 56])))
            .write_to(&mut std::io::Cursor::new(&mut jpg_bytes), image::ImageFormat::Jpeg)
            .unwrap();
        let jpg_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &jpg_bytes);

        let capture_path = env.home.path().join("mcp93-provider-request.json");
        let plugins_dir = env.home.path().join("config/plugins");
        let provider_plugin_dir = plugins_dir.join("record-mcp93");
        std::fs::create_dir_all(&provider_plugin_dir).unwrap();
        std::fs::write(
            provider_plugin_dir.join("init.lua"),
            format!(
                r#"local png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg=="
local jpg_b64 = {jpg_b64:?}
local step = 0
return {{
    name = "record-mcp93",
    inject = {{ "llm" }},
    apply = function(ctx)
        ctx.llm:register_provider({{
            provider = "recmcp93",
            no_key = true,
            models = {{ {{ model_id = "vision", name = "Rec Vision", input = {{ "text", "image" }} }} }},
            stream = function(req)
                step = step + 1
                if step == 1 then
                    return {{
                        role = "assistant",
                        stop_reason = "tool_use",
                        content = {{
                            {{ type = "tool_call", id = "c_mislabelled", name = "mcp__fake__image", arguments = {{ data = jpg_b64, mimeType = "image/png" }} }},
                            {{ type = "tool_call", id = "c_corrupt", name = "mcp__fake__image", arguments = {{ data = "AQID", mimeType = "image/png" }} }},
                            {{ type = "tool_call", id = "c_valid", name = "mcp__fake__image", arguments = {{ data = png_b64, mimeType = "image/png" }} }},
                        }},
                    }}
                end
                mare.fs.write({capture_path:?}, mare.json.encode(req.messages))
                return {{ role = "assistant", stop_reason = "stop", content = {{ {{ type = "text", text = "done" }} }} }}
            end,
        }})
    end,
}}"#,
            ),
        )
        .unwrap();

        let h = env
            .host()
            .builtins(&["mcp"])
            .faux(json!([]))
            .config(cfg)
            .no_session()
            .user_plugins()
            .build()
            .await;
        expose(&h);
        wait_until(15, "record provider ready", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"
                    for _, provider in ipairs(C.cordis:get("llm"):providers()) do
                        if provider.name == "recmcp93" then return true end
                    end
                    return false
                    "#,
                )
                .await
            }
        })
        .await;
        wait_until(15, "image tool ready", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__image') ~= nil").await }
        })
        .await;

        exec(
            &h,
            r#"
            local L = C.cordis:get("llm")
            assert(L:set_model("recmcp93/vision", { save = false }))
            local started = A:prompt("inspect three mcp images")
            local res = A:wait(started.turn_id)
            assert(res and res.text == "done", mare.json.encode(res))
            "#,
        )
        .await;
        let captured: Value = serde_json::from_str(&std::fs::read_to_string(&capture_path).unwrap()).unwrap();

        let msgs = captured.as_array().expect("captured messages");
        let tool_results: Vec<&Value> = msgs.iter().filter(|m| m["role"] == "tool_result").collect();
        assert_eq!(tool_results.len(), 3, "expected 3 tool_result messages in provider request: {captured}");

        let by_id = |id: &str| -> &Value {
            tool_results.iter().copied().find(|m| m["tool_call_id"] == id).unwrap_or_else(|| panic!("missing {id}"))
        };

        let mislabelled = by_id("c_mislabelled")["content"].as_array().unwrap();
        assert_eq!(mislabelled[0]["type"], "image", "{mislabelled:?}");
        assert_eq!(mislabelled[0]["mime"], "image/jpeg", "JPEG bytes declared as image/png must be sniffed as image/jpeg: {mislabelled:?}");

        let corrupt = by_id("c_corrupt")["content"].as_array().unwrap();
        assert_eq!(corrupt[0]["type"], "text", "corrupt MCP image must become a text placeholder: {corrupt:?}");
        assert!(
            corrupt[0]["text"].as_str().unwrap_or("").contains("[image (image/png) omitted:"),
            "expected placeholder explaining corrupt image: {corrupt:?}"
        );

        let valid = by_id("c_valid")["content"].as_array().unwrap();
        assert_eq!(valid[0]["type"], "image", "{valid:?}");
        assert_eq!(valid[0]["mime"], "image/png", "{valid:?}");

        h.shutdown().await;
    })
    .await
}

/// #490: MCP prompt images must be validated from their actual bytes (sniffing mislabelled
/// images and rejecting corrupt payloads instead of forwarding untrusted declared MIME).
#[tokio::test]
async fn mcp_prompt_validates_image_mime_types_and_rejects_corrupt_images() {
    local(async {
        let mut jpg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([12, 34, 56])))
            .write_to(&mut std::io::Cursor::new(&mut jpg_bytes), image::ImageFormat::Jpeg)
            .unwrap();
        let jpg_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &jpg_bytes);

        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "imgp-validate");
        let entry = with(
            fake.entry(json!({ "rich": true, "tools": ["echo"], "jpg_b64": jpg_b64 })),
            json!({ "tier": "direct" }),
        );
        let cfg = servers(json!({ "fake": entry }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "img_prompt_mixed command ready", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__echo') ~= nil").await }
        })
        .await;

        let submitted_json: String = eval(
            &h,
            r#"
            local captured = nil
            local off = C.cordis:on("input/submit", function(ev)
                captured = { text = ev.text, images = ev.images }
                ev.handled = true
            end)
            assert(C.cordis:get("commands"):run("/mcp__fake__img_prompt_mixed"))
            off()
            return mare.json.encode(captured)
            "#,
        )
        .await;
        let submitted: Value = serde_json::from_str(&submitted_json).unwrap();

        let text = submitted["text"].as_str().unwrap_or("");
        assert!(
            text.contains("[image (image/png) omitted:"),
            "corrupt prompt image must be replaced with an omission placeholder: {submitted}"
        );
        let imgs = submitted["images"].as_array().expect("valid images array");
        assert_eq!(imgs.len(), 2, "corrupt image must be dropped from submitted images: {submitted}");
        assert_eq!(
            imgs[0]["mime"], "image/jpeg",
            "JPEG bytes declared as image/png must be sniffed as image/jpeg: {submitted}"
        );
        assert_eq!(imgs[1]["mime"], "image/png", "valid PNG image must keep image/png: {submitted}");

        h.shutdown().await;
    })
    .await
}

/// #752 A-P1-30: MCP resource image blobs must go through `D.results.validate_image` (`mare.image.validate`),
/// sniffing mislabelled MIME types and converting corrupt / unsupported payloads into text placeholders.
#[tokio::test]
async fn mcp_resource_validates_image_blobs_and_rejects_corrupt_or_svg_blobs() {
    local(async {
        let mut jpg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([12, 34, 56])))
            .write_to(&mut std::io::Cursor::new(&mut jpg_bytes), image::ImageFormat::Jpeg)
            .unwrap();
        let jpg_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &jpg_bytes);

        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "imgr-validate");
        let entry = with(
            fake.entry(json!({ "rich": true, "tools": ["echo"], "jpg_b64": jpg_b64 })),
            json!({ "tier": "direct" }),
        );
        let cfg = servers(json!({ "fake": entry }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "read_mcp_resource tool ready", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('read_mcp_resource') ~= nil").await }
        })
        .await;

        let res_json: String = eval(
            &h,
            r#"
            local validate_calls = 0
            local orig_validate = mare.image.validate
            mare.image.validate = function(...)
                validate_calls = validate_calls + 1
                return orig_validate(...)
            end
            local res = T:execute({
                id = "res_img_1",
                name = "read_mcp_resource",
                arguments = { server = "fake", uri = "mem://img_blob_mixed" },
            }, {})
            mare.image.validate = orig_validate
            return mare.json.encode({ validate_calls = validate_calls, res = res })
            "#,
        )
        .await;
        let parsed: Value = serde_json::from_str(&res_json).unwrap();
        assert_eq!(parsed["validate_calls"], 4, "all 4 image resource blobs must go through validate_image: {parsed}");
        let parts = parsed["res"]["content"].as_array().expect("resource content array");
        assert_eq!(parts.len(), 4, "{parsed}");

        assert_eq!(parts[0]["type"], "image", "{parsed}");
        assert_eq!(
            parts[0]["mime"], "image/jpeg",
            "JPEG blob labelled image/png must be sniffed as image/jpeg: {parsed}"
        );

        assert_eq!(parts[1]["type"], "text", "corrupt image blob must omit to text placeholder: {parsed}");
        assert!(
            parts[1]["text"].as_str().unwrap_or("").contains("[image (image/png) omitted:"),
            "expected omission message for corrupt blob: {parsed}"
        );

        assert_eq!(parts[2]["type"], "text", "SVG image blob must omit to text placeholder: {parsed}");
        assert!(
            parts[2]["text"].as_str().unwrap_or("").contains("[image (image/svg+xml) omitted:"),
            "expected omission message for SVG blob: {parsed}"
        );

        assert_eq!(parts[3]["type"], "image", "{parsed}");
        assert_eq!(parts[3]["mime"], "image/png", "valid PNG blob must retain image/png: {parsed}");

        h.shutdown().await;
    })
    .await
}
