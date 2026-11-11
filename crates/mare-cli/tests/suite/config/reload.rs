//! Reloading config and plugins: what reloads, failures, retries and the request lease.

use super::*;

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
