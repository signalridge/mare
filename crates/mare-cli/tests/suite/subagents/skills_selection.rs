//! A subagent type's `skills` field and the `subagent:start` option of the same name choose which
//! skills the child is offered: the listing in its system prompt keeps only the selected names,
//! `[]` offers none, and a type with a body gets the listing after it.

use super::disk_resume_narrowing::install_write_provider;
use super::*;

/// Skills `alpha` and `beta`, and `hidden`, which the model may not load by itself.
pub(super) fn install_skills(env: &TestEnv) {
    for (name, extra) in [("alpha", ""), ("beta", ""), ("hidden", "disable-model-invocation: true\n")] {
        let dir = env.config_dir().join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: the {name} skill\n{extra}---\n{name} body\n"),
        )
        .unwrap();
    }
}

/// The names in the skills listing of a system prompt.
pub(super) fn listed(system: &str) -> Vec<&str> {
    system
        .split("<skill>")
        .skip(1)
        .filter_map(|s| s.split_once("<name>")?.1.split_once("</name>").map(|(name, _)| name))
        .collect()
}

async fn selection_host(env: &TestEnv) -> std::sync::Arc<mare_host::Host> {
    install_write_provider(env);
    install_skills(env);
    let h = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(json!([{ "text": "unused" }])).build().await;
    expose(&h);
    exec(
        &h,
        r#"
        SVC = C.cordis:get("subagent")
        -- the system prompt the child of `opts` was sent
        function SYSTEM(opts)
            opts.prompt, opts.model = "SYSTEM?", "ronarrow/m"
            local res = SVC:wait(SVC:start(opts).subagent_id, { timeout_ms = 15000 })
            assert(res.status == "completed", tostring(res.status))
            return res.text
        end"#,
    )
    .await;
    h
}

/// dim crates/dim-app-server/tests/transport_flow/host_config/skills.rs:235
/// (a_creation_selection_filters_lists_references_and_host_config; mare has no skill tool or
/// config read to filter) and Codex codex-rs/core/src/agent/role_tests.rs:638
/// (apply_role_skills_config_disables_skill_for_spawned_agent).
#[tokio::test]
async fn type_skills_selection_limits_the_child_listing() {
    local(async {
        let env = TestEnv::new().await;
        let agents = env.config_dir().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("no-skills.md"), "---\ndescription: offered nothing\nskills: []\n---\n").unwrap();
        std::fs::write(agents.join("focused.md"), "---\ndescription: one skill\nskills: [alpha]\n---\nBODY-MARKER\n")
            .unwrap();
        // the child's `context/system` hooks and prompt previews see the listing after a body
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/prompt-probe.lua"),
            r#"return { name = "prompt-probe", inject = { "context" }, apply = function(ctx)
              if mare.mode ~= "child" then return end
              ctx:on("context/system", function(data, ev)
                if data.text:find("BODY-MARKER", 1, true) and data.text:find("<name>alpha</name>", 1, true) then
                  data.text = data.text .. "\nHOOK-SAW-LISTING"
                end
                return ev.next(data)
              end)
              ctx:on("request/build", function(req, next)
                if ctx.context:preview(req.model).text:find("<name>alpha</name>", 1, true) then
                  req.system = req.system .. "\nPREVIEW-HAS-LISTING"
                end
                return next(req)
              end)
            end }"#,
        )
        .unwrap();
        let h = selection_host(&env).await;

        let whole: String = eval(&h, r#"return SYSTEM({ type = "general" })"#).await;
        let whole = listed(&whole);
        assert!(whole.contains(&"alpha") && whole.contains(&"beta"), "no selection lists the catalog: {whole:?}");

        let prompt_only: String = eval(
            &h,
            r#"SVC:register_type({ name = "narrow", description = "d", skills = { "alpha", "hidden", "missing" } })
               return SYSTEM({ type = "narrow" })"#,
        )
        .await;
        assert_eq!(listed(&prompt_only), ["alpha"], "{prompt_only}");

        let body: String = eval(&h, r#"return SYSTEM({ type = "focused" })"#).await;
        assert!(body.starts_with("BODY-MARKER\n\nThe following skills"), "{body}");
        assert_eq!(listed(&body), ["alpha"], "{body}");
        assert!(body.contains("HOOK-SAW-LISTING") && body.contains("PREVIEW-HAS-LISTING"), "{body}");

        // omitted and empty stay apart: `[]` reaches the child and `list_types` as an empty list
        let none: String = eval(&h, r#"return SYSTEM({ type = "no-skills" })"#).await;
        assert!(none.contains("<cwd>") && listed(&none).is_empty(), "{none}");
        let types: String = eval(
            &h,
            r#"SVC:register_type({ name = "lua-empty", description = "d", skills = {} })
               return mare.json.encode(SVC:list_types().data)"#,
        )
        .await;
        let types: Value = serde_json::from_str(&types).unwrap();
        let skills = |name: &str| types.as_array().unwrap().iter().find(|t| t["name"] == name).unwrap().get("skills");
        assert_eq!(skills("no-skills"), Some(&json!([])));
        assert_eq!(skills("lua-empty"), Some(&json!([])));
        assert_eq!(skills("general"), None);
        h.shutdown().await;
    })
    .await
}

/// dim skills.rs:478 (a_profile_selection_applies_until_the_creation_overrides_it).
#[tokio::test]
async fn start_option_skills_overrides_the_type() {
    local(async {
        let env = TestEnv::new().await;
        let h = selection_host(&env).await;
        let (inherited, other, none): (String, String, String) = eval(
            &h,
            r#"SVC:register_type({ name = "narrow", description = "d", skills = { "alpha" } })
               return SYSTEM({ type = "narrow" }), SYSTEM({ type = "narrow", skills = { "beta" } }),
                   SYSTEM({ type = "narrow", skills = {} })"#,
        )
        .await;
        assert_eq!(listed(&inherited), ["alpha"], "{inherited}");
        assert_eq!(listed(&other), ["beta"], "{other}");
        assert!(none.contains("<cwd>") && listed(&none).is_empty(), "{none}");
        h.shutdown().await;
    })
    .await
}

/// dim skills.rs:528 (invalid_skill_selections_are_rejected), for the type field, the start option
/// and an agent file.
#[tokio::test]
async fn invalid_skills_field_is_rejected() {
    local(async {
        let env = TestEnv::new().await;
        let agents = env.config_dir().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("bad.md"), "---\ndescription: d\nskills: [alpha, alpha]\n---\nbody").unwrap();
        std::fs::write(agents.join("good.md"), "---\ndescription: d\nskills: [alpha, beta]\n---\nbody").unwrap();
        let h = selection_host(&env).await;
        let ok: bool = eval(
            &h,
            r#"
            for _, skills in ipairs({ { "alpha", "alpha" }, { "" }, "alpha" }) do
                local ok, err = pcall(function()
                    SVC:register_type({ name = "bad-type", description = "d", skills = skills })
                end)
                assert(not ok and err.code == "invalid_arguments", mare.json.encode(skills) .. ": " .. tostring(err))
                ok, err = pcall(function() SVC:start({ prompt = "x", skills = skills }) end)
                assert(not ok and err.code == "invalid_arguments", mare.json.encode(skills) .. ": " .. tostring(err))
            end
            local names = {}
            for _, def in ipairs(SVC:list_types().data) do names[def.name] = true end
            assert(names.good and not names.bad and not names["bad-type"], "a bad agent file must be skipped")
            return true"#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

/// `--agent <type>` applies the type's `skills` selection to the root session's prompt (both
/// bodyless types via `context:select_skills` and body types via `context:skills_text` after
/// filtering `req.tools`), and releasing a `select_skills` disposer restores the previous filter.
#[tokio::test]
async fn agent_flag_type_skills_apply_to_the_root_prompt() {
    local(async {
        let env = TestEnv::new().await;
        install_write_provider(&env);
        install_skills(&env);
        let agents = env.config_dir().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("focused.md"), "---\ndescription: one skill\nskills: [alpha]\n---\nBODY-MARKER\n")
            .unwrap();
        std::fs::write(agents.join("prompt-only.md"), "---\ndescription: prompt only\nskills: [alpha, hidden]\n---\n")
            .unwrap();
        std::fs::write(agents.join("no-skills.md"), "---\ndescription: none\nskills: []\n---\n").unwrap();
        std::fs::write(
            agents.join("bash-only.md"),
            "---\ndescription: bash reader\ntools: [bash]\nskills: [alpha]\n---\nBASH-BODY\n",
        )
        .unwrap();

        let run_root = |agent: &str| {
            let env = &env;
            let agent = agent.to_string();
            async move {
                let h = env
                    .host()
                    .builtins(SUBAGENT_BUILTINS)
                    .user_plugins()
                    .faux(json!([{ "text": "unused" }]))
                    .args(json!({ "agent": agent, "no_session": true }))
                    .build()
                    .await;
                expose(&h);
                global(&h, "CTX", h.service_table("context").unwrap());
                exec(&h, r#"C.cordis:get("llm"):set_model("ronarrow/m", { save = false })"#).await;
                let res = h.prompt("SYSTEM?", json!({})).await.unwrap();
                assert!(res["error"].is_null(), "{agent}: {res}");
                let system = res["text"].as_str().unwrap_or("").to_string();
                let skills_json: String = eval(
                    &h,
                    r#"local out = mare.json.array()
                       for _, s in ipairs(CTX:skills()) do out[#out + 1] = s.name end
                       table.sort(out)
                       return mare.json.encode(out)"#,
                )
                .await;
                let skills: Vec<String> = serde_json::from_str(&skills_json).unwrap();
                h.shutdown().await;
                (system, skills)
            }
        };

        let (focused, focused_skills) = run_root("focused").await;
        assert!(focused.starts_with("BODY-MARKER\n\nThe following skills"), "{focused}");
        assert_eq!(listed(&focused), ["alpha"], "{focused}");
        assert_eq!(focused_skills, ["alpha"]);

        let (prompt_only, prompt_skills) = run_root("prompt-only").await;
        assert!(prompt_only.contains("<cwd>"), "{prompt_only}");
        assert_eq!(listed(&prompt_only), ["alpha"], "{prompt_only}");
        assert_eq!(prompt_skills, ["alpha", "hidden"]);

        let (none, none_skills) = run_root("no-skills").await;
        assert!(none.contains("<cwd>") && listed(&none).is_empty(), "{none}");
        assert!(none_skills.is_empty(), "{none_skills:?}");

        let (bash_only, bash_skills) = run_root("bash-only").await;
        assert!(bash_only.starts_with("BASH-BODY\n\nThe following skills"), "{bash_only}");
        assert_eq!(listed(&bash_only), ["alpha"], "{bash_only}");
        assert!(bash_only.contains("Use bash to load a skill's file"), "{bash_only}");
        assert_eq!(bash_skills, ["alpha"]);

        // Releasing a select_skills disposer restores the previous selection.
        let h = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .args(json!({ "agent": "focused", "no_session": true }))
            .build()
            .await;
        expose(&h);
        global(&h, "CTX", h.service_table("context").unwrap());
        exec(&h, r#"C.cordis:get("llm"):set_model("ronarrow/m", { save = false })"#).await;
        let res = h.prompt("SYSTEM?", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let (narrowed, restored): (String, String) = eval(
            &h,
            r#"local function names()
                   local out = mare.json.array()
                   for _, s in ipairs(CTX:skills()) do out[#out + 1] = s.name end
                   table.sort(out)
                   return mare.json.encode(out)
               end
               local dispose = CTX:select_skills({ "beta" })
               local narrowed = names()
               dispose()
               return narrowed, names()"#,
        )
        .await;
        assert_eq!(narrowed, r#"["beta"]"#);
        assert_eq!(restored, r#"["alpha"]"#);
        h.shutdown().await;
    })
    .await
}
