//! SPEC §9.1 configuration: layer precedence and sources, lazy.nvim opts merge, did-you-mean
//! warnings, disabling / replacing builtins, `/reload config` and init.lua side effects.

use std::sync::Arc;

use crate::common::*;
use mare_host::Host;
use serde_json::json;

const PROBE: &str = r#"return { name = "NAME", config = { a = { x = 0, y = 0 }, list = {}, n = 0 },
  apply = function(ctx, cfg)
    mare._applies = mare._applies or {}
    mare._applies.NAME = (mare._applies.NAME or 0) + 1
    mare._cfg_NAME = cfg
  end }"#;

const USER_INIT: &str = r#"
mare.setup { model = "faux/echo", notify = "always", scroll_lines = 5, modle = "typo" }
mare.o.effort = 42 -- wrong type: warns, still set
mare.plugin("probe", { a = { x = 1, y = 2 }, list = { 1, 2, 3 } })
mare.plugin("probe2", { n = 1, cb = function() return 42 end })
mare.builtins.disable { "usage", "file-ref", "notify" }
mare.keymap.set("editor", "<C-y>", "transcript")
mare.prompt.remove("probe-sec")
"#;

/// state.json < user init.lua < project .mare/init.lua < env MARE_SCROLL_LINES < CLI (`editor`)
async fn setup(env: &mut TestEnv) -> Arc<Host> {
    env.set_var("MARE_SCROLL_LINES", "9");
    env.set_var("MARE_EDITOR", "nano");
    let cfg = env.config_dir();
    for name in ["probe", "probe2"] {
        std::fs::create_dir_all(cfg.join("plugins").join(name)).unwrap();
        std::fs::write(cfg.join("plugins").join(name).join("init.lua"), PROBE.replace("NAME", name)).unwrap();
    }
    // replaces the (disabled) builtin `notify`
    std::fs::create_dir_all(cfg.join("plugins/notify")).unwrap();
    std::fs::write(
        cfg.join("plugins/notify/init.lua"),
        r#"return { name = "notify", apply = function() mare._my_notify = true end }"#,
    )
    .unwrap();
    std::fs::write(cfg.join("init.lua"), USER_INIT).unwrap();
    std::fs::create_dir_all(env.home.path().join("state")).unwrap();
    std::fs::write(env.home.path().join("state/state.json"), r#"{"model":"faux/other","theme_name":"x"}"#).unwrap();
    std::fs::create_dir_all(env.cwd.join(".mare")).unwrap();
    std::fs::write(
        env.cwd.join(".mare/init.lua"),
        r#"mare.setup { notify = "never", scroll_lines = 7 }
           mare.plugin("probe", { a = { y = 3 }, list = { 9 } })"#,
    )
    .unwrap();
    env.host().user_config(true).config(json!({ "editor": "vim" })).no_session().build().await
}

#[tokio::test]
async fn layers_apply_in_precedence_order_and_record_sources() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let c = h.kernel.config();
        assert_eq!(c["model"], "faux/echo", "user init.lua beats state.json");
        assert_eq!(c["theme_name"], "x", "state.json fills unset keys");
        assert_eq!(c["notify"], "never", "project beats user");
        assert_eq!(c["scroll_lines"], 9, "env beats project");
        assert_eq!(c["editor"], "vim", "cli beats env");
        let (model, notify, scroll, editor, state): (String, String, String, String, String) = eval(
            &h,
            r#"local s = mare.config_sources()
               return s.model.layer .. " " .. (s.model.where or "?"), s.notify.layer, s.scroll_lines.layer,
                      s.editor.layer, s.theme_name.layer"#,
        )
        .await;
        assert!(model.starts_with("user ") && model.contains("init.lua:2"), "{model}");
        assert_eq!(
            (notify.as_str(), scroll.as_str(), editor.as_str(), state.as_str()),
            ("project", "env MARE_SCROLL_LINES", "cli", "state")
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn plugin_opts_merge_maps_and_replace_lists() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let c = h.kernel.config();
        assert_eq!(c["plugins"]["probe"]["a"], json!({ "x": 1, "y": 3 }));
        assert_eq!(c["plugins"]["probe"]["list"], json!([9]));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unknown_and_mistyped_options_warn_with_their_location() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let warnings: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        let joined = warnings.join("\n");
        assert!(joined.contains("unknown option `modle` — did you mean `model`?"), "{joined}");
        assert!(joined.contains("option `effort` expects a string, got number"), "{joined}");
        assert!(joined.contains("init.lua:"), "{joined}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn builtins_can_be_disabled_and_replaced_without_breaking_the_rest() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let names = h.kernel.def_names();
        assert!(!names.iter().any(|n| n == "usage" || n == "file-ref"), "{names:?}");
        assert!(eval::<bool>(&h, "return mare._my_notify == true").await, "user plugin replaces the disabled builtin");
        let res = h.prompt("hello", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_config_reloads_only_plugins_whose_opts_changed() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let before: (i64, i64) = eval(&h, "return mare._applies.probe, mare._applies.probe2").await;
        std::fs::write(env.config_dir().join("init.lua"), USER_INIT.replace("n = 1,", "n = 2,")).unwrap();
        let r = h.reload_config().await.unwrap();
        assert_eq!(r["reloaded"], json!(["probe2"]), "{r}");
        let after: (i64, i64, i64) =
            eval(&h, "return mare._applies.probe, mare._applies.probe2, mare._cfg_probe2.n").await;
        assert_eq!(after, (before.0, before.1 + 1, 2));
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 42, "functions in opts survive layering");
        let r = h.reload_config().await.unwrap();
        assert_eq!(r["reloaded"], json!([]), "an unchanged reload reloads nothing: {r}");
        assert_eq!(eval::<i64>(&h, "return #mare.keymap._maps['ctrl+y']").await, 1, "init.lua keymaps don't stack");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_reload_reports_plugin_definition_failure() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        std::fs::write(env.config_dir().join("plugins/probe2/init.lua"), "this is not valid Lua!").unwrap();
        std::fs::write(env.config_dir().join("init.lua"), USER_INIT.replace("n = 1,", "n = 2,")).unwrap();
        let result = h.reload_config().await.unwrap();
        let failures = result["failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1, "{result}");
        assert!(failures[0].as_str().unwrap().contains("probe2"), "{result}");
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.n").await, 1);
        std::fs::write(env.config_dir().join("plugins/probe2/init.lua"), PROBE.replace("NAME", "probe2")).unwrap();
        let retry = h.reload_config().await.unwrap();
        assert_eq!(retry["failures"], json!([]), "{retry}");
        assert_eq!(retry["reloaded"], json!(["probe2"]), "unchanged config must retry: {retry}");
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.n").await, 2);
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.3/§3.6: a config reload that can't load a non-essential plugin's new definition
/// keeps it running on the old one and only warns — requests and tools go on; a later config
/// reload retries it.
#[tokio::test]
async fn failed_plugin_reload_of_an_optional_plugin_only_warns_and_is_retried() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        expose(&h);
        exec(&h, r#"mare._guard_runs=0; mare._guard_builds=0; C:on('request/build', function(req) mare._guard_builds=mare._guard_builds+1; return req end); T:register(C, 'reload_guard_probe', {
          description='probe', parameters={type='object'}, execute=function() mare._guard_runs=mare._guard_runs+1; return 'ok' end })"#).await;
        let plugin = env.config_dir().join("plugins/probe2/init.lua");
        std::fs::write(&plugin, "invalid Lua source!").unwrap();
        std::fs::write(env.config_dir().join("init.lua"), USER_INIT.replace("n = 1,", "n = 2,")).unwrap();
        let failed = h.reload_config().await.unwrap();
        assert!(!failed["failures"].as_array().unwrap().is_empty());
        assert!(h.kernel.is_active("probe2"), "the running definition stays");
        let prompt = h.prompt("hello", json!({})).await.unwrap();
        assert!(prompt["error"].is_null(), "{prompt}");
        assert_eq!(eval::<i64>(&h, "return mare._guard_builds").await, 1);
        let (ok, runs): (bool, i64) = eval(&h, r#"local r=T:execute(nil, {id='x', name='reload_guard_probe', arguments={}}, {}); return not r.is_error, mare._guard_runs"#).await;
        assert!(ok);
        assert_eq!(runs, 1);
        std::fs::write(plugin, PROBE.replace("NAME", "probe2")).unwrap();
        let retry = h.reload_config().await.unwrap();
        assert_eq!(retry["failures"], json!([]), "{retry}");
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.n").await, 2, "retried with the new options");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn request_during_config_reload_stops_before_build() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        expose(&h);
        exec(&h, "mare._request_builds=0; C:on('request/build', function(req) mare._request_builds=mare._request_builds+1; return req end)").await;
        // the reload stays inside init.lua until the test releases it (60 s cap if it never does)
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!("{USER_INIT}\nmare._reload_waiting=true\nfor _ = 1, 6000 do if mare._reload_release then break end mare.task.sleep(10) end"),
        )
        .unwrap();
        let (reload, ()) = tokio::join!(h.reload_config(), async {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !eval::<bool>(&h, "return mare._reload_waiting == true").await {
                assert!(std::time::Instant::now() < end, "the reload never reached init.lua");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let result = h.prompt("hello", json!({})).await.unwrap();
            assert!(result.to_string().contains("configuration reload is in progress"), "{result}");
            assert_eq!(eval::<i64>(&h, "return mare._request_builds").await, 0);
            exec(&h, "mare._reload_release = true").await;
        });
        reload.unwrap();
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn request_holds_reload_lease_through_build_and_releases_afterwards() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        expose(&h);
        exec(&h, r#"C:on('request/build', function(req) mare._build_lease_started=true; mare.task.sleep(300); return req end)"#).await;
        let (prompt, ()) = tokio::join!(h.prompt("hello", json!({})), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._build_lease_started == true").await { break; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._build_lease_started == true").await);
            let error = h.reload_config().await.unwrap_err().to_string();
            assert!(error.contains("model request is active"), "{error}");
            let plugin_error = h.kernel.reload(Some("probe")).await.unwrap_err().to_string();
            assert!(plugin_error.contains("model request"), "{plugin_error}");
        });
        let prompt = prompt.unwrap();
        assert!(prompt["error"].is_null(), "{prompt}");
        h.reload_config().await.unwrap();
        h.shutdown().await;
    }).await
}

/// SPEC §3.6: a single-plugin reload that can't prepare the new definition changes nothing —
/// the plugin keeps running, so (being optional) nothing is blocked.
#[tokio::test]
async fn failed_single_plugin_reload_keeps_the_plugin_and_readiness() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        expose(&h);
        let plugin = env.config_dir().join("plugins/probe2/init.lua");
        std::fs::write(&plugin, "invalid Lua source!").unwrap();
        assert!(h.kernel.reload(Some("probe2")).await.is_err());
        assert!(h.kernel.is_active("probe2"));
        assert!(h.kernel.reload_incomplete().is_empty(), "a finished reload leaves no marker");
        assert_eq!(eval::<String>(&h, "return C:policy('request/ready', {}).decision").await, "allow");
        std::fs::write(plugin, PROBE.replace("NAME", "probe2")).unwrap();
        h.kernel.reload(Some("probe2")).await.unwrap();
        assert_eq!(eval::<String>(&h, "return C:policy('request/ready', {}).decision").await, "allow");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_during_started_persistence_invalidates_tool_approval() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        expose(&h);
        exec(&h, r#"mare._guard_runs=0; T:register(C, 'reload_race_probe', {
          description='probe', parameters={type='object'}, execute=function() mare._guard_runs=mare._guard_runs+1; return 'ok' end })"#).await;
        let (result, ()) = tokio::join!(eval::<(bool, String)>(&h, r#"
          local r=T:execute(nil, {id='x', name='reload_race_probe', arguments={}}, {
            on_state=function(_, state) if state == 'started' then mare._guard_started=true; mare.task.sleep(300) end; return true end,
          }); return r.refused == true, tostring(r.content)
        "#), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._guard_started == true").await { break; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._guard_started == true").await);
            h.reload_config().await.unwrap();
        });
        assert!(result.0 && result.1.contains("approval changed"), "{result:?}");
        assert_eq!(eval::<i64>(&h, "return mare._guard_runs").await, 0);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn config_reload_reports_apply_failure_and_retries_without_another_config_change() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let plugin = env.config_dir().join("plugins/probe2/init.lua");
        std::fs::write(&plugin, r#"return { name = "probe2", apply = function() error("apply sentinel") end }"#)
            .unwrap();
        std::fs::write(env.config_dir().join("init.lua"), USER_INIT.replace("n = 1,", "n = 2,")).unwrap();
        let failed = h.reload_config().await.unwrap();
        assert!(failed["failures"].to_string().contains("apply sentinel"), "{failed}");
        std::fs::write(plugin, PROBE.replace("NAME", "probe2")).unwrap();
        let retry = h.reload_config().await.unwrap();
        assert_eq!(retry["failures"], json!([]), "{retry}");
        assert_eq!(retry["reloaded"], json!(["probe2"]), "{retry}");
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.n").await, 2);
        assert_eq!(h.reload_config().await.unwrap()["reloaded"], json!([]));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_plugin_reload_retries_all_changed_plugins() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let plugin = env.config_dir().join("plugins/probe/init.lua");
        std::fs::write(
            &plugin,
            r#"return { name = "probe", apply = function() mare._reload_started = true; mare.task.sleep(5000) end }"#,
        )
        .unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            USER_INIT.replace("x = 1,", "x = 4,").replace("n = 1,", "n = 2,"),
        )
        .unwrap();
        let cancelled = tokio::time::timeout(std::time::Duration::from_millis(250), h.reload_config()).await;
        assert!(cancelled.is_err(), "reload unexpectedly completed: {cancelled:?}");
        assert!(eval::<bool>(&h, "return mare._reload_started == true").await);
        std::fs::write(plugin, PROBE.replace("NAME", "probe")).unwrap();
        let retry = h.reload_config().await.unwrap();
        assert_eq!(retry["failures"], json!([]), "{retry}");
        assert_eq!(retry["reloaded"], json!(["probe", "probe2"]), "{retry}");
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe.a.x").await, 4);
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.n").await, 2);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn full_reload_with_an_optional_apply_failure_keeps_requests_running() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let plugin = env.config_dir().join("plugins/probe2/init.lua");
        std::fs::write(&plugin, r#"return { name = "probe2", apply = function() error("full reload sentinel") end }"#)
            .unwrap();
        let failed = h.reload_all().await.unwrap();
        assert!(failed["notices"].to_string().contains("full reload sentinel"), "{failed}");
        // probe2 is optional and back on its previous definition: nothing is blocked
        assert!(h.kernel.is_active("probe2"));
        expose(&h);
        assert_eq!(eval::<String>(&h, "return C:policy('request/ready', {}).decision").await, "allow");
        std::fs::write(plugin, PROBE.replace("NAME", "probe2")).unwrap();
        h.reload_all().await.unwrap();
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.n").await, 1);
        assert_eq!(eval::<String>(&h, "return C:policy('request/ready', {}).decision").await, "allow");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn full_reload_with_missing_package_blocks_until_full_retry_succeeds() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        expose(&h);
        let missing = env.home.path().join("missing-package");
        let cfg = format!(
            "{USER_INIT}\nmare.packages {{ {{ dir = {:?}, name = 'local-missing' }} }}",
            missing.to_string_lossy()
        );
        std::fs::write(env.config_dir().join("init.lua"), cfg).unwrap();
        let failed = h.reload_all().await.unwrap();
        assert!(failed["notices"].to_string().contains("local-missing"), "{failed}");
        let (decision, reason): (String, String) =
            eval(&h, "local v=C:policy('request/ready', {}); return v.decision, v.reason or ''").await;
        assert_eq!(decision, "deny");
        assert!(reason.contains("full reload is incomplete"), "{reason}");
        std::fs::create_dir_all(missing.join("plugins")).unwrap();
        std::fs::write(missing.join("plugins/available.lua"), "return {name='available', apply=function() end}")
            .unwrap();
        h.reload_all().await.unwrap();
        assert_eq!(eval::<String>(&h, "return C:policy('request/ready', {}).decision").await, "allow");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn prompt_remove_hides_global_and_agent_scoped_sections() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        global(&h, "CX", h.service_table("context").unwrap());
        global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
        let leaked: bool = eval(
            &h,
            r#"CX:section(RC, { name = "probe-sec", text = "GLOBAL-PROBE" })
               CX:section(RC, { name = "probe-sec", agent = "worker", text = "AGENT-PROBE" })
               CX:invalidate(RC)
               local a = CX:system_prompt(RC, nil, nil) or ""
               local b = CX:system_prompt(RC, nil, "worker") or ""
               return (a .. b):find("PROBE") ~= nil"#,
        )
        .await;
        assert!(!leaked, "removed section still in the system prompt");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_views_redact_sensitive_values_without_changing_config() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        global(&h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
        let views: (String, String, String) = eval(
            &h,
            r#"
            mare.config.providers = { example = {
              api_key = 'FAKE_KEY_SENTINEL', headers = { ['X-Custom'] = 'FAKE_HEADER_SENTINEL' },
              query_params = { routing = 'FAKE_QUERY_SENTINEL' },
              base_url = 'https://example.invalid/?routing=FAKE_URL_SENTINEL',
              note = 'proxy: https://FAKE_USERINFO_SENTINEL@example.invalid/path' } }
            mare.config.plugins.probe.private_value = 'FAKE_PLUGIN_SENTINEL'
            mare.config_sensitive('plugins.probe.private_value')
            mare._sources['plugins.probe.private_value'] = { layer = 'user' }
            local select, overlay, connected = ui.select, ui.overlay, ui.connected
            ui.connected = function() return true end
            ui.select = function(opts) mare._captured_config = mare.json.encode(opts); return nil end
            ui.overlay = function(_, node) mare._captured_overlay = mare.json.encode(node) end
            CM:run(RC, '/config')
            local full = mare._captured_config
            CM:run(RC, '/config providers')
            local filtered = mare._captured_overlay
            CM:run(RC, '/config plugins.probe.private_value')
            local plugin = mare._captured_overlay
            ui.select, ui.overlay, ui.connected = select, overlay, connected
            return full, filtered, plugin
        "#,
        )
        .await;
        for view in [&views.0, &views.1, &views.2] {
            for sentinel in [
                "FAKE_KEY_SENTINEL",
                "FAKE_HEADER_SENTINEL",
                "FAKE_QUERY_SENTINEL",
                "FAKE_URL_SENTINEL",
                "FAKE_USERINFO_SENTINEL",
                "FAKE_PLUGIN_SENTINEL",
            ] {
                assert!(!view.contains(sentinel), "{sentinel} leaked: {view}");
            }
        }
        assert!(views.0.contains("[REDACTED]"));
        assert!(views.1.contains("[REDACTED]"));
        assert!(views.2.contains("[REDACTED]"));
        assert_eq!(eval::<String>(&h, "return mare.config.providers.example.api_key").await, "FAKE_KEY_SENTINEL");
        assert_eq!(
            eval::<String>(&h, "return mare.config.providers.example.note").await,
            "proxy: https://FAKE_USERINFO_SENTINEL@example.invalid/path"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_same_line_callback_uses_new_behavior() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        std::fs::write(env.config_dir().join("init.lua"), USER_INIT.replace("return 42", "return 43")).unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 43);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn failed_reload_preserves_managed_config_events_and_keymaps() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let good = format!(
            "{USER_INIT}\n{}",
            r#"
            mare.on('probe/reload', function() mare._old_reload_event = (mare._old_reload_event or 0) + 1 end)
            mare.keymap.set('editor', '<C-k>', function() return 'old' end)
            mare.ui.renderer('test/reload', { id = 'old' })
            mare.ui.Status:children_add(function() return 'old' end, 100, mare.ui.Status.RIGHT)
        "#
        );
        std::fs::write(env.config_dir().join("init.lua"), &good).unwrap();
        h.reload_config().await.unwrap();
        for bad in [
            "this is not valid Lua!",
            r#"mare.setup { notify = 'always' }
               mare.on('probe/reload', function() mare._new_reload_event = true end)
               mare.keymap.set('editor', '<C-k>', function() return 'new' end)
               mare.ui.renderer('test/reload', { id = 'new' })
               mare.ui.Status:children_add(function() return 'new' end, 100, mare.ui.Status.RIGHT)
               error('reload sentinel')"#,
        ] {
            std::fs::write(env.config_dir().join("init.lua"), bad).unwrap();
            let err = h.reload_config().await.unwrap_err().to_string();
            assert!(err.contains("init.lua"), "missing config path: {err}");
            assert_eq!(eval::<String>(&h, "return mare.o.notify").await, "never");
            assert_eq!(eval::<String>(&h, "return mare.config_sources().notify.layer").await, "project");
            let key: String =
                eval(&h, "local s = mare.keymap._maps['ctrl+k']; return mare.keymap.callback(s[#s].action)()").await;
            assert_eq!(key, "old");
            assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('test/reload').id").await, "old");
            assert_eq!(eval::<i64>(&h, "local n = 0; for _, item in ipairs(mare.ui.Status._right) do if item[1]() == 'old' or item[1]() == 'new' then n = n + 1 end end; return n").await, 1);
            h.kernel.emit_json("probe/reload", json!({})).await;
        }
        assert_eq!(eval::<i64>(&h, "return mare._old_reload_event").await, 2);
        assert!(!eval::<bool>(&h, "return mare._new_reload_event == true").await);
        assert_eq!(eval::<i64>(&h, "return #mare.keymap._maps['ctrl+k']").await, 1);
        exec(&h, "mare.prompt.remove('after-failure'); mare.o.notify = 'always'").await;
        assert!(eval::<bool>(&h, "return mare.config.prompt_removed['after-failure']").await);
        assert_eq!(h.kernel.config()["notify"], "always");
        std::fs::write(env.config_dir().join("init.lua"), &good).unwrap();
        h.reload_config().await.unwrap();
        h.kernel.emit_json("probe/reload", json!({})).await;
        assert_eq!(eval::<i64>(&h, "return mare._old_reload_event").await, 3);
        assert_eq!(eval::<i64>(&h, "return #mare.keymap._maps['ctrl+k']").await, 1);
        assert_eq!(eval::<i64>(&h, "return #mare.ui._renderer_stacks['test/reload']").await, 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_callback_with_changed_captured_value_reapplies_plugin() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let old = USER_INIT
            .replace("mare.plugin(\"probe2\"", "local captured = 42; mare.plugin(\"probe2\"")
            .replace("return 42", "return captured");
        std::fs::write(env.config_dir().join("init.lua"), &old).unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 42);
        let new = old.replace("captured = 42", "captured = 43");
        std::fs::write(env.config_dir().join("init.lua"), &new).unwrap();
        let r = h.reload_config().await.unwrap();
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 43);
        assert!(r["reloaded"].as_array().unwrap().contains(&json!("probe2")), "{r}");
        let r = h.reload_config().await.unwrap();
        assert_eq!(r["reloaded"], json!([]), "unchanged captured value: {r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_tracks_captured_tables_and_conservatively_reloads_cycles() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let with_table = USER_INIT
            .replace("mare.plugin(\"probe2\"", "local captured = {nested = {value = 42}}; mare.plugin(\"probe2\"")
            .replace("return 42", "return captured.nested.value");
        std::fs::write(env.config_dir().join("init.lua"), &with_table).unwrap();
        h.reload_config().await.unwrap();
        std::fs::write(env.config_dir().join("init.lua"), with_table.replace("value = 42", "value = 43")).unwrap();
        let r = h.reload_config().await.unwrap();
        assert_eq!(r["reloaded"], json!(["probe2"]));
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 43);
        assert_eq!(h.reload_config().await.unwrap()["reloaded"], json!([]));
        let cyclic = USER_INIT
            .replace("mare.plugin(\"probe2\"", "local captured = {}; captured.self = captured; mare.plugin(\"probe2\"")
            .replace("return 42", "return captured.self == captured and 42 or 0");
        std::fs::write(env.config_dir().join("init.lua"), cyclic).unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(h.reload_config().await.unwrap()["reloaded"], json!(["probe2"]), "cycles cannot be compared safely");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn retired_config_callbacks_survive_only_while_still_referenced() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let cyclic = USER_INIT
            .replace("mare.plugin(\"probe2\"", "local captured = {}; captured.self = captured; mare.plugin(\"probe2\"")
            .replace("return 42", "return captured.self == captured and 42 or 0");
        std::fs::write(env.config_dir().join("init.lua"), cyclic).unwrap();
        h.reload_config().await.unwrap();
        let old = h.kernel.config()["plugins"]["probe2"]["cb"].clone();
        exec(&h, "mare._old_config_callback = mare._cfg_probe2.cb").await;
        for _ in 0..5 {
            h.reload_config().await.unwrap();
        }
        h.lua().gc_collect().unwrap();
        let restored = mare_shared::lua::config_to_lua(h.lua(), &old).unwrap();
        let mlua::Value::Function(f) = restored else { panic!("held old callback was collected") };
        assert_eq!(f.call::<i64>(()).unwrap(), 42);
        drop(f);
        exec(&h, "mare._old_config_callback = nil").await;
        h.lua().gc_collect().unwrap();
        assert!(matches!(mare_shared::lua::config_to_lua(h.lua(), &old).unwrap(), mlua::Value::String(_)));
        let registry: mlua::Table = h.lua().named_registry_value("mare.config_fns").unwrap();
        let strong = registry
            .pairs::<mlua::Value, mlua::Value>()
            .filter(|p| matches!(p, Ok((_, mlua::Value::Function(_)))))
            .count();
        assert!(strong < 5, "old config functions accumulated: {strong}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reload_detects_changes_in_captured_table_identity() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let old = USER_INIT
            .replace("mare.plugin(\"probe2\"", "local a = {x = 1}; local b = {x = 1}; mare.plugin(\"probe2\"")
            .replace("return 42", "return a == b and 1 or 0");
        std::fs::write(env.config_dir().join("init.lua"), &old).unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 0);
        std::fs::write(env.config_dir().join("init.lua"), old.replace("local b = {x = 1}", "local b = a")).unwrap();
        let changed = h.reload_config().await.unwrap();
        assert_eq!(changed["reloaded"], json!(["probe2"]));
        assert_eq!(eval::<i64>(&h, "return mare._cfg_probe2.cb()").await, 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_modules_are_layer_scoped_reloaded_and_consistent_in_short_vm() {
    local(async {
        let env = TestEnv::new().await;
        let user = env.config_dir();
        let project = env.cwd.join(".mare");
        std::fs::create_dir_all(user.join("lua/nested")).unwrap();
        std::fs::create_dir_all(project.join("lua")).unwrap();
        std::fs::write(user.join("lua/settings.lua"), "return { value = 'user' }").unwrap();
        std::fs::write(user.join("lua/nested/init.lua"), "return { value = 'nested' }").unwrap();
        std::fs::write(project.join("lua/settings.lua"), "return { value = 'project' }").unwrap();
        std::fs::write(user.join("init.lua"), r#"local a = require('settings'); assert(a == require('settings')); mare.setup { notify = a.value, editor = require('nested').value }"#).unwrap();
        std::fs::write(project.join("init.lua"), r#"mare.setup { theme_name = require('settings').value, editor = require('nested').value }"#).unwrap();
        let untrusted = env.host().user_config(false).no_session().build().await;
        assert_eq!(untrusted.kernel.config()["notify"], "user");
        assert!(untrusted.kernel.config()["theme_name"].is_null());
        untrusted.shutdown().await;
        let h = env.host().user_config(true).no_session().build().await;
        assert_eq!(h.kernel.config()["notify"], "user");
        assert_eq!(h.kernel.config()["theme_name"], "project");
        assert_eq!(h.kernel.config()["editor"], "nested");
        let short = mare_plugin::config_load::load(&env.cwd, true).await.unwrap();
        assert_eq!(short.value["notify"], "user");
        assert_eq!(short.value["theme_name"], "project");
        let short_untrusted = mare_plugin::config_load::load(&env.cwd, false).await.unwrap();
        assert_eq!(short_untrusted.value["notify"], "user");
        assert!(short_untrusted.value["theme_name"].is_null());
        exec(&h, "package.loaded.settings = { value = 'plugin-owned' }").await;
        std::fs::write(user.join("lua/settings.lua"), "return { value = 'changed' }").unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(h.kernel.config()["notify"], "changed");
        assert_eq!(eval::<String>(&h, "return package.loaded.settings.value").await, "plugin-owned");
        std::fs::write(user.join("lua/settings.lua"), "return { broken = }").unwrap();
        let error = h.reload_config().await.unwrap_err().to_string();
        assert!(error.contains("settings.lua"), "{error}");
        assert_eq!(h.kernel.config()["notify"], "changed");
        h.shutdown().await;
    }).await
}

/// Change notices watch only what the config used: init.lua and the `lua/` modules the last
/// evaluation required, never an unrelated file under `<config>/lua`; `/reload config` updates
/// the set.
#[tokio::test]
async fn config_watch_covers_required_modules_only() {
    local(async {
        let env = TestEnv::new().await;
        let user = env.config_dir();
        std::fs::create_dir_all(user.join("lua")).unwrap();
        std::fs::write(user.join("lua/settings.lua"), "return { value = 'user' }").unwrap();
        std::fs::write(user.join("lua/scratch.lua"), "return {}").unwrap();
        std::fs::write(user.join("init.lua"), "mare.setup { notify = require('settings').value }").unwrap();
        let h = env.host().user_config(true).no_session().build().await;
        let watched =
            || async { eval::<String>(&h, "return table.concat(mare.pkg.watched(), '\\n')").await.replace('\\', "/") };
        let w = watched().await;
        assert!(w.contains("init.lua") && w.contains("lua/settings.lua"), "{w}");
        assert!(!w.contains("scratch.lua"), "unused module watched: {w}");
        std::fs::write(user.join("init.lua"), "mare.setup { notify = require('scratch').value or 'x' }").unwrap();
        h.reload_config().await.unwrap();
        let w = watched().await;
        assert!(w.contains("lua/scratch.lua") && !w.contains("settings.lua"), "{w}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_module_cycle_fails_with_a_useful_error_and_preload_fallback_works() {
    local(async {
        let env = TestEnv::new().await;
        let root = env.config_dir();
        std::fs::create_dir_all(root.join("lua")).unwrap();
        std::fs::write(root.join("init.lua"), "require('one')").unwrap();
        std::fs::write(root.join("lua/one.lua"), "return require('two')").unwrap();
        std::fs::write(root.join("lua/two.lua"), "return require('one')").unwrap();
        let err = mare_plugin::config_load::load(&env.cwd, false).await.unwrap_err().to_string();
        assert!(err.contains("config module import cycle: one"), "{err}");
        std::fs::write(root.join("init.lua"), "package.preload.local_test = function() return {value='fallback'} end; mare.setup {editor = require('local_test').value}").unwrap();
        let cfg = mare_plugin::config_load::load(&env.cwd, false).await.unwrap();
        assert_eq!(cfg.value["editor"], "fallback");
    }).await
}

#[tokio::test]
async fn unchanged_callback_using_globals_without_config_modules_does_not_reload() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let init = USER_INIT.replace("return 42", "return mare.version");
        std::fs::write(env.config_dir().join("init.lua"), init).unwrap();
        h.reload_config().await.unwrap();
        let r = h.reload_config().await.unwrap();
        assert_eq!(r["reloaded"], json!([]), "{r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn cancelled_reload_restores_previous_configuration() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let good = format!(
            "{USER_INIT}\n{}",
            r#"
            mare.on('probe/cancel', function() mare._cancel_old = (mare._cancel_old or 0) + 1 end)
            mare.keymap.set('editor', '<C-k>', function() return 'old' end)
            mare.ui.renderer('test/cancel', { id = 'old' })
        "#
        );
        std::fs::write(env.config_dir().join("init.lua"), &good).unwrap();
        h.reload_config().await.unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup { notify = 'always' }
            mare.on('probe/cancel', function() mare._cancel_new = true end)
            mare.keymap.set('editor', '<C-k>', function() return 'new' end)
            mare.ui.renderer('test/cancel', { id = 'new' })
            mare.task.sleep(5000)
        "#,
        )
        .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_millis(75), h.reload_config()).await;
        assert!(result.is_err(), "reload unexpectedly completed: {result:?}");
        assert_eq!(eval::<String>(&h, "return mare.o.notify").await, "never");
        let key: String =
            eval(&h, "local s = mare.keymap._maps['ctrl+k']; return mare.keymap.callback(s[#s].action)()").await;
        assert_eq!(key, "old");
        assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('test/cancel').id").await, "old");
        h.kernel.emit_json("probe/cancel", json!({})).await;
        assert_eq!(eval::<i64>(&h, "return mare._cancel_old").await, 1);
        assert!(!eval::<bool>(&h, "return mare._cancel_new == true").await);
        exec(&h, "mare.o.notify = 'always'").await;
        assert_eq!(h.kernel.config()["notify"], "always");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn failed_yielding_config_does_not_remove_concurrent_runtime_registrations() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup { logo = false }
            mare.keymap.set('editor', '<C-k>', 'config-only')
            mare.ui.renderer('test/config-owned', { id = 'config-only' })
            mare.on('test/config-owner', function() mare._config_event = true end)
            mare._config_test_started = true
            mare.task.sleep(300)
            error('config failure sentinel')
            "#,
        )
        .unwrap();
        let (reload, ()) = tokio::join!(h.reload_config(), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._config_test_started == true").await {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._config_test_started == true").await);
            assert!(eval::<bool>(&h, "return rawget(mare.config, 'logo') == nil").await);
            exec(
                &h,
                r#"mare.keymap.set('editor', '<C-j>', 'runtime-only')
                   mare.ui.renderer('test/runtime-owned', { id = 'runtime-only' })
                   mare.on('test/config-owner', function() mare._runtime_event = true end)"#,
            )
            .await;
        });
        assert!(reload.unwrap_err().to_string().contains("config failure sentinel"));
        assert!(eval::<bool>(&h, "return rawget(mare.config, 'logo') == nil").await);
        assert_eq!(eval::<String>(&h, "return mare.keymap._maps['ctrl+j'][1].action").await, "runtime-only");
        assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('test/runtime-owned').id").await, "runtime-only");
        assert!(eval::<bool>(&h, "return mare.ui.get_renderer('test/config-owned') == nil").await);
        h.kernel.emit_json("test/config-owner", json!({})).await;
        assert!(eval::<bool>(&h, "return mare._runtime_event == true and mare._config_event == nil").await);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn yielding_config_publishes_managed_ui_only_after_success() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let init = env.config_dir().join("init.lua");
        std::fs::write(&init, format!("{USER_INIT}\nmare.keymap.set('editor', '<C-k>', 'old')\nmare.ui.renderer('test/staged', {{id='old'}})\nmare._old_status=mare.ui.Status:children_add(function() end)")).unwrap();
        h.reload_config().await.unwrap();
        std::fs::write(&init, format!("{USER_INIT}\nmare.keymap.set('editor', '<C-k>', 'new')\nmare.ui.renderer('test/staged', {{id='new'}})\nmare._new_status=mare.ui.Status:children_add(function() end)\nmare._staged_started = true; mare.task.sleep(300)")).unwrap();
        let (result, ()) = tokio::join!(h.reload_config(), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._staged_started == true").await { break; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._staged_started == true").await);
            assert_eq!(eval::<String>(&h, "local m=mare.keymap._maps['ctrl+k']; return m[#m].action").await, "old");
            assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('test/staged').id").await, "old");
            assert!(eval::<bool>(&h, "local old,new=false,false; for _,v in ipairs(mare.ui.Status._left) do old=old or v.id==mare._old_status; new=new or v.id==mare._new_status end; return old and not new").await);
        });
        result.unwrap();
        assert_eq!(eval::<String>(&h, "local m=mare.keymap._maps['ctrl+k']; return m[#m].action").await, "new");
        assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('test/staged').id").await, "new");
        assert!(eval::<bool>(&h, "local old,new=false,false; for _,v in ipairs(mare.ui.Status._left) do old=old or v.id==mare._old_status; new=new or v.id==mare._new_status end; return not old and new").await);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn yielding_config_option_reads_stay_on_the_callers_version() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let init = env.config_dir().join("init.lua");
        std::fs::write(&init, format!("{USER_INIT}\nmare.setup {{ logo = 'compact' }}")).unwrap();
        h.reload_config().await.unwrap();
        exec(&h, "mare._old_logo_source = mare.config_sources().logo.where; mare._cached_options = mare.o; mare._cached_theme = mare.o.theme").await;
        std::fs::write(&init, format!("{USER_INIT}\n\nmare.setup {{ logo = false }}\nassert(mare.o.logo == false and mare.config.logo == false and rawget(mare, 'config').logo == false); assert(mare.config_sources().logo.where ~= mare._old_logo_source); mare._option_stage_started=true; mare.task.sleep(300); assert(mare.o.logo == false)")).unwrap();
        let (result, ()) = tokio::join!(h.reload_config(), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._option_stage_started == true").await { break; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._option_stage_started == true").await);
            assert_eq!(eval::<String>(&h, "return mare.o.logo").await, "compact");
            assert_eq!(eval::<String>(&h, "return rawget(rawget(mare, 'config'), 'logo')").await, "compact");
            assert!(eval::<bool>(&h, "return mare.config_sources().logo.where == mare._old_logo_source").await);
            assert!(eval::<bool>(&h, r#"local ok, e = pcall(function() mare.o.logo = 'changed' end); return not ok and tostring(e):find('retry afterwards', 1, true) ~= nil"#).await);
            assert!(eval::<bool>(&h, r#"local ok, e = pcall(function() mare.o.pkg.timeout = 1 end); return not ok and tostring(e):find('retry afterwards', 1, true) ~= nil"#).await);
            assert!(eval::<bool>(&h, r#"local ok, e = pcall(function() mare._cached_options.logo = 'changed' end); return not ok and tostring(e):find('retry afterwards', 1, true) ~= nil"#).await);
            assert!(eval::<bool>(&h, r#"local ok, e = pcall(function() mare._cached_theme.marker = 1 end); return not ok and tostring(e):find('retry afterwards', 1, true) ~= nil"#).await);
            assert!(eval::<bool>(&h, r#"local ok, e = pcall(function() mare.setup {logo='changed'} end); return not ok and tostring(e):find('retry afterwards', 1, true) ~= nil"#).await);
            assert!(eval::<bool>(&h, r#"local ok, e = pcall(function() mare.provider('race', {}) end); return not ok and tostring(e):find('retry afterwards', 1, true) ~= nil"#).await);
        });
        result.unwrap();
        assert!(eval::<bool>(&h, "return mare.o.logo == false").await);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn concurrent_direct_config_mutation_aborts_reload_without_losing_update() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let init = env.config_dir().join("init.lua");
        std::fs::write(&init, format!("{USER_INIT}\nmare.setup {{ theme = {{ marker = 'old' }} }}")).unwrap();
        h.reload_config().await.unwrap();
        std::fs::write(&init, format!("{USER_INIT}\nmare.setup {{ theme = {{ marker = 'new' }} }}\nmare._conflict_started=true; mare.task.sleep(300)")).unwrap();
        let (result, ()) = tokio::join!(h.reload_config(), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._conflict_started == true").await { break; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._conflict_started == true").await);
            exec(&h, "mare.config.theme.marker = 'runtime'").await;
        });
        assert!(result.unwrap_err().to_string().contains("config changed during reload"));
        assert_eq!(eval::<String>(&h, "return mare.config.theme.marker").await, "runtime");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn concurrent_cached_default_table_mutation_aborts_reload() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        exec(&h, "mare._cached_pkg_default = mare.options.pkg.default").await;
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!("{USER_INIT}\nmare._default_conflict_started=true; mare.task.sleep(300)"),
        )
        .unwrap();
        let (result, ()) = tokio::join!(h.reload_config(), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._default_conflict_started == true").await {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._default_conflict_started == true").await);
            exec(&h, "mare._cached_pkg_default.timeout = 17").await;
        });
        assert!(result.unwrap_err().to_string().contains("config changed during reload"));
        assert_eq!(eval::<i64>(&h, "return mare.o.pkg.timeout").await, 17);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_callbacks_follow_committed_config_across_later_reloads() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let init = env.config_dir().join("init.lua");
        let callback = USER_INIT.replace("return 42", "return rawget(mare, 'config').logo");
        std::fs::write(&init, format!("{callback}\nmare.setup {{logo='compact'}}")).unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(eval::<String>(&h, "return mare._cfg_probe2.cb()").await, "compact");
        std::fs::write(&init, format!("{callback}\nmare.setup {{logo='other'}}")).unwrap();
        let result = h.reload_config().await.unwrap();
        assert_eq!(result["reloaded"], json!([]), "unchanged callback: {result}");
        assert_eq!(eval::<String>(&h, "return mare._cfg_probe2.cb()").await, "other");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_modules_and_plugin_config_api_see_the_staged_config() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let cfg = env.config_dir();
        std::fs::create_dir_all(cfg.join("lua")).unwrap();
        std::fs::write(cfg.join("lua/checkview.lua"), "assert(mare.config.logo == 'compact'); return true").unwrap();
        std::fs::write(cfg.join("plugins/probe2/init.lua"), r#"return {name='probe2', config_api={check_view=function(C) assert(mare.config == C and C.logo == 'compact') end}, apply=function() end}"#).unwrap();
        std::fs::write(cfg.join("init.lua"), format!("{USER_INIT}\nmare.setup {{logo='compact'}}\nassert(require('checkview')); mare.check_view()" )).unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(h.kernel.config()["logo"], "compact");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn staged_unique_keymap_rechecks_concurrent_runtime_bindings() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let init = env.config_dir().join("init.lua");
        std::fs::write(&init, format!("{USER_INIT}\nmare.keymap.set('editor', '<C-k>', 'old')")).unwrap();
        h.reload_config().await.unwrap();
        std::fs::write(&init, format!("{USER_INIT}\nmare.keymap.set('editor', '<C-k>', 'new', {{unique=true}})\nmare._unique_started=true; mare.task.sleep(300)")).unwrap();
        let (result, ()) = tokio::join!(h.reload_config(), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._unique_started == true").await { break; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._unique_started == true").await);
            exec(&h, "mare.keymap.set('editor', '<C-k>', 'runtime')").await;
        });
        assert!(result.unwrap_err().to_string().contains("unique = true"));
        let actions: (String, String) = eval(&h, "local m=mare.keymap._maps['ctrl+k']; return m[#m-1].action,m[#m].action").await;
        assert_eq!(actions, ("old".into(), "runtime".into()));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn new_config_events_are_active_while_plugin_reload_is_waiting() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        let init = env.config_dir().join("init.lua");
        std::fs::write(
            &init,
            format!("{USER_INIT}\nmare.on('probe/stage', function() mare._old_stage_event=true end)"),
        )
        .unwrap();
        h.reload_config().await.unwrap();
        std::fs::write(
            env.config_dir().join("plugins/probe2/init.lua"),
            r#"return {name='probe2', apply=function() mare._plugin_stage_started=true; mare.task.sleep(300) end}"#,
        )
        .unwrap();
        std::fs::write(
            &init,
            format!(
                "{}\nmare.on('probe/stage', function() mare._new_stage_event=true end)",
                USER_INIT.replace("n = 1,", "n = 2,")
            ),
        )
        .unwrap();
        let (result, ()) = tokio::join!(h.reload_config(), async {
            for _ in 0..100 {
                if eval::<bool>(&h, "return mare._plugin_stage_started == true").await {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(eval::<bool>(&h, "return mare._plugin_stage_started == true").await);
            h.kernel.emit_json("probe/stage", json!({})).await;
            assert!(eval::<bool>(&h, "return mare._new_stage_event == true and mare._old_stage_event == nil").await);
        });
        result.unwrap();
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_reload_is_rejected_and_cancellation_releases_guard() {
    local(async {
        let mut env = TestEnv::new().await;
        let h = setup(&mut env).await;
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup { notify = 'always' }
            mare._reload_waiting = true
            mare.task.sleep(5000)
        "#,
        )
        .unwrap();
        let host = h.clone();
        let task = tokio::task::spawn_local(async move { host.reload_config().await });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !eval::<bool>(&h, "return mare._reload_waiting == true").await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let err = h.reload_all().await.unwrap_err().to_string();
        assert!(err.contains("reload already in progress"), "{err}");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(eval::<String>(&h, "return mare.o.notify").await, "never");
        std::fs::write(env.config_dir().join("init.lua"), USER_INIT).unwrap();
        h.reload_config().await.unwrap();
        assert_eq!(eval::<String>(&h, "return mare.o.notify").await, "never");
        h.shutdown().await;
    })
    .await
}
