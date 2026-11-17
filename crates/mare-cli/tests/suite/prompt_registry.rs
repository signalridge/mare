//! The system prompt section registry (SPEC §5.5, context.registry): a name registered twice in
//! one layer is an error, a nearer layer shadows a farther one, `{{var}}` interpolation is strict,
//! two complete sections fail the assembly, a sub-agent's own sections live in its agent layer,
//! and reloading a plugin re-registers its sections without a duplicate.

use crate::common::*;
use mare_shared::ui::Mode;
use serde_json::json;

const MODEL: &str = r#"{ id = "echo", provider = "faux", ref = "faux/echo", name = "Faux Echo" }"#;

/// A host with `CX` (the context service as the test ctx `C` reaches it) and `RC` (a root ctx) exposed.
async fn host(env: &TestEnv) -> std::sync::Arc<mare_host::Host> {
    let h = env.host().faux(json!([{ "text": "answered" }])).no_session().build().await;
    expose(&h);
    exec(&h, "CX = C:inject('context')").await;
    global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
    h
}

/// `pcall(system_prompt)` after `setup` (Lua): (ok, prompt or error message)
async fn try_prompt(h: &mare_host::Host, setup: &str) -> (bool, String) {
    eval(
        h,
        &format!(
            r#"{setup}
               CX:invalidate()
               local ok, r = pcall(CX.system_prompt, CX, {MODEL})
               return ok, tostring(r)"#
        ),
    )
    .await
}

#[tokio::test]
async fn a_name_registered_twice_in_one_layer_is_an_error() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        // `tools` is the tools plugin's section (global layer)
        let err: String = eval(
            &h,
            r#"local ok, e = pcall(CX.section, CX, { name = "tools", text = "MINE" }) return tostring(e)"#,
        )
        .await;
        assert!(err.contains(r#"prompt section "tools" is registered twice in the global layer (by tools and"#), "{err}");
        // the legacy name reaches the same section: `preamble` is `persona`
        let err: String = eval(
            &h,
            r#"local ok, e = pcall(CX.section, CX, { name = "preamble", text = "MINE" }) return tostring(e)"#,
        )
        .await;
        assert!(err.contains(r#"prompt section "persona" is registered twice"#), "{err}");
        // reverse: the user layer shadows the plugin's section instead of failing
        let (ok, text) = try_prompt(&h, r#"CX:section({ name = "tools", order = 100, text = "USER TOOLS", scope = "user" })"#).await;
        assert!(ok, "{text}");
        assert!(text.contains("<tools>\nUSER TOOLS\n</tools>") && !text.contains("- read: Read file contents"), "{text}");
        // and twice in the user layer is an error again
        let err: String = eval(
            &h,
            r#"local ok, e = pcall(CX.section, CX, { name = "tools", text = "AGAIN", scope = "user" }) return tostring(e)"#,
        )
        .await;
        assert!(err.contains("registered twice in the user layer"), "{err}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn interpolation_is_strict() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (ok, err) = try_prompt(&h, r#"CX:section({ name = "probe", text = "x {{nope}} y" })"#).await;
        assert!(!ok && err.contains(r#"unknown prompt variable {{nope}} in section "probe""#), "{err}");
        // the request is refused before it is sent, naming the section and the variable
        let res = h.prompt("hello", json!({})).await.unwrap();
        assert_eq!(res["not_sent"], true, "{res}");
        let reason = res["error"].as_str().unwrap();
        assert!(reason.contains("{{nope}}") && reason.contains("probe"), "{reason}");
        h.shutdown().await;

        let h = host(&env).await;
        let (ok, err) = try_prompt(&h, r#"CX:section({ name = "probe", text = "{{Bad-Name}}" })"#).await;
        assert!(!ok && err.contains(r#"malformed prompt variable {{Bad-Name}} in section "probe""#), "{err}");
        h.shutdown().await;

        let h = host(&env).await;
        let (ok, err) = try_prompt(&h, r#"CX:section({ name = "probe", text = "{{}}" })"#).await;
        assert!(!ok && err.contains("malformed prompt variable {{}}"), "{err}");
        h.shutdown().await;

        // reverse checks: known variables are replaced, a lone `{{` is text, values aren't
        // scanned again, and `interpolate = false` passes the text through
        let h = host(&env).await;
        let (ok, text) = try_prompt(
            &h,
            r#"CX:variable("probe_value", function() return "{{model}}" end)
               CX:section({ name = "probe", text = "M={{model}} P={{provider}} V={{probe_value}} open {{ end" })
               CX:section({ name = "verbatim", text = "{{nope}}", interpolate = false })"#,
        )
        .await;
        assert!(ok, "{text}");
        assert!(text.contains("<probe>\nM=echo P=faux V={{model}} open {{ end\n</probe>"), "{text}");
        assert!(text.contains("<verbatim>\n{{nope}}\n</verbatim>"), "{text}");
        // a variable registered twice is an error too
        let err: String = eval(
            &h,
            r#"local ok, e = pcall(CX.variable, CX, "model", function() return "x" end) return tostring(e)"#,
        )
        .await;
        assert!(err.contains(r#"prompt variable "model" is registered twice"#), "{err}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn complete_sections_are_deterministic() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        // one complete section is the whole prompt
        let (ok, text) =
            try_prompt(&h, r#"CX:section({ name = "whole", text = "ONLY THIS", complete = true })"#).await;
        assert!(ok && text == "ONLY THIS", "{text}");
        // a second active one fails the assembly, whatever the table order
        let (ok, err) =
            try_prompt(&h, r#"CX:section({ name = "whole2", text = "OR THIS", complete = true })"#).await;
        assert!(!ok && err.contains(r#"two complete prompt sections are active: "whole" and "whole2""#), "{err}");
        // reverse: an inactive (`when` false or empty) complete section doesn't count
        let (ok, text) = try_prompt(&h, r#"CX:remove("whole2")"#).await;
        assert!(ok && text == "ONLY THIS", "{text}");
        let (ok, text) = try_prompt(
            &h,
            r#"CX:remove("whole")
               CX:section({ name = "off", text = "OFF", complete = true, when = function() return false end })
               CX:section({ name = "empty", text = "", complete = true })"#,
        )
        .await;
        assert!(ok && text.contains("<tools>") && !text.contains("OFF"), "{text}");
        h.shutdown().await;
    })
    .await
}

/// A sub-agent's `persona` / `sections` / `system` (spawn options, `mare.args` in its VM) shadow
/// the global sections in its own prompt only; the main session's prompt is unchanged.
#[tokio::test]
async fn a_sub_agent_has_its_own_scoped_sections() {
    local(async {
        let env = TestEnv::new().await;
        let main = host(&env).await;
        let (ok, main_text) = try_prompt(&main, "").await;
        assert!(ok, "{main_text}");
        main.shutdown().await;

        let child = |args: serde_json::Value| {
            let mut b = env.host().faux(json!([])).args(args);
            b.opts.mode = Mode::Child;
            b
        };
        let h = child(json!({
            "no_session": true, "agent_label": "worker",
            "persona": "CHILD PERSONA for {{model}}",
            "sections": [
                { "name": "rules", "order": 200, "text": "CHILD RULES" },
                { "name": "extra", "order": 50, "text": "EXTRA" }
            ]
        }))
        .build()
        .await;
        global(&h, "C", mare_kernel::test_ctx(&h.kernel).unwrap());
        exec(&h, "CX = C:inject('context')").await;
        global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
        let (ok, text) = try_prompt(&h, "").await;
        assert!(ok, "{text}");
        // `extra` sorts beside the default `approach` (both order 50, then by tag)
        assert!(text.starts_with("CHILD PERSONA for echo\n\n<approach>"), "{text}");
        assert!(text.contains("</approach>\n\n<extra>\nEXTRA\n</extra>\n\n<deliverables>"), "{text}");
        assert!(text.contains("<rules>\nCHILD RULES\n</rules>") && !text.contains("Be concise"), "{text}");
        assert!(!text.contains("You are a coding agent"), "{text}");
        // a named-agent section applies to that agent only; this VM's prompt is built for its own
        let (ok, text) =
            try_prompt(&h, r#"CX:section({ name = "named", agent = "other", text = "FOR OTHER" })"#).await;
        assert!(ok && !text.contains("FOR OTHER"), "{text}");
        let other: String = eval(&h, &format!("return (CX:system_prompt({MODEL}, 'other'))")).await;
        assert!(other.contains("FOR OTHER"), "{other}");
        h.shutdown().await;

        // `system` is the whole prompt, verbatim
        let h = child(json!({ "no_session": true, "system": "WHOLE {{x}}" })).build().await;
        global(&h, "C", mare_kernel::test_ctx(&h.kernel).unwrap());
        exec(&h, "CX = C:inject('context')").await;
        global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
        let (ok, text) = try_prompt(&h, "").await;
        assert!(ok && text == "WHOLE {{x}}", "{text}");
        h.shutdown().await;

        // reverse: the main session's prompt doesn't carry any of it
        let main = host(&env).await;
        let (ok, again) = try_prompt(&main, "").await;
        assert!(ok && again == main_text, "{again}");
        assert!(!again.contains("CHILD") && !again.contains("EXTRA"), "{again}");
        main.shutdown().await;
    })
    .await
}

/// Reloading a section's owner withdraws and re-registers it (no duplicate error), and
/// `/reload context` brings back the sections of plugins it doesn't reload (tools, permissions).
#[tokio::test]
async fn reloads_re_register_sections() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .faux(json!([]))
            .config(json!({ "permission": "auto", "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
        let prompt = |h: std::sync::Arc<mare_host::Host>| async move {
            global(&h, "C", mare_kernel::test_ctx(&h.kernel).unwrap());
            exec(&h, "CX = C:inject('context')").await;
            let (ok, text) = try_prompt(&h, "").await;
            assert!(ok, "{text}");
            text
        };
        let before = prompt(h.clone()).await;
        assert!(before.contains("<tools>") && before.contains("<sandbox>"), "{before}");
        for name in ["context", "tools", "permissions", "tools-apply-patch", "user-config", "context"] {
            let report = h.kernel.reload_report(Some(name)).await.unwrap();
            assert!(report.failures.is_empty(), "reloading {name}: {:?}", report.failures);
            if name == "context" {
                // `/reload context` doesn't drag in tools (its section comes back through
                // its `inject`); permissions is reloaded through `session` as before
                assert!(!report.applied.iter().any(|n| n == "tools"), "{:?}", report.applied);
            }
            let after = prompt(h.clone()).await;
            assert_eq!(after, before, "after reloading {name} ({:?})", report.applied);
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tool_schema_wrappers_follow_their_owners_across_reload() {
    local(async {
        let env = TestEnv::new().await;
        let mut b = env.host().faux(json!([])).config(json!({
            "permission": "auto", "tool_descriptions": {"bash": "custom shell description"},
            "plugins": { "permissions": { "enabled": true } }
        })).args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        for name in ["initial", "permissions", "tools", "user-config", "tools"] {
            if name != "initial" {
                let report = h.kernel.reload_report(Some(name)).await.unwrap();
                assert!(report.failures.is_empty(), "{name}: {:?}", report.failures);
            }
            expose(&h);
            let (description, fields): (String, bool) = eval(&h, r#"local d = T:get(nil, "bash")
                return d.description, d.parameters.properties.sandbox_permissions ~= nil and d.parameters.properties.justification ~= nil"#).await;
            assert_eq!(description, "custom shell description", "{name}");
            assert!(fields, "permissions schema disappeared after {name}");
        }
        h.shutdown().await;
    }).await
}
