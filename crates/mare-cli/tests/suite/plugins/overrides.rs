use crate::common::*;

/// Write `~/.config/mare/plugins/review.lua`, a user plugin named like the built-in `review`.
fn user_review(env: &TestEnv, override_line: &str) {
    let dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("review.lua"),
        format!("return {{ name = 'review', {override_line} apply = function() mare.g.user_review = true end }}"),
    )
    .unwrap();
}

fn status_of(h: &mare_host::Host, name: &str) -> (String, bool) {
    let (_, origin, active) = h.kernel.plugin_status().into_iter().find(|p| p.0 == name).unwrap();
    (origin, active)
}

/// A user plugin with a built-in's name replaces it without `override = true` and `/plugins` shows
/// what it replaced. Closing the slot (`enabled = false`) turns off every source of the name.
#[tokio::test]
async fn a_user_plugin_replaces_a_builtin_and_enabled_false_closes_the_slot() {
    local(async {
        let env = TestEnv::new().await;
        user_review(&env, "");
        let h = env.host().builtins(&["review", "plugins"]).user_plugins().no_session().build().await;
        assert_eq!(status_of(&h, "review"), ("user".to_string(), true));
        assert!(eval::<bool>(&h, "return mare.g.user_review == true").await);
        assert!(h.startup_notices().is_empty(), "{:?}", h.startup_notices());
        let overrides: Option<String> = eval(&h, "return mare.plugins.status('review').overrides").await;
        assert_eq!(overrides.as_deref(), Some("builtin"));
        // the runtime tree renders the "overrides built-in review" note without error
        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(&h, "CMD:run('/plugins tree')").await;
        h.shutdown().await;

        // closing the slot turns off both definitions: no "disable the built-in, then take its name"
        let h = env
            .host()
            .builtins(&["review"])
            .user_plugins()
            .no_session()
            .config(serde_json::json!({ "plugins": { "review": { "enabled": false } } }))
            .build()
            .await;
        assert!(h.kernel.plugin_status().iter().all(|p| p.0 != "review"), "no source of a closed slot loads");
        assert!(!eval::<bool>(&h, "return mare.g.user_review == true").await);
        assert!(h.plugin_warnings().is_empty(), "{:?}", h.plugin_warnings());
        h.shutdown().await;
    })
    .await
}

/// `mare doctor` lists an override and reports a refused same-origin duplicate.
#[test]
fn doctor_shows_overrides_and_refused_collisions() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("review.lua"), "return { name = 'review' }").unwrap();
    let out = mare_cmd()
        .arg("doctor")
        .env("MARE_HOME", home.path())
        .env("NO_COLOR", "1")
        .current_dir(home.path())
        .stdin(std::process::Stdio::null())
        .run_output();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("review overrides built-in review"), "{text}");

    std::fs::create_dir_all(dir.join("review")).unwrap();
    std::fs::write(dir.join("review/init.lua"), "return { name = 'review' }").unwrap();
    let out = mare_cmd()
        .arg("doctor")
        .env("MARE_HOME", home.path())
        .env("NO_COLOR", "1")
        .current_dir(home.path())
        .stdin(std::process::Stdio::null())
        .run_output();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!text.contains("overrides built-in"), "{text}");
    assert!(text.contains("defined twice in one user source"), "{text}");
    assert!(text.contains("defined twice in one place (neither is loaded)"), "{text}");
    assert!(
        !text.contains("review: builtin") && !text.contains("builtin and "),
        "kept lower-priority builtin must not be listed under neither is loaded:\n{text}"
    );
}

/// a built-in's wire module stays overridable via `require("provider-openai.wire")`: replacing a
/// function on the cached module table reaches wire's own internal calls (`convert_messages` →
/// `M.normalize`).
#[tokio::test]
async fn replacing_a_provider_openai_wire_function_reaches_its_internal_calls() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        let via_internal_call: bool = eval(
            &h,
            r#"local wire = require("provider-openai.wire")
               local orig = wire.normalize
               wire.normalize = function() return "replaced" end
               local r = wire.convert_messages({}, "gpt-test", "openai")
               wire.normalize = orig
               return r == "replaced""#,
        )
        .await;
        assert!(via_internal_call, "require('provider-openai.wire') did not reach internal wire calls");
        h.shutdown().await;
    })
    .await
}

/// Lua code loads source text only: `load`, `loadfile` and `dofile` refuse a binary chunk from a
/// string or a file whatever mode they are asked for (only the host loads bytecode it compiled
/// itself — built-ins, the module cache, functions carried to a sub-agent); text still loads,
/// with an explicit environment.
#[tokio::test]
async fn lua_code_cannot_load_binary_chunks() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let code = h.lua().load("return 42").into_function().unwrap().dump(false);
        let path = env.cwd.join("chunk.luac");
        std::fs::write(&path, &code).unwrap();
        global(&h, "BC", h.lua().create_string(&code).unwrap());
        global(&h, "PATH", path.to_string_lossy().to_string());
        let got: String = eval(
            &h,
            r#"local out = {}
               local function refused(f, e) return f == nil and tostring(e):find("binary chunk", 1, true) ~= nil end
               out[#out + 1] = tostring(refused(load(BC)))
               out[#out + 1] = tostring(refused(load(BC, "x", "b")))
               out[#out + 1] = tostring(refused(load(BC, "x", "bt", {})))
               out[#out + 1] = tostring(refused(loadfile(PATH, "b")))
               local ok, err = pcall(dofile, PATH)
               out[#out + 1] = tostring(not ok and tostring(err):find("binary chunk", 1, true) ~= nil)
               out[#out + 1] = tostring(load("return X", "=t", "b", { X = 7 })())
               return table.concat(out, " ")"#,
        )
        .await;
        assert_eq!(got, "true true true true true 7");
        h.shutdown().await;
    })
    .await
}
