//! Concurrent runtime changes while a config or plugin reload is in flight.

use super::*;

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
