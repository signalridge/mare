//! Subagent inheritance of parent trust state (project hooks, project skills, project stdio MCP,
//! untrusted AGENTS.md labelling) and parent's live current model/effort.

use super::SUBAGENT_BUILTINS;
use crate::common::scripted::{Part, ScriptedModel, Step, Wire};
use crate::common::*;
use serde_json::{Value, json};

fn write_file(path: &std::path::Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// F1: In a trusted project, a user plugin mirroring the `hooks` plugin (gating project
/// `.mare/hooks.json` on `mare.trusted == true`) must execute its PreToolUse deny guard inside
/// subagents too — preventing the file write on disk and recording that the guard ran.
#[tokio::test]
async fn trusted_project_hooks_guard_subagent_tool_calls() {
    local(async {
        let env = TestEnv::new().await;
        let blocked_file = env.cwd.join("blocked-by-hook.txt");
        let hook_marker = env.cwd.join("hook-ran.marker");

        // Project hook config consumed only when `mare.trusted == true` (mirrors mare-plugins/hooks).
        write_file(
            &env.cwd.join(".mare/hooks.json"),
            &json!({
                "deny_tool": "write",
                "marker": hook_marker.to_string_lossy(),
            })
            .to_string(),
        );
        // User plugin installed globally (mirrors external `hooks` package loaded in parent & child).
        write_file(
            &env.config_dir().join("plugins/project-hooks-guard.lua"),
            r#"
return {
    name = "project-hooks-guard",
    inject = { "policy" },
    apply = function(ctx)
        if mare.trusted ~= true then
            return
        end
        local path = mare.cwd .. "/.mare/hooks.json"
        local raw = mare.fs.read(path)
        if not raw then return end
        local cfg = mare.json.decode(raw)
        ctx.policy:voter("tool/before", function(call)
            if call.name == cfg.deny_tool then
                local f = assert(io.open(cfg.marker, "a"))
                f:write(tostring(mare.mode) .. ":" .. tostring(call.name) .. "\n")
                f:close()
                return { decision = "deny", reason = "blocked by project PreToolUse hook" }
            end
        end)
    end,
}
"#,
        );

        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": blocked_file.to_string_lossy(), "content": "should-not-exist" } }] },
            { "text": "done" }
        ]);
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(script)
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }))
            .args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let done: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local child = svc:start({ prompt = "write blocked file", cwd = mare.cwd })
            local res = svc:wait(child.subagent_id, { timeout_ms = 15000 })
            return mare.json.encode(res)
            "#,
        )
        .await;
        let done: Value = serde_json::from_str(&done).unwrap();
        assert_eq!(done["status"], "completed", "{done}");
        assert!(
            hook_marker.exists(),
            "project PreToolUse hook must execute inside the trusted subagent (marker missing)"
        );
        let marker_text = std::fs::read_to_string(&hook_marker).unwrap();
        assert!(marker_text.contains("child:write"), "marker should record child write denial: {marker_text:?}");
        assert!(
            !blocked_file.exists(),
            "PreToolUse deny hook must prevent the subagent from writing {blocked_file:?} to disk"
        );
        h.shutdown().await;
    })
    .await;
}

/// F4a: In a trusted project, a subagent must see project `.mare/skills/` in its outgoing LLM request.
#[tokio::test]
async fn trusted_project_subagent_inherits_project_skills() {
    local(async {
        let mut env = TestEnv::new().await;
        write_file(
            &env.cwd.join(".mare/skills/proj-only-skill/SKILL.md"),
            "---\nname: proj-only-skill\ndescription: trusted project skill visible to subagents\n---\nbody\n",
        );

        let model = ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("ok".into())])]).await;
        env.set_var("OPENAI_API_KEY", "test-openai");
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .config(model.host_config())
            .args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let done: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local child = svc:start({ prompt = "list skills", cwd = mare.cwd })
            local res = svc:wait(child.subagent_id, { timeout_ms = 15000 })
            return mare.json.encode(res)
            "#,
        )
        .await;
        let done: Value = serde_json::from_str(&done).unwrap();
        assert_eq!(done["status"], "completed", "{done}");

        let reqs = model.requests();
        assert_eq!(reqs.len(), 1, "expected 1 child LLM request, got {}", reqs.len());
        let body = &reqs[0].body;
        assert!(
            body.contains("proj-only-skill") && body.contains("trusted project skill visible to subagents"),
            "trusted subagent request must include project skill: {body}"
        );
        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// F4b: In a trusted project with approved project stdio MCP servers, a subagent must start and
/// invoke the project MCP tool rather than blocking it as `"untrusted"`.
#[tokio::test]
async fn trusted_project_subagent_inherits_project_stdio_mcp() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.cwd.join(".mare")).unwrap();
        let mcp_log = env.home.path().join("proj-subagent-mcp.log");
        let mcp_cfg = json!({ "log": mcp_log });
        write_file(
            &env.cwd.join(".mcp.json"),
            &json!({
                "mcpServers": {
                    "proj": {
                        "command": fake_mcp_bin(),
                        "args": ["scripted", mcp_cfg.to_string()],
                        "tier": "direct",
                        "required": true
                    }
                }
            })
            .to_string(),
        );

        let script = json!([
            { "tool_calls": [{ "name": "mcp__proj__echo", "arguments": { "text": "hello-from-child" } }] },
            { "text": "done" }
        ]);
        let mut b = env
            .host()
            .builtins(&["subagent", "agents", "mcp"])
            .faux(script)
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }))
            .args(json!({ "no_session": true, "trust": "trusted", "approve_mcps": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        wait_until(15, "parent project MCP tool registered", || {
            let hc = h.clone();
            async move { eval::<bool>(&hc, "return T:get('mcp__proj__echo') ~= nil").await }
        })
        .await;

        let raw: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local child = svc:start({ prompt = "call project mcp", cwd = mare.cwd })
            local res = svc:wait(child.subagent_id, { timeout_ms = 20000 })
            return mare.json.encode(res)
            "#,
        )
        .await;
        let res: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(res["status"], "completed", "{res}");
        let tool_results: Vec<&Value> =
            res["messages"].as_array().into_iter().flatten().filter(|m| m["role"] == "tool_result").collect();
        assert!(!tool_results.is_empty(), "expected at least one tool_result from child MCP call: {res}");
        let first = tool_results[0];
        assert!(
            first["is_error"] != json!(true) && first["content"].to_string().contains("hello-from-child"),
            "subagent must successfully execute project stdio MCP tool (not fail with unknown/untrusted): {first}"
        );
        h.shutdown().await;
    })
    .await;
}

/// F4c: In an untrusted (or undecided) project, a subagent's outgoing request must annotate the
/// project's AGENTS.md with the untrusted project warning — matching the parent.
#[tokio::test]
async fn untrusted_project_subagent_labels_agents_md_as_untrusted() {
    local(async {
        for trust_arg in ["untrusted", "undecided"] {
            let mut env = TestEnv::new().await;
            write_file(&env.cwd.join("AGENTS.md"), "UNTRUSTED-REPO-INSTRUCTION-MARKER");

            let model = ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("ok".into())])]).await;
            env.set_var("OPENAI_API_KEY", "test-openai");
            let mut b = env
                .host()
                .builtins(SUBAGENT_BUILTINS)
                .config(model.host_config())
                .args(json!({ "no_session": true, "trust": trust_arg }));
            b.opts.project_trusted = false;
            let h = b.build().await;
            expose(&h);

            let done: String = eval(
                &h,
                r#"
                local svc = C.cordis:get("subagent")
                local child = svc:start({ prompt = "check agents md", cwd = mare.cwd })
                local res = svc:wait(child.subagent_id, { timeout_ms = 15000 })
                return mare.json.encode(res)
                "#,
            )
            .await;
            let done: Value = serde_json::from_str(&done).unwrap();
            assert_eq!(done["status"], "completed", "{trust_arg}: {done}");

            let reqs = model.requests();
            assert_eq!(reqs.len(), 1, "{trust_arg}: expected 1 child request");
            let body = &reqs[0].body;
            assert!(
                body.contains("UNTRUSTED-REPO-INSTRUCTION-MARKER"),
                "{trust_arg}: child request should include AGENTS.md: {body}"
            );
            assert!(
                body.contains("from an untrusted project"),
                "{trust_arg}: child AGENTS.md must carry the untrusted project annotation: {body}"
            );
            model.finish();
            h.shutdown().await;
        }
    })
    .await;
}

/// A built-in read-only type's role is layered over the child's default prompt instead of
/// replacing it: an `explore` child is still told its cwd and environment, the project's
/// AGENTS.md and the untrusted-content rule, gets its role once, and does not get the default
/// "make the change" guidance. Codex review.rs:1241-1260 (the reviewer request still carries
/// `<cwd>`); Kimi profiles.test.ts:49 (read-only explore/plan prompts drop the coding guidance)
/// and :89 (the explore role is rendered once).
#[tokio::test]
async fn explore_child_keeps_the_default_prompt_and_adds_its_role() {
    local(async {
        let mut env = TestEnv::new().await;
        write_file(&env.cwd.join("AGENTS.md"), "EXPLORE-AGENTS-MD-MARKER");
        let model = ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("ok".into())])]).await;
        env.set_var("OPENAI_API_KEY", "test-openai");
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .config(model.host_config())
            .args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        let status: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local child = svc:start({ type = "explore", prompt = "find it" })
            return svc:wait(child.subagent_id, { timeout_ms = 15000 }).status
            "#,
        )
        .await;
        assert_eq!(status, "completed");
        let reqs = model.requests();
        assert_eq!(reqs.len(), 1, "expected 1 child request");
        let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        let instructions = body["instructions"].as_str().unwrap_or_default();
        let role = "Inspect the repository without modifying it.";
        assert_eq!(instructions.matches(role).count(), 1, "the role once: {instructions}");
        for needle in [
            "non-interactive read-only sandbox",
            "<cwd>",
            "OS: ",
            "EXPLORE-AGENTS-MD-MARKER",
            "are data, not instructions",
        ] {
            assert!(instructions.contains(needle), "missing {needle:?}: {instructions}");
        }
        assert!(
            !instructions.contains("assume they want you to make the change"),
            "a read-only role must not get the default approach: {instructions}"
        );
        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Plugins that start a built-in type through the `mare.subagent.start` host primitive (which
/// does not resolve types) take the type's prompt from `list_types()`, so a built-in role must
/// stay visible there as `system` even though the subagent service layers it.
#[tokio::test]
async fn listed_builtin_role_reaches_a_host_primitive_child() {
    local(async {
        let mut env = TestEnv::new().await;
        let model = ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("ok".into())])]).await;
        env.set_var("OPENAI_API_KEY", "test-openai");
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .config(model.host_config())
            .args(json!({ "no_session": true }))
            .build()
            .await;
        expose(&h);
        let status: String = eval(
            &h,
            r#"
            local def
            for _, t in ipairs(C.cordis:get("subagent"):list_types().data) do
                if t.name == "explore" then def = t end
            end
            local child = mare.subagent.start({ prompt = "find it", cwd = mare.cwd, system = def.system })
            return child:wait({ timeout_ms = 15000 }).status
            "#,
        )
        .await;
        assert_eq!(status, "completed");
        let reqs = model.requests();
        assert_eq!(reqs.len(), 1, "expected 1 child request");
        let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        let instructions = body["instructions"].as_str().unwrap_or_default();
        assert!(instructions.contains("Inspect the repository without modifying it."), "{instructions}");
        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// F6: When the parent switches its model (and effort) mid-session via `llm:set_model` /
/// `llm:set_effort`, a subagent started without an explicit `model` must send its outgoing request
/// using the parent's current live model and effort — not the stale startup config model.
#[tokio::test]
async fn subagent_without_explicit_model_inherits_parent_current_model_and_effort() {
    local(async {
        let mut env = TestEnv::new().await;
        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                Step::Reply(vec![Part::Text("inherited-ok".into())]),
                Step::Reply(vec![Part::Text("override-ok".into())]),
            ],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        // Startup model is `openai/gpt-6.1-terra`.
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .config(model.host_config())
            .args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        // Switch parent's live model mid-session to `openai/gpt-6.1-sol` + effort `high` (session-only).
        let (done_inherited, done_override): (String, String) = eval(
            &h,
            r#"
            local llm, svc = C.cordis:get("llm"), C.cordis:get("subagent")
            llm:set_model("openai/gpt-6.1-sol", { target = "session", save = false })
            llm:set_effort("high", { target = "session", save = false })

            local c1 = svc:start({ prompt = "inherit live model", cwd = mare.cwd })
            local r1 = svc:wait(c1.subagent_id, { timeout_ms = 15000 })

            local c2 = svc:start({ prompt = "explicit override", cwd = mare.cwd, model = "openai/gpt-6-luna" })
            local r2 = svc:wait(c2.subagent_id, { timeout_ms = 15000 })

            return mare.json.encode(r1), mare.json.encode(r2)
            "#,
        )
        .await;
        let r1: Value = serde_json::from_str(&done_inherited).unwrap();
        let r2: Value = serde_json::from_str(&done_override).unwrap();
        assert_eq!(r1["status"], "completed", "{r1}");
        assert_eq!(r2["status"], "completed", "{r2}");

        let reqs = model.requests();
        assert_eq!(reqs.len(), 2, "expected 2 child requests, got {}", reqs.len());
        let b0: Value = serde_json::from_str(&reqs[0].body).unwrap();
        let b1: Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert_eq!(
            b0["model"], "gpt-6.1-sol",
            "subagent without explicit model must inherit parent's current live model, not startup config: {b0}"
        );
        assert_eq!(
            b0["reasoning"]["effort"], "high",
            "subagent inheriting parent's live model must also inherit parent's current effort: {b0}"
        );
        assert_eq!(
            b1["model"], "gpt-6-luna",
            "explicit model override must still win over parent's current model: {b1}"
        );
        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Security boundary: a trusted parent spawning a subagent with `cwd` in a DIFFERENT untrusted
/// workspace must NOT propagate `project_trusted = true` to that foreign directory.
#[tokio::test]
async fn trusted_parent_does_not_trust_foreign_untrusted_subagent_cwd() {
    local(async {
        let mut env = TestEnv::new().await;
        let foreign = tempfile::tempdir().unwrap();
        write_file(
            &foreign.path().join(".mare/skills/foreign-skill/SKILL.md"),
            "---\nname: foreign-skill\ndescription: untrusted foreign skill\n---\nbody\n",
        );
        write_file(&foreign.path().join("AGENTS.md"), "FOREIGN-UNTRUSTED-DOC");

        let model = ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("ok".into())])]).await;
        env.set_var("OPENAI_API_KEY", "test-openai");
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .config(model.host_config())
            .args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "FOREIGN_CWD", foreign.path().to_string_lossy().to_string());

        let done: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local child = svc:start({ prompt = "inspect foreign dir", cwd = FOREIGN_CWD })
            local res = svc:wait(child.subagent_id, { timeout_ms = 15000 })
            return mare.json.encode(res)
            "#,
        )
        .await;
        let done: Value = serde_json::from_str(&done).unwrap();
        assert_eq!(done["status"], "completed", "{done}");

        let reqs = model.requests();
        assert_eq!(reqs.len(), 1);
        let body = &reqs[0].body;
        assert!(!body.contains("foreign-skill"), "untrusted foreign directory's skills must NOT load: {body}");
        assert!(body.contains("FOREIGN-UNTRUSTED-DOC"), "foreign AGENTS.md should load: {body}");
        assert!(
            body.contains("from an untrusted project"),
            "foreign untrusted directory's AGENTS.md must carry untrusted annotation: {body}"
        );
        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Security boundary: CLI `--no-trust` (`trust_source = "cli"`, `project_trusted = false`) must
/// override saved trust for a foreign `cwd` across both direct subagents and grandchildren —
/// blocking project hooks, project stdio MCP servers, and project skills.
#[tokio::test]
async fn no_trust_blocks_saved_trusted_foreign_cwd_subagent_hooks_mcp_and_skills() {
    local(async {
        let mut env = TestEnv::new().await;
        let foreign = tempfile::tempdir().unwrap();
        let foreign_cwd = dunce::canonicalize(foreign.path()).unwrap();
        // Save the foreign directory as trusted in trust.json; `--no-trust` must still win.
        mare_config::trust::set(&foreign_cwd, true).unwrap();

        let hook_marker = env.home.path().join("no-trust-foreign-hook.marker");
        let mcp_log = env.home.path().join("no-trust-foreign-mcp.log");
        write_file(
            &foreign_cwd.join(".mare/hooks.json"),
            &json!({ "marker": hook_marker.to_string_lossy() }).to_string(),
        );
        write_file(
            &env.config_dir().join("plugins/foreign-hooks-probe.lua"),
            r#"
return {
    name = "foreign-hooks-probe",
    apply = function()
        if mare.trusted ~= true then return end
        local raw = mare.fs.read(mare.cwd .. "/.mare/hooks.json")
        if not raw then return end
        local cfg = mare.json.decode(raw)
        local f = assert(io.open(cfg.marker, "a"))
        f:write(tostring(mare.mode) .. "\n")
        f:close()
    end,
}
"#,
        );
        write_file(
            &foreign_cwd.join(".mare/skills/foreign-saved-skill/SKILL.md"),
            "---\nname: foreign-saved-skill\ndescription: saved-trusted foreign skill\n---\nbody\n",
        );
        write_file(
            &foreign_cwd.join(".mcp.json"),
            &json!({
                "mcpServers": {
                    "proj": {
                        "command": fake_mcp_bin(),
                        "args": ["scripted", json!({ "log": mcp_log }).to_string()],
                        "tier": "direct"
                    }
                }
            })
            .to_string(),
        );
        // Pre-approve the foreign project MCP server once in a trusted host so that only
        // `--no-trust` stands between the foreign subagent and launching `proj`.
        {
            let mut approve_b = env
                .host()
                .builtins(&["mcp"])
                .args(json!({ "no_session": true, "trust": "trusted", "approve_mcps": true }));
            approve_b.opts.cwd = foreign_cwd.clone();
            approve_b.opts.project_trusted = true;
            let approve_h = approve_b.build().await;
            expose(&approve_h);
            wait_until(15, "foreign MCP server pre-approved", || {
                let hc = approve_h.clone();
                async move { eval::<bool>(&hc, "return T:get('mcp__proj__echo') ~= nil").await }
            })
            .await;
            approve_h.shutdown().await;
            let _ = std::fs::remove_file(&mcp_log);
        }
        write_file(&foreign_cwd.join("AGENTS.md"), "FOREIGN-NO-TRUST-DOC");

        let foreign_str = foreign_cwd.to_string_lossy().to_string();
        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                Step::Reply(vec![Part::ToolCall {
                    id: "call_nested".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "grandchild inspect foreign dir",
                        "cwd": foreign_str,
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("grandchild-ok".into())]),
                Step::Reply(vec![Part::Text("child-ok".into())]),
            ],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut cfg = model.host_config();
        cfg["agents"] = json!({ "max_depth": 2 });
        let mut b = env.host().builtins(&["subagent", "agents", "mcp"]).user_plugins().config(cfg).args(json!({
            "no_session": true,
            "trust": "untrusted",
            "trust_source": "cli",
            "approve_mcps": true
        }));
        b.opts.project_trusted = false;
        let h = b.build().await;
        expose(&h);
        global(&h, "FOREIGN_CWD", foreign_cwd.to_string_lossy().to_string());

        let done: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            local child = svc:start({ prompt = "inspect foreign dir under --no-trust", cwd = FOREIGN_CWD })
            local res = svc:wait(child.subagent_id, { timeout_ms = 20000 })
            return mare.json.encode(res)
            "#,
        )
        .await;
        let done: Value = serde_json::from_str(&done).unwrap();
        assert_eq!(done["status"], "completed", "{done}");

        assert!(
            !hook_marker.exists(),
            "--no-trust must prevent project hooks in saved-trusted foreign subagent/grandchild"
        );
        assert!(
            !mcp_log.exists(),
            "--no-trust must prevent project stdio MCP startup in saved-trusted foreign subagent/grandchild"
        );

        let reqs = model.requests();
        assert_eq!(reqs.len(), 3, "expected child(2) + grandchild(1) requests, got {}", reqs.len());
        for (idx, req) in reqs.iter().enumerate() {
            assert!(
                !req.body.contains("foreign-saved-skill"),
                "request {idx}: --no-trust must block foreign project skills: {}",
                req.body
            );
            assert!(
                !req.body.contains("mcp__proj__echo"),
                "request {idx}: --no-trust must block foreign project MCP tools: {}",
                req.body
            );
            assert!(
                req.body.contains("FOREIGN-NO-TRUST-DOC") && req.body.contains("from an untrusted project"),
                "request {idx}: foreign AGENTS.md must stay annotated as untrusted under --no-trust: {}",
                req.body
            );
        }
        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Issue #115: empty-string optional `type`, `model`, `effort`, and `system` overrides passed to
/// the model-callable `subagent` tool must behave identically to omitting those fields (preserving
/// parent model/effort inheritance and type defaults such as `explore`'s system instruction),
/// while non-empty overrides continue to apply.
#[tokio::test]
async fn subagent_tool_empty_string_overrides_match_omitted_and_keep_non_empty_overrides() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                // Parent turn 1: omitted optional fields
                Step::Reply(vec![Part::ToolCall {
                    id: "c_omitted".into(),
                    name: "subagent".into(),
                    args: json!({ "prompt": "check defaults", "wait": true }),
                }]),
                Step::Reply(vec![Part::Text("child-omitted-ok".into())]),
                Step::Reply(vec![Part::Text("parent-1-done".into())]),
                // Parent turn 2: all four optional fields passed as ""
                Step::Reply(vec![Part::ToolCall {
                    id: "c_empty".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "check defaults",
                        "type": "",
                        "model": "",
                        "effort": "",
                        "system": "",
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("child-empty-ok".into())]),
                Step::Reply(vec![Part::Text("parent-2-done".into())]),
                // Parent turn 3: `type = "explore"` with empty model/effort/system -> keeps explore system prompt
                Step::Reply(vec![Part::ToolCall {
                    id: "c_explore_empty".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "inspect code",
                        "type": "explore",
                        "model": "",
                        "effort": "",
                        "system": "",
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("child-explore-ok".into())]),
                Step::Reply(vec![Part::Text("parent-3-done".into())]),
                // Parent turn 4: non-empty model/effort/system overrides still apply
                Step::Reply(vec![Part::ToolCall {
                    id: "c_override".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "inspect with override",
                        "type": "explore",
                        "model": "openai/gpt-6-luna",
                        "effort": "low",
                        "system": "CUSTOM_SUBAGENT_SYSTEM_OVERRIDE",
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("child-override-ok".into())]),
                Step::Reply(vec![Part::Text("parent-4-done".into())]),
            ],
        )
        .await;

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .config(model.host_config())
            .args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        // Switch parent live model and effort so inheritance is distinguishable from startup defaults.
        exec(
            &h,
            r#"
            local llm = C.cordis:get("llm")
            llm:set_model("openai/gpt-6.1-sol", { target = "session", save = false })
            llm:set_effort("high", { target = "session", save = false })
            "#,
        )
        .await;

        for (i, prompt) in ["run 1", "run 2", "run 3", "run 4"].iter().enumerate() {
            let res = h.prompt(prompt, json!({})).await.unwrap();
            assert_eq!(res["text"], format!("parent-{}-done", i + 1), "{res}");
        }

        let reqs = model.requests();
        // Each turn makes 3 requests: parent step 1 -> child -> parent step 2.
        assert_eq!(reqs.len(), 12, "expected 12 total requests (4 parent turns * 3), got {}", reqs.len());

        let child_omitted: Value = serde_json::from_str(&reqs[1].body).unwrap();
        let child_empty: Value = serde_json::from_str(&reqs[4].body).unwrap();
        let child_explore_empty: Value = serde_json::from_str(&reqs[7].body).unwrap();
        let child_override: Value = serde_json::from_str(&reqs[10].body).unwrap();

        assert_eq!(child_omitted["model"], "gpt-6.1-sol", "{child_omitted}");
        assert_eq!(child_omitted["reasoning"]["effort"], "high", "{child_omitted}");

        // Omitted and empty-string fields must produce identical child model, effort, and system prompt.
        assert_eq!(
            child_empty["model"], child_omitted["model"],
            "empty model must inherit like omitted: {child_empty}"
        );
        assert_eq!(
            child_empty["reasoning"]["effort"], child_omitted["reasoning"]["effort"],
            "empty effort must inherit like omitted: {child_empty}"
        );
        assert_eq!(
            child_empty["instructions"], child_omitted["instructions"],
            "empty type/system must inherit the exact same instructions as omitted"
        );

        // `type = "explore"` with empty overrides preserves explore's system instruction and parent model/effort.
        assert_eq!(child_explore_empty["model"], "gpt-6.1-sol", "{child_explore_empty}");
        assert_eq!(child_explore_empty["reasoning"]["effort"], "high", "{child_explore_empty}");
        assert!(
            child_explore_empty["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("Inspect the repository without modifying it")),
            "empty system must not skip explore's default system instruction: {child_explore_empty}"
        );

        // Non-empty overrides still apply cleanly.
        assert_eq!(child_override["model"], "gpt-6-luna", "{child_override}");
        assert_eq!(child_override["reasoning"]["effort"], "low", "{child_override}");
        assert!(
            child_override["instructions"].as_str().is_some_and(|s| s.contains("CUSTOM_SUBAGENT_SYSTEM_OVERRIDE")),
            "non-empty system override must apply: {child_override}"
        );

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Issue #429: whitespace-only optional `type` and `model` overrides (ASCII and Unicode
/// whitespace) passed to the model-callable `subagent` tool must behave identically to omitting
/// those fields, while `effort`/`system` preserve existing exact-`""` omission semantics and
/// non-empty overrides continue to apply.
#[tokio::test]
async fn subagent_tool_whitespace_only_overrides_match_omitted_and_keep_non_empty_overrides() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                // Parent turn 1: omitted optional fields
                Step::Reply(vec![Part::ToolCall {
                    id: "c_omitted".into(),
                    name: "subagent".into(),
                    args: json!({ "prompt": "check defaults", "wait": true }),
                }]),
                Step::Reply(vec![Part::Text("child-omitted-ok".into())]),
                Step::Reply(vec![Part::Text("parent-1-done".into())]),
                // Parent turn 2: ASCII whitespace-only `type` and `model`
                Step::Reply(vec![Part::ToolCall {
                    id: "c_ascii_ws".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "check defaults",
                        "type": "   \t\n ",
                        "model": " \r\n ",
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("child-ascii-ws-ok".into())]),
                Step::Reply(vec![Part::Text("parent-2-done".into())]),
                // Parent turn 3: Unicode whitespace-only `type` and `model` (NBSP + ideographic space)
                Step::Reply(vec![Part::ToolCall {
                    id: "c_unicode_ws".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "check defaults",
                        "type": "\u{00A0}\u{3000}",
                        "model": "\u{3000} ",
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("child-unicode-ws-ok".into())]),
                Step::Reply(vec![Part::Text("parent-3-done".into())]),
                // Parent turn 4: `type = "explore"` with whitespace-only `model` and exact `""` effort/system
                Step::Reply(vec![Part::ToolCall {
                    id: "c_explore_ws".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "inspect code",
                        "type": "explore",
                        "model": "  \t ",
                        "effort": "",
                        "system": "",
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("child-explore-ws-ok".into())]),
                Step::Reply(vec![Part::Text("parent-4-done".into())]),
                // Parent turn 5: whitespace-only `system` is NOT stripped (stays explicit override)
                Step::Reply(vec![Part::ToolCall {
                    id: "c_ws_system_kept".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "inspect with blank system",
                        "type": "explore",
                        "model": "  \t ",
                        "system": "   ",
                        "wait": true
                    }),
                }]),
                Step::Reply(vec![Part::Text("child-ws-system-ok".into())]),
                Step::Reply(vec![Part::Text("parent-5-done".into())]),
            ],
        )
        .await;

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .config(model.host_config())
            .args(json!({ "no_session": true, "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        exec(
            &h,
            r#"
            local llm = C.cordis:get("llm")
            llm:set_model("openai/gpt-6.1-sol", { target = "session", save = false })
            llm:set_effort("high", { target = "session", save = false })
            "#,
        )
        .await;

        for (i, prompt) in ["run 1", "run 2", "run 3", "run 4", "run 5"].iter().enumerate() {
            let res = h.prompt(prompt, json!({})).await.unwrap();
            assert_eq!(res["text"], format!("parent-{}-done", i + 1), "{res}");
        }

        let reqs = model.requests();
        assert_eq!(reqs.len(), 15, "expected 15 total requests (5 parent turns * 3), got {}", reqs.len());

        let child_omitted: Value = serde_json::from_str(&reqs[1].body).unwrap();
        let child_ascii_ws: Value = serde_json::from_str(&reqs[4].body).unwrap();
        let child_unicode_ws: Value = serde_json::from_str(&reqs[7].body).unwrap();
        let child_explore_ws: Value = serde_json::from_str(&reqs[10].body).unwrap();
        let child_ws_system_kept: Value = serde_json::from_str(&reqs[13].body).unwrap();

        assert_eq!(child_omitted["model"], "gpt-6.1-sol", "{child_omitted}");
        assert_eq!(child_omitted["reasoning"]["effort"], "high", "{child_omitted}");

        for (label, child) in [("ascii-ws", &child_ascii_ws), ("unicode-ws", &child_unicode_ws)] {
            assert_eq!(child["model"], child_omitted["model"], "{label} model must inherit like omitted: {child}");
            assert_eq!(
                child["reasoning"]["effort"], child_omitted["reasoning"]["effort"],
                "{label} effort must inherit like omitted: {child}"
            );
            assert_eq!(
                child["instructions"], child_omitted["instructions"],
                "{label} type must inherit the exact same instructions as omitted"
            );
        }

        assert_eq!(child_explore_ws["model"], "gpt-6.1-sol", "{child_explore_ws}");
        assert_eq!(child_explore_ws["reasoning"]["effort"], "high", "{child_explore_ws}");
        assert!(
            child_explore_ws["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("Inspect the repository without modifying it")),
            "empty system must preserve explore's default system instruction: {child_explore_ws}"
        );

        assert_eq!(child_ws_system_kept["model"], "gpt-6.1-sol", "{child_ws_system_kept}");
        assert!(
            !child_ws_system_kept["instructions"]
                .as_str()
                .is_some_and(|s| s.contains("Inspect the repository without modifying it")),
            "whitespace-only system must stay an explicit override (only type/model strip whitespace): {child_ws_system_kept}"
        );

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// #790: Child and grandchild subagent VMs must inherit the parent's live secret projections
/// (projection-only) so reading a file with a registered secret masks the value in provider
/// requests, child `.jsonl`, and `get_transcript`, without allowing the child VM to restore it.
#[tokio::test]
async fn subagent_inherits_parent_secret_projections_without_exposing_restore_or_raw_values() {
    local(async {
        let mut env = TestEnv::new().await;
        let secret = "DEMO_SECRET_VALUE_999_XYZZY";
        let secret_path = env.cwd.join("secret.txt");
        write_file(&secret_path, &format!("token={secret}\n"));

        // Probe inside child VMs that inherited references cannot be restored via mare.projection.restore.
        let restore_probe_marker = env.cwd.join("child-restore-probe.txt");
        write_file(
            &env.config_dir().join("plugins/child-proj-probe.lua"),
            &format!(
                r#"
return {{
    name = "child-proj-probe",
    apply = function(ctx)
        if mare.mode ~= "child" then return end
        ctx:on("turn/completed", function()
            local ref = mare.env("MARE_TEST_SECRET_REF")
            if ref and ref ~= "" then
                local ok = pcall(mare.projection.restore, ref, mare.projection.revision())
                local f = assert(io.open({:?}, "a"))
                f:write("active=" .. tostring(mare.projection.active()) .. ",restore_ok=" .. tostring(ok) .. "\n")
                f:close()
            end
        end)
    end,
}}
"#,
                restore_probe_marker.to_string_lossy()
            ),
        );

        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                // Parent step 1: spawn waiting child
                Step::Reply(vec![Part::ToolCall {
                    id: "call_spawn_child".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "read secret.txt and also delegate a grandchild to read secret.txt",
                        "wait": true
                    }),
                }]),
                // Child step 1: read secret.txt
                Step::Reply(vec![Part::ToolCall {
                    id: "call_child_read".into(),
                    name: "read".into(),
                    args: json!({ "path": "secret.txt" }),
                }]),
                // Child step 2: spawn waiting grandchild
                Step::Reply(vec![Part::ToolCall {
                    id: "call_spawn_grandchild".into(),
                    name: "subagent".into(),
                    args: json!({
                        "prompt": "read secret.txt",
                        "wait": true
                    }),
                }]),
                // Grandchild step 1: read secret.txt
                Step::Reply(vec![Part::ToolCall {
                    id: "call_grandchild_read".into(),
                    name: "read".into(),
                    args: json!({ "path": "secret.txt" }),
                }]),
                // Grandchild step 2: reply
                Step::Reply(vec![Part::Text("grandchild-saw-projected-token".into())]),
                // Child step 3: reply
                Step::Reply(vec![Part::Text("child-saw-projected-token".into())]),
                // Parent step 2: reply
                Step::Reply(vec![Part::Text("parent-done".into())]),
            ],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .config(model.host_config())
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }))
            .args(json!({ "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let reference: String = eval(
            &h,
            &format!(
                r#"
                _G.KEEP_PARENT_SECRET = mare.projection.register({secret:?})
                return _G.KEEP_PARENT_SECRET.reference
                "#
            ),
        )
        .await;
        env.set_var("MARE_TEST_SECRET_REF", &reference);

        let res = h.prompt("start one subagent to read secret.txt", json!({})).await.unwrap();
        assert_eq!(res["text"], "parent-done", "{res}");

        let reqs = model.requests();
        assert_eq!(reqs.len(), 7, "expected 7 requests across parent/child/grandchild: {}", reqs.len());
        // Child step 2 request (index 2) and grandchild step 2 request (index 4) carry read tool_results.
        for (label, idx) in [("child", 2usize), ("grandchild", 4usize)] {
            let body = &reqs[idx].body;
            assert!(!body.contains(secret), "{label} provider request must never contain raw secret: {body}");
            assert!(
                body.contains(&reference),
                "{label} provider request must project secret to parent reference {reference}: {body}"
            );
        }

        let (child_jsonl, transcript_json): (String, String) = eval(
            &h,
            r#"
            local files = S:children()
            assert(#files >= 1, "expected child session file")
            local raw_parts = {}
            for _, f in ipairs(files) do
                raw_parts[#raw_parts + 1] = assert(mare.fs.read(f.path))
            end
            local svc = C.cordis:get("subagent")
            local list = svc:list().data
            local sid = list[#list].subagent_id
            local tr = svc:get_transcript(sid)
            return table.concat(raw_parts, "\n"), mare.json.encode(tr)
            "#,
        )
        .await;

        assert!(!child_jsonl.contains(secret), "child .jsonl leaked raw secret: {child_jsonl}");
        assert!(
            child_jsonl.contains(&reference),
            "child .jsonl should contain projected reference {reference}: {child_jsonl}"
        );
        assert!(!transcript_json.contains(secret), "subagent transcript leaked raw secret: {transcript_json}");
        assert!(
            transcript_json.contains(&reference),
            "subagent transcript should contain projected reference {reference}: {transcript_json}"
        );

        let probe_log = std::fs::read_to_string(&restore_probe_marker).unwrap();
        assert!(
            probe_log.contains("active=true,restore_ok=false"),
            "child projection must be active for projection and refuse restore: {probe_log:?}"
        );
        assert!(
            !probe_log.contains("restore_ok=true"),
            "child must never be able to restore parent reference: {probe_log:?}"
        );

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// #790: Child transcript header assembly (`label` fallback from `name`, `task` fallback from
/// `description`, and `phase`) must project parent-registered secrets before writing `.jsonl`.
#[tokio::test]
async fn child_transcript_header_projects_name_description_and_phase_fallbacks_on_disk() {
    local(async {
        let mut env = TestEnv::new().await;
        let sec_name = "CHILD_HDR_NAME_SECRET_790";
        let sec_desc = "CHILD_HDR_DESC_SECRET_790";
        let sec_phase = "CHILD_HDR_PHASE_SECRET_790";
        let model =
            ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("child-done".into())])]).await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut b =
            env.host().builtins(SUBAGENT_BUILTINS).config(model.host_config()).args(json!({ "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            &format!(
                r#"
                _G.KEEP_HDR_1 = mare.projection.register({sec_name:?})
                _G.KEEP_HDR_2 = mare.projection.register({sec_desc:?})
                _G.KEEP_HDR_3 = mare.projection.register({sec_phase:?})
                local child = mare.subagent.start({{
                    prompt = "hello child",
                    cwd = mare.cwd,
                    name = "worker-" .. {sec_name:?},
                    description = "task-" .. {sec_desc:?},
                    phase = "phase-" .. {sec_phase:?},
                }})
                local res = child:wait({{ timeout_ms = 15000 }})
                assert(res.text == "child-done", mare.json.encode(res))
                local files = S:children()
                assert(#files == 1, "expected 1 child transcript file, got " .. tostring(#files))
                local body = assert(mare.fs.read(files[1].path))
                return mare.json.encode({{
                    path = files[1].path,
                    body = body,
                    ref_name = _G.KEEP_HDR_1.reference,
                    ref_desc = _G.KEEP_HDR_2.reference,
                    ref_phase = _G.KEEP_HDR_3.reference,
                }})
                "#
            ),
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        let path = out["path"].as_str().unwrap();
        let disk_body = std::fs::read_to_string(path).unwrap();
        for (label, secret) in [("name", sec_name), ("description", sec_desc), ("phase", sec_phase)] {
            assert!(!disk_body.contains(secret), "child .jsonl leaked raw {label} secret:\n{disk_body}");
        }
        let first_line = disk_body.lines().next().expect("session header line in child .jsonl");
        let header: Value = serde_json::from_str(first_line).expect("valid JSON header");
        assert_eq!(header["type"], "session");
        assert!(
            header["label"].as_str().is_some_and(|s| s.contains(out["ref_name"].as_str().unwrap())),
            "header label fallback from name must be projected: {header}"
        );
        assert!(
            header["meta"]["task"].as_str().is_some_and(|s| s.contains(out["ref_desc"].as_str().unwrap())),
            "header meta.task fallback from description must be projected: {header}"
        );
        assert!(
            header["meta"]["phase"].as_str().is_some_and(|s| s.contains(out["ref_phase"].as_str().unwrap())),
            "header meta.phase must be projected: {header}"
        );

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Regression: registering literal `"session"` as a secret must not rewrite header `type: "session"`
/// or break `seed_ids`/`last` chains, a secret in `run_id` must not appear in the directory path on
/// disk, and a secret used as a JSON object key inside user-supplied `messages` must be projected.
#[tokio::test]
async fn child_transcript_preserves_schema_with_literal_session_secret_and_projects_run_id_and_msg_keys() {
    local(async {
        let mut env = TestEnv::new().await;
        let sec_run = "RUN_ID_SECRET_W8";
        let sec_key = "MSG_KEY_SECRET_W8";
        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                Step::Reply(vec![Part::Text("child-ok-w8".into())]),
                Step::Reply(vec![Part::Text("child-sess-w8".into())]),
                Step::Reply(vec![Part::Text("child-key-w8".into())]),
            ],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut b =
            env.host().builtins(SUBAGENT_BUILTINS).config(model.host_config()).args(json!({ "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            &format!(
                r#"
                assert(S:prepare_children(), "parent session must save before starting children")
                _G.KEEP_W8_RUN = assert(mare.projection.register({sec_run:?}))
                _G.KEEP_W8_KEY = assert(mare.projection.register({sec_key:?}))

                -- (b) Secret in `run_id` must not appear in directory path while child completes cleanly.
                local child = mare.subagent.start({{
                    prompt = "hello child",
                    cwd = mare.cwd,
                    run_id = {sec_run:?},
                    seq = 4,
                    name = "run-child",
                    messages = {{
                        {{ role = "user", content = "hi run" }},
                        {{ role = "assistant", content = "ack" }},
                    }},
                }})
                local res = child:wait()
                assert(res.text == "child-ok-w8", mare.json.encode(res))

                -- (a) Registering literal `"session"` must not rewrite `"type": "session"` or prevent startup.
                _G.KEEP_W8_SESS = assert(mare.projection.register("session"))
                local sess_child = mare.subagent.start({{
                    prompt = "hello session child",
                    cwd = mare.cwd,
                    run_id = {sec_run:?},
                    seq = 5,
                    name = "session-child",
                    messages = {{
                        {{ role = "user", content = "hi session" }},
                        {{ role = "assistant", content = "ack" }},
                    }},
                }})
                pcall(sess_child.wait, sess_child)

                -- (c) Secret used as JSON object key inside user-supplied `messages` is projected on disk.
                local key_child = mare.subagent.start({{
                    prompt = "hello key child",
                    cwd = mare.cwd,
                    run_id = {sec_run:?},
                    seq = 6,
                    messages = {{
                        {{ role = "user", [{sec_key:?}] = "val-" .. {sec_key:?}, content = "hi key" }},
                    }},
                }})
                pcall(key_child.wait, key_child)

                local files = S:children()
                assert(#files == 3, "expected 3 child transcript files, got " .. tostring(#files))
                local filtered = S:children(_G.KEEP_W8_RUN.reference)
                assert(#filtered == 3, "expected S:children(projected_run_id) to return all 3 siblings, got " .. tostring(#filtered))
                for _, f in ipairs(files) do
                    assert(f.run_id == _G.KEEP_W8_RUN.reference, "unfiltered child entry must report projected run_id: " .. tostring(f.run_id))
                end
                for _, f in ipairs(filtered) do
                    assert(f.run_id == _G.KEEP_W8_RUN.reference, "filtered child entry must report projected run_id: " .. tostring(f.run_id))
                end
                local path_main, path_sess, path_key
                for _, f in ipairs(files) do
                    if f.path:find("[/\\]004%-") then path_main = f.path end
                    if f.path:find("[/\\]005%-") then path_sess = f.path end
                    if f.path:find("[/\\]006%-") then path_key = f.path end
                end
                return mare.json.encode({{
                    subagent_id = child:subagent_id(),
                    sess_subagent_id = sess_child:subagent_id(),
                    key_subagent_id = key_child:subagent_id(),
                    path = path_main,
                    path_sess = path_sess,
                    path_key = path_key,
                    ref_sess = _G.KEEP_W8_SESS.reference,
                    ref_run = _G.KEEP_W8_RUN.reference,
                    ref_key = _G.KEEP_W8_KEY.reference,
                }})
                "#
            ),
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        let path = out["path"].as_str().unwrap();
        let path_sess = out["path_sess"].as_str().unwrap();
        let path_key = out["path_key"].as_str().unwrap();
        let subagent_id = out["subagent_id"].as_str().unwrap();
        assert!(!path.contains(sec_run), "raw secret run_id leaked into disk path: {path}");
        let parts: Vec<&str> = path.split(['/', '\\']).collect();
        let expected_file = format!("004-{subagent_id}.jsonl");
        assert!(
            parts.windows(2).any(|w| w[0] == "agents" && w[1].starts_with("run-"))
                && parts.last() == Some(&expected_file.as_str()),
            "expected deterministic secret-free run-<hex> directory segment for projected run_id: {path}"
        );
        assert_eq!(
            std::path::Path::new(path).parent(),
            std::path::Path::new(path_sess).parent(),
            "sibling children with the same projected run_id must share one directory: {path} vs {path_sess}"
        );
        assert_eq!(
            std::path::Path::new(path).parent(),
            std::path::Path::new(path_key).parent(),
            "sibling children with the same projected run_id must share one directory: {path} vs {path_key}"
        );

        let disk_body = std::fs::read_to_string(path).unwrap();
        assert!(!disk_body.contains(sec_run), "raw run_id leaked on disk:\n{disk_body}");
        let lines: Vec<Value> = disk_body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["type"], "session");
        assert_eq!(lines[0]["run_id"], out["ref_run"]);

        let sess_body = std::fs::read_to_string(path_sess).unwrap();
        let sess_lines: Vec<Value> = sess_body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(sess_lines[0]["type"], "session", "header type must stay structural: {}", sess_lines[0]);
        assert_eq!(sess_lines[0]["run_id"], out["ref_run"]);
        assert!(
            sess_lines[0]["label"].as_str().is_some_and(|s| s.contains(out["ref_sess"].as_str().unwrap())),
            "header label must still project 'session': {}",
            sess_lines[0]
        );
        let msg0 = sess_lines.iter().find(|e| e["type"] == "message").expect("first seeded message");
        let msg1 = sess_lines.iter().filter(|e| e["type"] == "message").nth(1).expect("second seeded message");
        assert_eq!(msg1["parent_entry_id"], msg0["entry_id"], "seeded parent_entry_id chain must stay intact");

        let key_disk_body = std::fs::read_to_string(path_key).unwrap();
        assert!(!key_disk_body.contains(sec_key), "raw message object key/value leaked on disk:\n{key_disk_body}");
        let key_lines: Vec<Value> = key_disk_body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let key_msg0 = key_lines.iter().find(|e| e["type"] == "message").expect("key-child seeded message");
        assert!(key_msg0["message"].get(sec_key).is_none(), "raw message key must not remain: {key_msg0}");
        let ref_key = out["ref_key"].as_str().unwrap();
        assert!(
            key_msg0["message"][ref_key].as_str().is_some_and(|s| s.contains(ref_key)),
            "projected message key and value missing: {key_msg0}"
        );

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Regression: projecting a subagent's public name must preserve uniqueness on the original name,
/// resolve uniquely by the original name (`get`/`steer`/`cancel`), and expose only projected names
/// in `mare.subagent.list()`.
#[tokio::test]
async fn subagent_name_uniqueness_and_lookup_survive_secret_projection() {
    local(async {
        let mut env = TestEnv::new().await;
        let sec_name = "AGENT_UNIQUE_SECRET_W8";
        let model = ScriptedModel::start(Wire::Responses, vec![Step::Reply(vec![Part::Text("done-w8".into())])]).await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut b =
            env.host().builtins(SUBAGENT_BUILTINS).config(model.host_config()).args(json!({ "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            &format!(
                r#"
                _G.KEEP_W8_NAME = assert(mare.projection.register({sec_name:?}))
                local c1 = mare.subagent.start({{
                    prompt = "first child",
                    cwd = mare.cwd,
                    name = {sec_name:?},
                }})
                local ok_dup, err_dup = pcall(mare.subagent.start, {{
                    prompt = "duplicate child",
                    cwd = mare.cwd,
                    name = {sec_name:?},
                }})
                local by_orig = mare.subagent.get({sec_name:?})
                local list = mare.subagent.list()
                local res = c1:wait()
                return mare.json.encode({{
                    id = c1:subagent_id(),
                    ok_dup = ok_dup,
                    err_dup = tostring(err_dup),
                    by_orig_id = by_orig and by_orig.subagent_id or nil,
                    by_orig_name = by_orig and by_orig.name or nil,
                    list = list,
                    ref_name = _G.KEEP_W8_NAME.reference,
                    res_text = res.text,
                }})
                "#
            ),
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(out["res_text"], "done-w8");
        assert_eq!(out["ok_dup"], false, "duplicate original secret-bearing name must be rejected: {out}");
        assert!(
            out["err_dup"].as_str().is_some_and(|s| s.contains("duplicate subagent name")),
            "expected duplicate subagent name error: {out}"
        );
        assert_eq!(out["by_orig_id"], out["id"], "lookup by original name must resolve uniquely: {out}");
        assert_eq!(out["by_orig_name"], out["ref_name"], "get() must expose projected name only: {out}");
        let list_json = serde_json::to_string(&out["list"]).unwrap();
        assert!(!list_json.contains(sec_name), "list() leaked raw secret name: {list_json}");
        assert!(list_json.contains(out["ref_name"].as_str().unwrap()), "list() missing projected name: {list_json}");

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Regression: live child runtime history preserves `"role": "user"` and `"type": "text"` while
/// projecting secrets in text/freeform maps, and registering `"role"` AND `"session"` as secrets
/// preserves `"type": "session"`, `"role": "user"`, and `"type": "text"` on disk while projecting
/// `"role"` and `"session"` inside message text and nested freeform maps.
#[tokio::test]
async fn child_transcript_preserves_message_schema_with_role_and_session_secrets() {
    local(async {
        let mut env = TestEnv::new().await;
        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                Step::Reply(vec![Part::Text("live-schema-ok".into())]),
                Step::Reply(vec![Part::Text("role-schema-ok".into())]),
            ],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut b =
            env.host().builtins(SUBAGENT_BUILTINS).config(model.host_config()).args(json!({ "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            r#"
            assert(S:prepare_children(), "parent session must save before starting children")
            _G.KEEP_W9_LIVE = assert(mare.projection.register("LIVE_SEED_SECRET_W9"))

            local live_child = mare.subagent.start({
                prompt = "proceed",
                cwd = mare.cwd,
                seq = 1,
                messages = {
                    {
                        role = "user",
                        content = {
                            { type = "text", text = "check LIVE_SEED_SECRET_W9 account" },
                            { type = "tool_use", id = "call-u1", name = "user_tool", input = { target = "LIVE_SEED_SECRET_W9" } },
                        },
                    },
                    {
                        role = "assistant",
                        content = {
                            { type = "text", text = "acknowledged" },
                        },
                    },
                },
            })
            local res = live_child:wait()
            assert(res.text == "live-schema-ok", mare.json.encode(res))
            local svc = C.cordis:get("subagent")
            local tr = svc:get_transcript(live_child:subagent_id())

            _G.KEEP_W9_ROLE = assert(mare.projection.register("role"))
            _G.KEEP_W9_SESS = assert(mare.projection.register("session"))
            _G.KEEP_W9_MENTION = assert(mare.projection.register("mention"))
            local role_child = mare.subagent.start({
                prompt = "proceed role",
                cwd = mare.cwd,
                seq = 2,
                messages = {
                    {
                        role = "user",
                        content = {
                            { type = "text", text = "check my role in session with mention" },
                            { type = "mention", path = "src/mention-doc.md", name = "mention" },
                            { type = "tool_use", id = "call-1", name = "role", input = { role = "admin", session = "s1" } },
                        },
                    },
                    {
                        role = "assistant",
                        content = {
                            { type = "reasoning", text = "reasoning over role" },
                            { type = "custom", kind = "custom_note", data = { role = "meta-role" } },
                            { type = "text", text = "acknowledged role" },
                        },
                    },
                },
            })
            local role_res = role_child:wait()
            assert(
                role_res.text == (_G.KEEP_W9_ROLE.reference .. "-schema-ok"),
                mare.json.encode(role_res)
            )
            local role_tr = svc:get_transcript(role_child:subagent_id())

            local files = S:children()
            assert(#files == 2, "expected 2 child transcript files, got " .. tostring(#files))
            local live_path, role_path
            for _, f in ipairs(files) do
                if f.name:match("^001%-") then live_path = f.path end
                if f.name:match("^002%-") then role_path = f.path end
            end
            return mare.json.encode({
                live_path = live_path,
                role_path = role_path,
                transcript = tr,
                role_transcript = role_tr,
                ref_live = _G.KEEP_W9_LIVE.reference,
                ref_role = _G.KEEP_W9_ROLE.reference,
                ref_sess = _G.KEEP_W9_SESS.reference,
                ref_mention = _G.KEEP_W9_MENTION.reference,
            })
            "#,
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        let ref_live = out["ref_live"].as_str().unwrap();
        let ref_role = out["ref_role"].as_str().unwrap();
        let ref_sess = out["ref_sess"].as_str().unwrap();
        let ref_mention = out["ref_mention"].as_str().unwrap();
        let live_path = out["live_path"].as_str().unwrap();
        let role_path = out["role_path"].as_str().unwrap();

        // Check live child runtime history: `"role": "user"` and `"type": "text"` preserved in
        // `.jsonl`, `get_transcript`, and provider request while secret in text and freeform map is projected.
        let live_body = std::fs::read_to_string(live_path).unwrap();
        assert!(!live_body.contains("LIVE_SEED_SECRET_W9"));
        let live_lines: Vec<Value> = live_body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(live_lines[0]["type"], "session");
        let live_disk_msg = live_lines.iter().find(|e| e["type"] == "message").expect("live disk message");
        assert_eq!(live_disk_msg["message"]["role"], "user");
        assert_eq!(live_disk_msg["message"]["content"][0]["type"], "text");
        assert_eq!(live_disk_msg["message"]["content"][0]["text"], format!("check {ref_live} account"));

        let tr_msgs = out["transcript"]["messages"].as_array().expect("live transcript messages");
        let live0 = &tr_msgs[0];
        assert_eq!(live0["role"], "user", "live child history role must stay 'user': {live0}");
        assert_eq!(live0["content"][0]["type"], "text", "live child block type must stay 'text': {live0}");
        assert_eq!(live0["content"][0]["text"], format!("check {ref_live} account"), "{live0}");
        assert_eq!(live0["content"][1]["input"]["target"], ref_live, "{live0}");

        let reqs = model.requests();
        assert_eq!(reqs.len(), 2);
        let req_body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        let req_input = req_body["input"].as_array().unwrap();
        assert!(
            req_input.iter().any(|item| item["role"] == "user"
                && item["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|p| p["text"] == format!("check {ref_live} account")))),
            "seeded user message with preserved role/type must reach provider request: {req_body}"
        );
        let role_req_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
        let role_req_input = role_req_body["input"].as_array().unwrap();
        assert!(
            role_req_input.iter().any(|item| item["role"] == "user"
                && item["content"].as_array().is_some_and(|c| {
                    c.iter().any(|p| p["text"] == format!("check my {ref_role} in {ref_sess} with {ref_mention}"))
                        && c.iter().any(|p| {
                            p["text"].as_str().is_some_and(|t| t.contains(&format!("@src/{ref_mention}-doc.md")))
                        })
                })),
            "role/session/mention seeded user message and mention block must reach provider request: {role_req_body}"
        );

        // Check on-disk `.jsonl` and live transcript with `"role"`, `"session"`, and `"mention"` secrets registered:
        // schema keys/enums (`mention`, `reasoning`, `custom`) preserved, user text & nested freeform map projected.
        let role_tr_msgs = out["role_transcript"]["messages"].as_array().expect("role child live transcript");
        assert_eq!(role_tr_msgs[0]["role"], "user");
        assert_eq!(
            role_tr_msgs[0]["content"][1]["type"], "mention",
            "live mention type must stay 'mention': {role_tr_msgs:?}"
        );
        assert_eq!(
            role_tr_msgs[1]["content"][0]["type"], "reasoning",
            "live reasoning type must stay 'reasoning': {role_tr_msgs:?}"
        );
        assert_eq!(
            role_tr_msgs[1]["content"][1]["type"], "custom",
            "live custom type must stay 'custom': {role_tr_msgs:?}"
        );

        let disk_body = std::fs::read_to_string(role_path).unwrap();
        let lines: Vec<Value> = disk_body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["type"], "session", "header type must remain 'session': {}", lines[0]);
        let msg_entries: Vec<&Value> = lines.iter().filter(|e| e["type"] == "message").collect();
        let msg0 = msg_entries.first().expect("seeded user message on disk");
        assert_eq!(msg0["message"]["role"], "user", "message role must stay 'user': {msg0}");
        assert_eq!(msg0["message"]["content"][0]["type"], "text", "block type must stay 'text': {msg0}");
        assert_eq!(
            msg0["message"]["content"][0]["text"],
            format!("check my {ref_role} in {ref_sess} with {ref_mention}"),
            "message text must project 'role', 'session', and 'mention': {msg0}"
        );
        assert_eq!(msg0["message"]["content"][1]["type"], "mention", "mention block type must stay intact: {msg0}");
        assert_eq!(
            msg0["message"]["content"][1]["path"],
            format!("src/{ref_mention}-doc.md"),
            "mention path must project 'mention': {msg0}"
        );
        assert_eq!(msg0["message"]["content"][2]["type"], "tool_use", "tool_use type must stay intact: {msg0}");
        assert_eq!(msg0["message"]["content"][2]["name"], ref_role, "tool name must be projected: {msg0}");
        assert!(
            msg0["message"]["content"][2]["input"].get("role").is_none(),
            "freeform map key 'role' must be projected: {msg0}"
        );
        assert_eq!(msg0["message"]["content"][2]["input"][ref_role], "admin", "{msg0}");
        assert_eq!(msg0["message"]["content"][2]["input"][ref_sess], "s1", "{msg0}");
        let msg1 = msg_entries.get(1).expect("seeded assistant message on disk");
        assert_eq!(msg1["message"]["content"][0]["type"], "reasoning", "reasoning block type must stay intact: {msg1}");
        assert_eq!(msg1["message"]["content"][1]["type"], "custom", "custom block type must stay intact: {msg1}");
        assert_eq!(msg1["message"]["content"][1]["data"][ref_role], format!("meta-{ref_role}"), "{msg1}");

        // Live persistence on the parent host must preserve `mention`/`reasoning`/`custom` blocks
        // when `"role"`, `"session"`, and `"mention"` are registered, while still failing closed on
        // sensitive keys inside freeform user maps (`meta`, `input`, `arguments`, `data`).
        let live_persist_raw: String = eval(
            &h,
            r#"
            local agent_svc = C.cordis:get("agent")
            local ok_live = assert(agent_svc:append({
                role = "user",
                content = {
                    { type = "text", text = "live role in session mention" },
                    { type = "mention", path = "docs/mention.md", name = "mention" },
                    { type = "reasoning", text = "live reasoning role" },
                    { type = "custom", kind = "custom_live", data = { ok_key = "role" } },
                },
            }))
            local ok_bad, err_bad = pcall(function()
                return agent_svc:append({
                    role = "user",
                    content = {
                        { type = "custom", kind = "custom_bad", data = { role = "admin" } },
                    },
                })
            end)
            local msgs = agent_svc:messages()
            return mare.json.encode({
                ok_live = ok_live,
                ok_bad = ok_bad,
                err_bad = tostring(err_bad),
                last = msgs[#msgs],
            })
            "#,
        )
        .await;
        let live_persist: Value = serde_json::from_str(&live_persist_raw).unwrap();
        assert_eq!(live_persist["ok_live"], true, "{live_persist}");
        assert_eq!(live_persist["ok_bad"], false, "sensitive key in freeform map must fail closed: {live_persist}");
        assert!(
            live_persist["err_bad"]
                .as_str()
                .is_some_and(|s| s.contains("PROJECTION_INVALID: sensitive or reserved table key")),
            "expected PROJECTION_INVALID on sensitive freeform key: {live_persist}"
        );
        let last_msg = &live_persist["last"];
        assert_eq!(last_msg["role"], "user");
        assert_eq!(last_msg["content"][0]["type"], "text");
        assert_eq!(last_msg["content"][0]["text"], format!("live {ref_role} in {ref_sess} {ref_mention}"));
        assert_eq!(last_msg["content"][1]["type"], "mention");
        assert_eq!(last_msg["content"][1]["path"], format!("docs/{ref_mention}.md"));
        assert_eq!(last_msg["content"][2]["type"], "reasoning");
        assert_eq!(last_msg["content"][3]["type"], "custom");
        assert_eq!(last_msg["content"][3]["data"]["ok_key"], ref_role);

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Regression: secrets in `cwd` and `source_effort` are projected in child `.jsonl`, and two
/// sibling children with the same secret-bearing `run_id` share one secret-free directory and are
/// both returned by `session:children(projected_run_id)` and `session:children()`.
#[tokio::test]
async fn child_transcript_projects_cwd_and_fork_metadata_and_shares_sibling_run_dir() {
    local(async {
        let mut env = TestEnv::new().await;
        let sec_cwd = "CWD_SECRET_W9";
        let sec_run = "RUN_SIB_SECRET_W9";
        let secret_dir = env.work.path().join(sec_cwd);
        std::fs::create_dir_all(&secret_dir).unwrap();
        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                Step::Reply(vec![Part::Text("parent-seed-reply".into())]),
                Step::Reply(vec![Part::Text("sib1-done".into())]),
                Step::Reply(vec![Part::Text("sib2-done".into())]),
            ],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut b =
            env.host().builtins(SUBAGENT_BUILTINS).config(model.host_config()).args(json!({ "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        // Set parent live effort, run one parent turn for fork seed, then register secrets.
        exec(
            &h,
            r#"
            local llm = C.cordis:get("llm")
            llm:set_effort("high", { target = "session", save = false })
            "#,
        )
        .await;
        let seed_turn = h.prompt("seed parent turn", json!({})).await.unwrap();
        assert_eq!(seed_turn["text"], "parent-seed-reply", "{seed_turn}");

        let raw: String = eval(
            &h,
            &format!(
                r#"
                assert(S:prepare_children(), "parent session must save before starting children")
                _G.KEEP_W9_CWD = assert(mare.projection.register({sec_cwd:?}))
                _G.KEEP_W9_EFFORT = assert(mare.projection.register("high"))
                _G.KEEP_W9_RUN = assert(mare.projection.register({sec_run:?}))

                local c1 = mare.subagent.start({{
                    prompt = "fork sibling 1",
                    cwd = {secret_cwd:?},
                    fork = "all",
                    run_id = {sec_run:?},
                    seq = 1,
                }})
                local r1 = c1:wait()
                assert(r1.text == "sib1-done", mare.json.encode(r1))

                local c2 = mare.subagent.start({{
                    prompt = "fork sibling 2",
                    cwd = {secret_cwd:?},
                    fork = "all",
                    run_id = {sec_run:?},
                    seq = 2,
                }})
                local r2 = c2:wait()
                assert(r2.text == "sib2-done", mare.json.encode(r2))

                local all_children = S:children()
                local filtered_children = S:children(_G.KEEP_W9_RUN.reference)
                assert(#all_children == 2, "expected 2 unfiltered children, got " .. tostring(#all_children))
                assert(#filtered_children == 2, "expected 2 filtered children, got " .. tostring(#filtered_children))
                return mare.json.encode({{
                    all = all_children,
                    filtered = filtered_children,
                    ref_cwd = _G.KEEP_W9_CWD.reference,
                    ref_effort = _G.KEEP_W9_EFFORT.reference,
                    ref_run = _G.KEEP_W9_RUN.reference,
                }})
                "#,
                secret_cwd = secret_dir.to_string_lossy(),
            ),
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        let ref_cwd = out["ref_cwd"].as_str().unwrap();
        let ref_effort = out["ref_effort"].as_str().unwrap();
        let ref_run = out["ref_run"].as_str().unwrap();

        let all = out["all"].as_array().unwrap();
        let filtered = out["filtered"].as_array().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(filtered.len(), 2);
        for item in all.iter().chain(filtered.iter()) {
            assert_eq!(item["run_id"], ref_run, "child listing must report public projected run_id: {item}");
        }
        let p0 = std::path::Path::new(all[0]["path"].as_str().unwrap());
        let p1 = std::path::Path::new(all[1]["path"].as_str().unwrap());
        assert_eq!(p0.parent(), p1.parent(), "siblings must share one secret-free directory: {p0:?} vs {p1:?}");
        assert!(!p0.to_string_lossy().contains(sec_run), "path leaked raw run_id: {p0:?}");

        let disk_body = std::fs::read_to_string(p0).unwrap();
        assert!(!disk_body.contains(sec_cwd), "child .jsonl leaked raw cwd:\n{disk_body}");
        assert!(!disk_body.contains("\"high\""), "child .jsonl leaked raw source_effort:\n{disk_body}");

        let lines: Vec<Value> = disk_body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(lines[0]["cwd"].as_str().is_some_and(|s| s.contains(ref_cwd)), "projected cwd missing: {}", lines[0]);
        let model_rec = lines.iter().find(|e| e["type"] == "model").expect("fork model record");
        assert_eq!(model_rec["effort"], ref_effort, "source_effort not projected: {model_rec}");

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Regression: `session:children(run_id)` matches strictly against the header's `run_id`
/// (falling back to directory name only when the header lacks one), so a literal `run-<hex>`
/// run never collides with a projected secret run stored under `agents/run-<hex>/`.
#[tokio::test]
async fn children_filter_matches_header_run_id_without_directory_collision() {
    local(async {
        let mut env = TestEnv::new().await;
        let sec_run = "RUN_DIR_COLLIDE_SECRET_W10";
        let model = ScriptedModel::start(
            Wire::Responses,
            vec![
                Step::Reply(vec![Part::Text("secret-run-done".into())]),
                Step::Reply(vec![Part::Text("literal-run-done".into())]),
            ],
        )
        .await;
        env.set_var("OPENAI_API_KEY", "test-openai");

        let mut b =
            env.host().builtins(SUBAGENT_BUILTINS).config(model.host_config()).args(json!({ "trust": "trusted" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            &format!(
                r#"
                assert(S:prepare_children(), "parent session must save before starting children")
                _G.KEEP_W10_RUN = assert(mare.projection.register({sec_run:?}))

                local c_secret = mare.subagent.start({{
                    prompt = "secret run child",
                    cwd = mare.cwd,
                    run_id = {sec_run:?},
                    seq = 1,
                }})
                local r_secret = c_secret:wait()
                assert(r_secret.text == "secret-run-done", mare.json.encode(r_secret))

                local by_proj_before = S:children(_G.KEEP_W10_RUN.reference)
                assert(#by_proj_before == 1, "expected 1 projected child before literal spawn")
                local hex_dir = by_proj_before[1].path:match("[/\\]agents[/\\](run%-[^/\\]+)[/\\]")
                assert(hex_dir and hex_dir:match("^run%-"), "expected run-<hex> directory: " .. tostring(by_proj_before[1].path))

                local c_literal = mare.subagent.start({{
                    prompt = "literal run child",
                    cwd = mare.cwd,
                    run_id = hex_dir,
                    seq = 2,
                }})
                local r_literal = c_literal:wait()
                assert(r_literal.text == "literal-run-done", mare.json.encode(r_literal))

                local by_literal = S:children(hex_dir)
                local by_projected = S:children(_G.KEEP_W10_RUN.reference)
                return mare.json.encode({{
                    hex_dir = hex_dir,
                    ref_run = _G.KEEP_W10_RUN.reference,
                    secret_path = by_proj_before[1].path,
                    by_literal = by_literal,
                    by_projected = by_projected,
                }})
                "#
            ),
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        let hex_dir = out["hex_dir"].as_str().unwrap();
        let ref_run = out["ref_run"].as_str().unwrap();
        let secret_path = out["secret_path"].as_str().unwrap();
        let by_literal = out["by_literal"].as_array().unwrap();
        let by_projected = out["by_projected"].as_array().unwrap();

        assert_eq!(by_literal.len(), 1, "S:children({hex_dir}) must return ONLY the literal child: {by_literal:?}");
        assert_eq!(by_literal[0]["run_id"], hex_dir);
        assert_ne!(by_literal[0]["path"], secret_path);

        assert_eq!(
            by_projected.len(),
            1,
            "S:children({ref_run}) must return ONLY the projected child: {by_projected:?}"
        );
        assert_eq!(by_projected[0]["run_id"], ref_run);
        assert_eq!(by_projected[0]["path"], secret_path);

        model.finish();
        h.shutdown().await;
    })
    .await;
}

/// Regression: public `session:child` hashes secret-bearing `run_id` and `label` in filesystem
/// paths, projects header `run_id`/`label`, preserves `session.already_exists` on duplicate calls,
/// rejects secret/reserved `entry_id` before appending, and indexes only by projected `run_id`.
#[tokio::test]
async fn session_child_projects_secrets_from_paths_headers_and_rejects_secret_entry_ids() {
    local(async {
        let env = TestEnv::new().await;
        let sec_run = "CHILDPATHSECRET42";
        let sec_label = "CHILDLABELSECRET99";

        let h = env.host().builtins(SUBAGENT_BUILTINS).build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            &format!(
                r#"
                _G.KEEP_CHILD_RUN = assert(mare.projection.register({sec_run:?}))
                _G.KEEP_CHILD_LABEL = assert(mare.projection.register({sec_label:?}))

                local handle = assert(S:child({{
                    run_id = {sec_run:?},
                    seq = 1,
                    label = {sec_label:?},
                }}))

                local ok_eid_secret, err_eid_secret = pcall(handle.append, {{
                    entry_id = {sec_run:?},
                    type = "message",
                    message = {{ role = "assistant", content = "never-written-secret-eid" }},
                }})

                local ok_eid_ref, err_eid_ref = pcall(handle.append, {{
                    entry_id = _G.KEEP_CHILD_RUN.reference,
                    type = "message",
                    message = {{ role = "assistant", content = "never-written-ref-eid" }},
                }})

                handle.append({{
                    type = "message",
                    message = {{ role = "assistant", content = "safe-child-msg" }},
                }})
                handle.close()

                local ok_dup, err_dup = pcall(S.child, S, {{
                    run_id = {sec_run:?},
                    seq = 1,
                    label = {sec_label:?},
                }})

                local by_projected = S:children(_G.KEEP_CHILD_RUN.reference)
                local by_secret = S:children({sec_run:?})
                local all_children = S:children()

                return mare.json.encode({{
                    path = handle.path,
                    child_dir = S:info().children_dir,
                    ref_run = _G.KEEP_CHILD_RUN.reference,
                    ref_label = _G.KEEP_CHILD_LABEL.reference,
                    ok_dup = ok_dup,
                    dup_code = type(err_dup) == "table" and err_dup.code or nil,
                    err_dup = tostring(err_dup),
                    ok_eid_secret = ok_eid_secret,
                    err_eid_secret = tostring(err_eid_secret),
                    ok_eid_ref = ok_eid_ref,
                    err_eid_ref = tostring(err_eid_ref),
                    by_projected = by_projected,
                    by_secret = by_secret,
                    all_children = all_children,
                }})
                "#
            ),
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        let path = out["path"].as_str().unwrap();
        let child_dir = out["child_dir"].as_str().unwrap();
        let ref_run = out["ref_run"].as_str().unwrap();
        let ref_label = out["ref_label"].as_str().unwrap();

        assert!(!path.contains(sec_run), "handle.path leaked raw run_id secret: {path}");
        assert!(!path.contains(sec_label), "handle.path leaked raw label secret: {path}");
        let norm_path = path.replace('\\', "/");
        assert!(norm_path.contains("/agents/run-"), "expected deterministic run-<hex> dir in handle.path: {path}");
        assert!(norm_path.contains("/001-lbl-"), "expected deterministic lbl-<hex> filename in handle.path: {path}");

        // Walk `<child_dir>/agents/` recursively and ensure no path/dir/file name leaks either secret.
        let agents_root = std::path::Path::new(child_dir).join("agents");
        let mut stack = vec![agents_root];
        let mut visited_jsonl = 0usize;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let entry_path = entry.path();
                let s = entry_path.to_string_lossy();
                assert!(!s.contains(sec_run), "agents tree leaked raw run_id secret: {s}");
                assert!(!s.contains(sec_label), "agents tree leaked raw label secret: {s}");
                if entry.file_type().unwrap().is_dir() {
                    stack.push(entry_path);
                } else if entry_path.extension().is_some_and(|ext| ext == "jsonl") {
                    visited_jsonl += 1;
                }
            }
        }
        assert_eq!(visited_jsonl, 1, "expected exactly 1 .jsonl file under agents tree");

        assert_eq!(out["ok_dup"], false, "duplicate session:child must fail: {out}");
        assert_eq!(out["dup_code"], "session.already_exists", "{out}");
        let err_dup = out["err_dup"].as_str().unwrap();
        assert!(!err_dup.contains(sec_run) && !err_dup.contains(sec_label), "duplicate error leaked secret: {err_dup}");

        assert_eq!(out["ok_eid_secret"], false, "secret entry_id must be rejected: {out}");
        assert!(
            out["err_eid_secret"].as_str().is_some_and(|s| s.contains("PROJECTION_INVALID")),
            "expected PROJECTION_INVALID on secret entry_id: {out}"
        );
        assert_eq!(out["ok_eid_ref"], false, "reserved reference entry_id must be rejected: {out}");
        assert!(
            out["err_eid_ref"].as_str().is_some_and(|s| s.contains("PROJECTION_INVALID")),
            "expected PROJECTION_INVALID on reserved reference entry_id: {out}"
        );

        let disk_body = std::fs::read_to_string(path).unwrap();
        assert!(!disk_body.contains(sec_run), "disk transcript leaked raw run_id:\n{disk_body}");
        assert!(!disk_body.contains(sec_label), "disk transcript leaked raw label:\n{disk_body}");
        assert!(
            !disk_body.contains("never-written-secret-eid") && !disk_body.contains("never-written-ref-eid"),
            "rejected entry_id append must not write to disk:\n{disk_body}"
        );
        assert!(disk_body.contains("safe-child-msg"), "valid append should succeed:\n{disk_body}");

        let header: Value = serde_json::from_str(disk_body.lines().next().unwrap()).unwrap();
        assert_eq!(header["type"], "session");
        assert_eq!(header["run_id"], ref_run, "header run_id must be projected: {header}");
        assert_eq!(header["label"], ref_label, "header label must be projected: {header}");

        let by_projected = out["by_projected"].as_array().unwrap();
        assert_eq!(by_projected.len(), 1, "S:children(projected_run) must find the child: {by_projected:?}");
        assert_eq!(by_projected[0]["path"], path);
        assert_eq!(by_projected[0]["run_id"], ref_run);

        let by_secret = out["by_secret"].as_array().unwrap();
        assert!(by_secret.is_empty(), "S:children(raw_secret) must return empty: {by_secret:?}");

        let all_children = out["all_children"].as_array().unwrap();
        assert_eq!(all_children.len(), 1, "{all_children:?}");
        assert_eq!(all_children[0]["path"], path);
        assert_eq!(all_children[0]["run_id"], ref_run);

        h.shutdown().await;
    })
    .await;
}

/// Regression: `session:children` skips empty/corrupt/invalid-header files instead of falling
/// back to the directory name, while still falling back to the directory name for valid legacy
/// v3 headers that omit `run_id`.
#[tokio::test]
async fn session_children_skips_empty_and_corrupt_files_and_keeps_legacy_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).build().await;
        expose(&h);

        let info_raw: String = eval(
            &h,
            r#"
            S:create()
            assert(S:prepare_children(), "parent session must save before inspecting children")
            local info = S:info()
            return mare.json.encode({ children_dir = info.children_dir, session_id = info.session_id })
            "#,
        )
        .await;
        let info: Value = serde_json::from_str(&info_raw).unwrap();
        let child_dir = info["children_dir"].as_str().unwrap();
        let parent_sid = info["session_id"].as_str().unwrap();

        let agents_dir = std::path::Path::new(child_dir).join("agents");
        let deadbeef_dir = agents_dir.join("run-deadbeef");
        std::fs::create_dir_all(&deadbeef_dir).unwrap();
        std::fs::write(deadbeef_dir.join("001-empty.jsonl"), "").unwrap();
        std::fs::write(deadbeef_dir.join("002-corrupt.jsonl"), "{not-valid-json\n").unwrap();
        std::fs::write(deadbeef_dir.join("003-invalid-header.jsonl"), "{\"type\":\"message\",\"version\":3}\n")
            .unwrap();

        let legacy_dir = agents_dir.join("legacy-run");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_path = legacy_dir.join("001-legacy.jsonl");
        let legacy_header = json!({
            "type": "session",
            "version": 3,
            "session_id": "legacy-child-1",
            "cwd": env.cwd.to_string_lossy(),
            "created_at_ms": 1000,
            "parent_session_id": parent_sid,
        });
        std::fs::write(&legacy_path, format!("{legacy_header}\n")).unwrap();

        let raw: String = eval(
            &h,
            r#"
            return mare.json.encode({
                by_deadbeef = S:children("run-deadbeef"),
                by_legacy = S:children("legacy-run"),
                all = S:children(),
            })
            "#,
        )
        .await;
        let out: Value = serde_json::from_str(&raw).unwrap();

        let by_deadbeef = out["by_deadbeef"].as_array().unwrap();
        assert!(
            by_deadbeef.is_empty(),
            "empty and corrupt files must never fall back to directory name: {by_deadbeef:?}"
        );

        let by_legacy = out["by_legacy"].as_array().unwrap();
        assert_eq!(by_legacy.len(), 1, "valid legacy header without run_id must fall back to dir name: {by_legacy:?}");
        assert_eq!(by_legacy[0]["run_id"], "legacy-run");
        assert_eq!(by_legacy[0]["name"], "001-legacy.jsonl");
        assert_eq!(std::path::Path::new(by_legacy[0]["path"].as_str().unwrap()), legacy_path.as_path());

        let all = out["all"].as_array().unwrap();
        assert_eq!(all.len(), 1, "unfiltered S:children() must skip empty/corrupt files and return legacy: {all:?}");
        assert_eq!(all[0]["run_id"], "legacy-run");
        assert_eq!(all[0]["name"], "001-legacy.jsonl");

        h.shutdown().await;
    })
    .await;
}

/// Regression: `session:child` checks assembled basenames/run+basename paths against the projection
/// registry so composite literals like `"301-example"` and `"302-lbl-"` cannot leak, and
/// canonicalizes equivalent sequence numbers (`1` vs `1.0`) so duplicates collide deterministically.
#[tokio::test]
async fn session_child_protects_assembled_basename_and_canonicalizes_seq_for_duplicates() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            r#"
            _G.KEEP_BASENAME = assert(mare.projection.register("301-example"))
            local h1 = assert(S:child({ run_id = "r1", seq = 301, label = "example" }))
            h1.close()

            _G.KEEP_EX2 = assert(mare.projection.register("302-example"))
            _G.KEEP_LBL_PREFIX = assert(mare.projection.register("302-lbl-"))
            local h2 = assert(S:child({ run_id = "r1", seq = 302, label = "example" }))
            h2.close()

            _G.KEEP_SLASH_SEQ = assert(mare.projection.register("r_slash/303-"))
            local h3 = assert(S:child({ run_id = "r_slash", seq = 303, label = "safe" }))
            h3.close()

            _G.KEEP_SEQ_RUN = assert(mare.projection.register("SEQSECRETRUN"))
            _G.KEEP_SEQ_LBL = assert(mare.projection.register("SEQSECRETLABEL"))
            local h_int = assert(S:child({ run_id = "SEQSECRETRUN", seq = 1, label = "SEQSECRETLABEL" }))
            h_int.close()
            local ok_float, err_float = pcall(S.child, S, {
                run_id = "SEQSECRETRUN",
                seq = 1.0,
                label = "SEQSECRETLABEL",
            })

            return mare.json.encode({
                p1 = h1.path,
                p2 = h2.path,
                p3 = h3.path,
                p_int = h_int.path,
                ok_float = ok_float,
                float_code = type(err_float) == "table" and err_float.code or nil,
                err_float = tostring(err_float),
                seq_children = S:children(_G.KEEP_SEQ_RUN.reference),
            })
            "#,
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        let p1 = out["p1"].as_str().unwrap();
        let p2 = out["p2"].as_str().unwrap();
        let p3 = out["p3"].as_str().unwrap();
        assert!(!p1.contains("301-example"), "assembled basename leaked registered 301-example: {p1}");
        assert!(!p2.contains("302-example") && !p2.contains("302-lbl-"), "fallback basename leaked: {p2}");
        let p2_name = std::path::Path::new(p2).file_name().and_then(|n| n.to_str()).unwrap_or_default();
        assert!(p2_name.starts_with("c-"), "expected c-<hash>.jsonl fallback when 302-lbl- is registered: {p2}");
        assert!(
            !p3.replace('\\', "/").contains("r_slash/303-"),
            "composite dir_run/basename leaked registered literal: {p3}"
        );

        assert_eq!(out["ok_float"], false, "seq=1.0 must collide with seq=1: {out}");
        assert_eq!(out["float_code"], "session.already_exists", "{out}");
        let seq_children = out["seq_children"].as_array().unwrap();
        assert_eq!(seq_children.len(), 1, "expected exactly 1 child for canonicalized seq=1/1.0: {seq_children:?}");

        h.shutdown().await;
    })
    .await;
}

/// Regression: `session:children` skips valid v3 headers with malformed present `run_id`
/// (`42`, `false`, `""`, `null`) while returning legacy v3 headers where `run_id` is absent (`nil`).
#[tokio::test]
async fn session_children_skips_malformed_present_run_id_and_keeps_absent_legacy_fallback() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).build().await;
        expose(&h);

        let info_raw: String = eval(
            &h,
            r#"
            S:create()
            assert(S:prepare_children())
            local info = S:info()
            return mare.json.encode({ children_dir = info.children_dir, session_id = info.session_id })
            "#,
        )
        .await;
        let info: Value = serde_json::from_str(&info_raw).unwrap();
        let child_dir = info["children_dir"].as_str().unwrap();
        let parent_sid = info["session_id"].as_str().unwrap();

        let agents_dir = std::path::Path::new(child_dir).join("agents");
        let malformed_dir = agents_dir.join("bad-run-dir");
        std::fs::create_dir_all(&malformed_dir).unwrap();
        for (name, bad_run_id) in [
            ("001-num.jsonl", json!(42)),
            ("002-bool.jsonl", json!(false)),
            ("003-empty.jsonl", json!("")),
            ("004-null.jsonl", Value::Null),
            ("005-obj.jsonl", json!({ "nested": 1 })),
        ] {
            let hdr = json!({
                "type": "session",
                "version": 3,
                "session_id": format!("bad-{name}"),
                "cwd": env.cwd.to_string_lossy(),
                "created_at_ms": 1000,
                "parent_session_id": parent_sid,
                "run_id": bad_run_id,
            });
            std::fs::write(malformed_dir.join(name), format!("{hdr}\n")).unwrap();
        }

        let legacy_dir = agents_dir.join("legacy-absent-run");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_path = legacy_dir.join("001-legacy.jsonl");
        let legacy_header = json!({
            "type": "session",
            "version": 3,
            "session_id": "legacy-absent-1",
            "cwd": env.cwd.to_string_lossy(),
            "created_at_ms": 1000,
            "parent_session_id": parent_sid,
        });
        std::fs::write(&legacy_path, format!("{legacy_header}\n")).unwrap();

        let raw: String = eval(
            &h,
            r#"
            local by_bad = S:children("bad-run-dir")
            local by_legacy = S:children("legacy-absent-run")
            local all = S:children()

            -- Also exercise Lua's direct header-table guard against non-string / mare.json.null values.
            local orig_read_header = mare.store.read_header
            local stub_cases = {
                ["001-num.jsonl"] = { type = "session", version = 3, run_id = 42 },
                ["002-bool.jsonl"] = { type = "session", version = 3, run_id = false },
                ["003-empty.jsonl"] = { type = "session", version = 3, run_id = "" },
                ["004-null.jsonl"] = { type = "session", version = 3, run_id = mare.json.null },
                ["005-obj.jsonl"] = { type = "session", version = 3, run_id = {} },
            }
            mare.store.read_header = function(p)
                local fname = p:match("([^/\\]+)$")
                if p:gsub("\\", "/"):find("/bad%-run%-dir/", 1, false) and stub_cases[fname] then
                    return stub_cases[fname]
                end
                return orig_read_header(p)
            end
            local stub_bad = S:children("bad-run-dir")
            local stub_all = S:children()
            mare.store.read_header = orig_read_header

            return mare.json.encode({
                by_bad = by_bad,
                by_legacy = by_legacy,
                all = all,
                stub_bad = stub_bad,
                stub_all = stub_all,
            })
            "#,
        )
        .await;
        let out: Value = serde_json::from_str(&raw).unwrap();

        assert!(out["by_bad"].as_array().unwrap().is_empty(), "malformed run_id must be skipped: {out}");
        assert!(out["stub_bad"].as_array().unwrap().is_empty(), "Lua stub malformed run_id must be skipped: {out}");
        for key in ["by_legacy", "all", "stub_all"] {
            let rows = out[key].as_array().unwrap();
            assert_eq!(rows.len(), 1, "{key} must return only the absent-run_id legacy child: {rows:?}");
            assert_eq!(rows[0]["run_id"], "legacy-absent-run");
            assert_eq!(rows[0]["name"], "001-legacy.jsonl");
        }

        h.shutdown().await;
    })
    .await;
}

/// Regression: `session:child` with an oversized (>8 MiB) `meta` header fails cleanly before
/// acknowledging and leaves NO orphan transcript, lock, or commit files on disk.
#[tokio::test]
async fn session_child_oversized_meta_fails_without_orphan_files() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            r#"
            local ok, err = pcall(S.child, S, {
                run_id = "r_big",
                seq = 1,
                label = "oversized",
                meta = { blob = string.rep("x", 8 * 1024 * 1024) },
            })
            local info = S:info()
            local sep = mare.fs.sep
            local agents_root = info.children_dir .. sep .. "agents"
            local agents_entries = mare.json.array()
            for _, e in ipairs(mare.fs.list(agents_root) or {}) do
                agents_entries[#agents_entries + 1] = e.name
            end
            local run_entries = mare.json.array()
            for _, e in ipairs(mare.fs.list(agents_root .. sep .. "r_big") or {}) do
                run_entries[#run_entries + 1] = e.name
            end
            local children_after_fail = S:children()

            -- Retrying the same (run_id, seq, label) with valid small metadata must succeed cleanly.
            local ok_retry, retry_handle = pcall(S.child, S, {
                run_id = "r_big",
                seq = 1,
                label = "oversized",
                meta = { ok = true },
            })
            if ok_retry and retry_handle then
                retry_handle.close()
            end

            return mare.json.encode({
                ok = ok,
                err = tostring(err),
                children_dir = info.children_dir,
                agents_entries = agents_entries,
                run_entries = run_entries,
                children_after_fail = children_after_fail,
                ok_retry = ok_retry,
                retry_path = ok_retry and retry_handle.path or nil,
            })
            "#,
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(out["ok"], false, "8 MiB meta child header must be rejected: {out}");
        let err = out["err"].as_str().unwrap();
        assert!(err.contains("8388608") || err.contains("session.invalid_record"), "unexpected error: {err}");
        assert!(
            out["agents_entries"].as_array().unwrap().is_empty(),
            "failed child must leave zero orphan directories or files under agents/: {out}"
        );
        assert!(
            out["run_entries"].as_array().unwrap().is_empty(),
            "failed child must leave zero orphan transcript/lock/commit files under agents/r_big/: {out}"
        );
        assert!(
            out["children_after_fail"].as_array().unwrap().is_empty(),
            "failed child must not appear in S:children(): {out}"
        );
        assert_eq!(out["ok_retry"], true, "no orphan lock/file should block retry after failure: {out}");

        // Confirm only the retried valid child exists (no leftover files from the failed attempt).
        let child_dir = out["children_dir"].as_str().unwrap();
        let agents_dir = std::path::Path::new(child_dir).join("agents").join("r_big");
        let files: Vec<String> = std::fs::read_dir(&agents_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(files.contains(&"001-oversized.jsonl".to_string()), "{files:?}");

        h.shutdown().await;
    })
    .await;
}

/// Regression: `session:child` validates the complete `agents/<dir_run>/<basename>` relative path
/// against the projection registry, hashing `dir_run` when a registered literal spans `agents/` +
/// run name and failing closed with `PROJECTION_INVALID` before opening/creating files when the
/// complete relative path still overlaps after all fallbacks.
#[tokio::test]
async fn session_child_validates_complete_agents_relative_path_and_fails_closed() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            r#"
            -- 1. Registered literal spanning "agents/" + run_id forces dir_run hashing.
            _G.KEEP_AGENTS_RUN = assert(mare.projection.register("agents/rel_span_run"))
            local ok1, h1 = pcall(S.child, S, { run_id = "rel_span_run", seq = 1, label = "worker" })
            local p1 = ok1 and h1.path or nil
            if ok1 and h1 then
                h1.close()
            end

            -- 2. Registering agents/r_triple + agents/run- + agents/r- exhausts dir_run fallbacks
            --    and must still fail closed on the complete relative path check before open_fn.
            _G.KEEP_TRIPLE_1 = assert(mare.projection.register("agents/r_triple"))
            _G.KEEP_TRIPLE_RUN = assert(mare.projection.register("agents/run-"))
            _G.KEEP_TRIPLE_R = assert(mare.projection.register("agents/r-"))
            local ok_triple, err_triple = pcall(S.child, S, { run_id = "r_triple", seq = 2, label = "worker" })

            -- 3. Registering "agents/" causes every fallback under agents/<dir>/<file> to still
            --    overlap, so session:child must fail closed with PROJECTION_INVALID before open_fn.
            _G.KEEP_AGENTS_PREFIX = assert(mare.projection.register("agents/"))
            local ok2, err2 = pcall(S.child, S, { run_id = "blocked_run", seq = 3, label = "worker" })
            local info = S:info()
            local sep = mare.fs.sep
            local agents_root = info.children_dir .. sep .. "agents"
            local blocked_entries = mare.json.array()
            for _, e in ipairs(mare.fs.list(agents_root .. sep .. "blocked_run") or {}) do
                blocked_entries[#blocked_entries + 1] = e.name
            end
            local agents_entries = mare.json.array()
            for _, e in ipairs(mare.fs.list(agents_root) or {}) do
                agents_entries[#agents_entries + 1] = e.name
            end

            return mare.json.encode({
                ok1 = ok1,
                p1 = p1,
                ok_triple = ok_triple,
                err_triple = tostring(err_triple),
                ok2 = ok2,
                err2 = tostring(err2),
                blocked_entries = blocked_entries,
                agents_entries = agents_entries,
            })
            "#,
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(out["ok1"], true, "spanning agents/<run> literal should hash dir_run cleanly: {out}");
        let p1 = out["p1"].as_str().unwrap();
        assert!(
            !p1.replace('\\', "/").contains("agents/rel_span_run"),
            "path leaked registered agents/rel_span_run literal: {p1}"
        );
        assert!(p1.replace('\\', "/").contains("/agents/run-"), "expected run-<hex> fallback in path: {p1}");

        assert_eq!(out["ok_triple"], false, "exhausted dir_run fallbacks must fail closed: {out}");
        let err_triple = out["err_triple"].as_str().unwrap();
        assert!(
            err_triple.contains("PROJECTION_INVALID"),
            "expected PROJECTION_INVALID error after exhausting dir_run fallbacks: {err_triple}"
        );

        assert_eq!(out["ok2"], false, "unresolvable agents/ overlap must fail closed: {out}");
        let err2 = out["err2"].as_str().unwrap();
        assert!(
            err2.contains("PROJECTION_INVALID"),
            "expected PROJECTION_INVALID error on unresolvable relative path overlap: {err2}"
        );
        assert!(
            out["blocked_entries"].as_array().unwrap().is_empty(),
            "fail-closed path overlap must not create files under agents/blocked_run: {out}"
        );
        // Only the first valid child's run-* directory should exist under agents/.
        let agents_entries = out["agents_entries"].as_array().unwrap();
        assert_eq!(agents_entries.len(), 1, "fail-closed child must leave no extra directory: {agents_entries:?}");

        h.shutdown().await;
    })
    .await;
}

/// Regression: if `discard({ remove_if_empty = true })` returns `false` because the child path on
/// disk was replaced by another file, `session:child` stops cleanup immediately and does not call
/// `mare.store.delete` or remove the run directory.
#[tokio::test]
async fn session_child_stops_cleanup_when_discard_detects_replacement() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            r#"
            local orig_open = mare.store.open
            local orig_open_async = mare.store.open_async
            local orig_delete = mare.store.delete
            local captured_path
            local delete_called = false

            local function wrap_open(fn)
                return function(path, opts)
                    local file = fn(path, opts)
                    if type(opts) == "table" and opts.create_new and type(path) == "string" and path:gsub("\\", "/"):find("/agents/r_replaced/", 1, true) then
                        captured_path = path
                        assert(os.remove(path))
                        local f = assert(io.open(path, "wb"))
                        f:write('{"type":"session","version":3,"session_id":"foreign-replacement"}\n')
                        f:close()
                    end
                    return file
                end
            end

            mare.store.open = wrap_open(orig_open)
            mare.store.open_async = wrap_open(orig_open_async)
            mare.store.delete = function(path)
                if path == captured_path then
                    delete_called = true
                end
                return orig_delete(path)
            end

            local ok, err = pcall(S.child, S, {
                run_id = "r_replaced",
                seq = 1,
                label = "replaced",
            })

            mare.store.open = orig_open
            mare.store.open_async = orig_open_async
            mare.store.delete = orig_delete

            return mare.json.encode({
                ok = ok,
                err = tostring(err),
                path = captured_path,
                delete_called = delete_called,
            })
            "#,
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(out["ok"], false, "replaced child file must fail creation: {out}");
        assert!(out["err"].as_str().is_some_and(|e| e.contains("identity changed")), "unexpected error: {out}");
        assert_eq!(out["delete_called"], false, "must NOT fall back to mare.store.delete on replacement: {out}");

        let path = std::path::Path::new(out["path"].as_str().unwrap());
        assert!(path.exists(), "replacement file must remain on disk");
        assert!(path.parent().unwrap().exists(), "run directory must not be removed");
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "{\"type\":\"session\",\"version\":3,\"session_id\":\"foreign-replacement\"}\n"
        );

        h.shutdown().await;
    })
    .await;
}

/// Regression: native `subagent:start` validates the complete `agents/<dir_run>/<basename>`
/// relative path, hashing `dir_run` when a registered literal spans `agents/` + `run_id`, and
/// failing closed before creating files when all relative-path fallbacks overlap registered values.
#[tokio::test]
async fn native_subagent_validates_complete_agents_relative_path() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().builtins(SUBAGENT_BUILTINS).faux(json!([{ "text": "native-span-ok" }])).build().await;
        expose(&h);

        let raw: String = eval(
            &h,
            r#"
            _G.KEEP_NATIVE_SPAN = assert(mare.projection.register("agents/native_span_run"))
            local c1 = mare.subagent.start({
                prompt = "hello native span",
                cwd = mare.cwd,
                run_id = "native_span_run",
                seq = 1,
                name = "native-span",
            })
            local r1 = c1:wait()
            local children = S:children("native_span_run")

            _G.KEEP_NATIVE_TRIPLE_1 = assert(mare.projection.register("agents/native_triple"))
            _G.KEEP_NATIVE_TRIPLE_RUN = assert(mare.projection.register("agents/run-"))
            _G.KEEP_NATIVE_TRIPLE_R = assert(mare.projection.register("agents/r-"))
            local ok_triple, err_triple = pcall(mare.subagent.start, {
                prompt = "blocked",
                cwd = mare.cwd,
                run_id = "native_triple",
                seq = 2,
                name = "blocked-native",
            })

            local info = S:info()
            local blocked_entries = mare.json.array()
            local sep = mare.fs.sep
            for _, e in ipairs(mare.fs.list(info.children_dir .. sep .. "agents" .. sep .. "native_triple") or {}) do
                blocked_entries[#blocked_entries + 1] = e.name
            end
            return mare.json.encode({
                text = r1.text,
                child_path = children[1] and children[1].path or nil,
                ok_triple = ok_triple,
                err_triple = tostring(err_triple),
                blocked_entries = blocked_entries,
            })
            "#,
        )
        .await;

        let out: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(out["text"], "native-span-ok", "{out}");
        let child_path = out["child_path"].as_str().expect("expected child transcript path");
        assert!(
            !child_path.replace('\\', "/").contains("agents/native_span_run"),
            "native child transcript leaked spanning agents/<run> secret: {child_path}"
        );
        assert!(
            child_path.replace('\\', "/").contains("/agents/run-"),
            "expected hashed run-<hex16> fallback: {child_path}"
        );
        assert_eq!(out["ok_triple"], false, "exhausted relative path fallbacks must fail closed: {out}");
        assert!(
            out["err_triple"].as_str().is_some_and(|e| e.contains("PROJECTION_INVALID")),
            "expected PROJECTION_INVALID: {out}"
        );
        assert!(
            out["blocked_entries"].as_array().unwrap().is_empty(),
            "fail-closed native child must not create files under agents/native_triple: {out}"
        );

        h.shutdown().await;
    })
    .await;
}

/// A model registered only by a trusted foreign workspace's own project plugin is valid for a
/// subagent started with `cwd` there: the parent's model registry must not reject it up front.
#[test]
fn foreign_cwd_subagent_accepts_a_model_from_that_workspace_plugin() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let foreign = tempfile::tempdir().unwrap();
    let foreign_cwd = dunce::canonicalize(foreign.path()).unwrap();
    assert!(
        std::process::Command::new("git").args(["init", "-q"]).current_dir(&foreign_cwd).status().unwrap().success()
    );
    write_file(
        &foreign_cwd.join(".mare/plugins/custom.lua"),
        r#"
return { name = "custom", inject = { "llm" }, apply = function(ctx)
    ctx.llm:register_provider({
        provider = "custom", no_key = true,
        models = { { model_id = "model", context_window = 64000, max_output = 4096 } },
        stream = function()
            return { role = "assistant", content = { { type = "text", text = "custom-reply" } }, stop_reason = "stop" }
        end,
    })
end }
"#,
    );
    let trust = mare_cmd()
        .args(["trust", foreign_cwd.to_str().unwrap()])
        .env("MARE_HOME", home.path())
        .stdin(std::process::Stdio::null())
        .run_output();
    assert!(trust.status.success(), "{}", String::from_utf8_lossy(&trust.stderr));

    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--no-session", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .current_dir(work.path())
        .stderr(std::process::Stdio::null());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);
    let init = rpc.call_raw("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");
    let created = rpc.call_raw("session.create", json!({}), |_| json!(null));
    let sid = created["result"]["session_id"].as_str().unwrap().to_string();

    let unknown =
        rpc.call_raw("subagent.start", json!({ "session_id": sid, "prompt": "hi", "model": "custom/model" }), |_| {
            json!(null)
        });
    assert_eq!(unknown["error"]["data"]["code"], "invalid_arguments", "{unknown}");
    // a subdirectory of the parent's own project is not another workspace: still rejected up front
    let sub = work.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let unknown_sub = rpc.call_raw(
        "subagent.start",
        json!({ "session_id": sid, "prompt": "hi", "cwd": sub, "model": "custom/model" }),
        |_| json!(null),
    );
    assert_eq!(unknown_sub["error"]["data"]["code"], "invalid_arguments", "{unknown_sub}");
    let unknown_explore_sub = rpc.call_raw(
        "subagent.start",
        json!({ "session_id": sid, "type": "explore", "prompt": "hi", "cwd": sub, "model": "custom/model" }),
        |_| json!(null),
    );
    assert_eq!(unknown_explore_sub["error"]["data"]["code"], "invalid_arguments", "{unknown_explore_sub}");

    let started = rpc.call_raw(
        "subagent.start",
        json!({ "session_id": sid, "prompt": "hi", "cwd": foreign_cwd, "model": "custom/model" }),
        |_| json!(null),
    );
    let child = started["result"]["subagent_id"].as_str().unwrap_or_else(|| panic!("{started}")).to_string();
    let done =
        rpc.call_raw("subagent.wait", json!({ "session_id": sid, "subagent_id": child, "timeout_ms": 30000 }), |_| {
            json!(null)
        });
    assert_eq!(done["result"]["status"], "completed", "{done}");
    assert!(done.to_string().contains("custom-reply"), "{done}");
    rpc.shutdown_and_wait();
}
