#[test]
fn preset_choices_match_loader_presets() {
    let lua = crate::new_lua().unwrap();
    let env = crate::Env {
        cwd: std::env::temp_dir(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: serde_json::json!({}),
        args: serde_json::Value::Null,
    };
    crate::install(&lua, &env).unwrap();
    let entry: mlua::Table = mare_shared::lua::core::config::plugin_preset_entry(&lua).unwrap().unwrap();
    let choices: Vec<String> = entry.get("choices").unwrap();
    let expected: Vec<&str> = crate::loader::PLUGIN_PRESETS.to_vec();
    assert_eq!(choices.iter().map(String::as_str).collect::<Vec<_>>(), expected);
}

#[test]
fn fresh_install_config_identity_reused_once_and_cleared_on_reeval() {
    let lua = crate::new_lua().unwrap();
    let env = crate::Env {
        cwd: std::env::temp_dir(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: serde_json::json!({}),
        args: serde_json::Value::Null,
    };
    let mare = crate::install(&lua, &env).unwrap();
    let installed_cfg: mlua::Table = mare.get("config").unwrap();
    let taken = mare_shared::lua::core::config::take_fresh_install_config(&lua).unwrap().unwrap();
    assert_eq!(taken.to_pointer(), installed_cfg.to_pointer());
    assert!(mare_shared::lua::core::config::take_fresh_install_config(&lua).unwrap().is_none());

    // On an untouched fresh VM, `begin_reeval_state` must clear `fresh_install_config` on the
    // new candidate state without needing `take_fresh_install_config` first.
    let lua2 = crate::new_lua().unwrap();
    let env2 = crate::Env {
        cwd: std::env::temp_dir(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: serde_json::json!({}),
        args: serde_json::Value::Null,
    };
    crate::install(&lua2, &env2).unwrap();
    let undo = lua2.create_table().unwrap();
    let prev = mare_shared::lua::core::config::begin_reeval_state(&lua2, undo).unwrap();
    assert!(mare_shared::lua::core::config::take_fresh_install_config(&lua2).unwrap().is_none());
    // Restoring `prev` restores the untouched fresh-install table.
    mare_shared::lua::core::config::set_state(&lua2, prev).unwrap();
    assert!(mare_shared::lua::core::config::take_fresh_install_config(&lua2).unwrap().is_some());
}

#[test]
fn config_engine_caches_loaded_chunks_on_core_config() {
    let lua = crate::new_lua().unwrap();
    let env = crate::Env {
        cwd: std::env::temp_dir(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: serde_json::json!({}),
        args: serde_json::Value::Null,
    };
    let mare = crate::install(&lua, &env).unwrap();
    let cfg = mare_shared::lua::core::config::handle(&lua).unwrap();
    let api_ptr_1 = cfg.raw_get::<mlua::Function>("config_api_chunk").unwrap().to_pointer();
    let pkg_ptr_1 = cfg.raw_get::<mlua::Function>("config_packages_chunk").unwrap().to_pointer();

    let c2 = lua.create_table().unwrap();
    crate::engines::config::load_config_api(&lua, &mare, &c2).unwrap();
    crate::engines::config::load_config_packages(&lua, &mare, &c2).unwrap();
    crate::engines::config::load_config_txn(&lua, &mare).unwrap();

    let api_ptr_2 = cfg.raw_get::<mlua::Function>("config_api_chunk").unwrap().to_pointer();
    let pkg_ptr_2 = cfg.raw_get::<mlua::Function>("config_packages_chunk").unwrap().to_pointer();
    let txn_ptr_1 = cfg.raw_get::<mlua::Function>("config_txn_chunk").unwrap().to_pointer();
    crate::engines::config::load_config_txn(&lua, &mare).unwrap();
    let txn_ptr_2 = cfg.raw_get::<mlua::Function>("config_txn_chunk").unwrap().to_pointer();

    assert_eq!(api_ptr_1, api_ptr_2);
    assert_eq!(pkg_ptr_1, pkg_ptr_2);
    assert_eq!(txn_ptr_1, txn_ptr_2);
}

#[test]
fn builtin_lazy_loading_covers_env_override_typo_introspect_and_rollback() {
    let lua = crate::new_lua().unwrap();
    let env = crate::Env {
        cwd: std::env::temp_dir(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: serde_json::json!({}),
        args: serde_json::Value::Null,
    };
    let mare = crate::install(&lua, &env).unwrap();
    let cfg_tbl: mlua::Table = mare.get("config").unwrap();
    super::install_plugin_config_apis(&lua, &mare, &cfg_tbl, &std::env::temp_dir(), false, None).unwrap();

    let schemas = mare_shared::lua::core::config::ensure_plugin_schemas(&lua).unwrap();
    let defaults = mare_shared::lua::core::config::ensure_plugin_defaults(&lua).unwrap();
    let slots = mare_shared::lua::core::config::ensure_plugin_slots(&lua).unwrap();

    // Eager built-ins (`config_api` + `env` bindings): materialized immediately in debug & release.
    for eager in ["llm", "status", "tools", "user-config", "approvals"] {
        assert!(!defaults.raw_get::<mlua::Value>(eager).unwrap().is_nil(), "{eager} should be eager");
    }
    // Non-`config_api`, non-`env` built-ins stay lazy until touched (works in debug & release!).
    assert!(schemas.raw_get::<mlua::Value>("statusline").unwrap().is_nil());
    assert!(defaults.raw_get::<mlua::Value>("statusline").unwrap().is_nil());
    assert!(schemas.raw_get::<mlua::Value>("compact").unwrap().is_nil());

    // Single-source `plugin_env_bindings` discovers `MARE_APPROVAL_POLICY` without loading lazy built-ins.
    let bindings = mare_shared::lua::core::config::plugin_env_bindings(&lua).unwrap();
    assert!(bindings.iter().any(|b| b.env_var == "MARE_APPROVAL_POLICY"), "{bindings:?}");
    assert!(schemas.raw_get::<mlua::Value>("statusline").unwrap().is_nil());

    // Single-key `__index`: configuring `statusline` materializes only `statusline`, leaving `compact` lazy.
    lua.load(r#"mare.plugin("statusline", { bogus_key = true })"#).exec().unwrap();
    assert!(!schemas.raw_get::<mlua::Value>("statusline").unwrap().is_nil());
    assert!(schemas.raw_get::<mlua::Value>("compact").unwrap().is_nil());
    let warnings = mare_shared::lua::core::config::warnings(&lua).unwrap();
    assert!(warnings.iter().any(|w| w.contains("statusline") && w.contains("bogus_key")), "{warnings:?}");

    // Typo suggestion (`did you mean`) triggers `__pairs` and suggests the lazy built-in `compact`.
    lua.load(r#"mare.plugin("compct", {})"#).exec().unwrap();
    let warnings = mare_shared::lua::core::config::warnings(&lua).unwrap();
    assert!(warnings.iter().any(|w| w.contains("compct") && w.contains("compact")), "{warnings:?}");

    // `/config` introspection (`config_declared` + `config_describe`) sees lazy built-ins and their schemas.
    let declared: Vec<String> = lua.load("return mare.config_declared()").eval().unwrap();
    assert!(declared.contains(&"plugins.compact.enabled".to_string()));
    assert!(declared.contains(&"plugins.statusline.enabled".to_string()));
    let described: mlua::Table = lua
        .load(r#"return mare.config_describe({ "plugins.compact.enabled", "plugins.approvals.policy" })"#)
        .eval()
        .unwrap();
    assert!(described.get::<mlua::Table>("plugins.compact.enabled").is_ok());
    assert!(described.get::<mlua::Table>("plugins.approvals.policy").is_ok());

    // Staged `/reload config` + higher-origin replacement + rollback restores prior state cleanly.
    let undo = lua.create_table().unwrap();
    let prev = mare_shared::lua::core::config::begin_reeval_state(&lua, undo).unwrap();
    let staged_cfg = lua.create_table().unwrap();
    let staged_view = lua.create_table().unwrap();
    staged_view.raw_set("config", staged_cfg.clone()).unwrap();
    super::install_plugin_config_apis(&lua, &mare, &staged_cfg, &std::env::temp_dir(), false, Some(&staged_view))
        .unwrap();
    let override_src = mare_kernel::PluginSource {
        name_hint: "compact".into(),
        origin: mare_kernel::Origin::Package,
        path: None,
        code: Some(
            br#"return {
                    name = "compact",
                    config_schema = { custom_flag = { type = "boolean", default = true } },
                    apply = function() end,
                }"#,
        ),
    };
    super::declare_plugins(&lua, vec![override_src], Some(&staged_view)).unwrap();
    let staged_slots = mare_shared::lua::core::config::ensure_plugin_slots(&lua).unwrap();
    let staged_defaults = mare_shared::lua::core::config::ensure_plugin_defaults(&lua).unwrap();
    assert_eq!(staged_slots.get::<mlua::Table>("compact").unwrap().get::<String>("origin").unwrap(), "package");
    assert!(staged_defaults.raw_get::<mlua::Table>("compact").unwrap().get::<bool>("custom_flag").unwrap());

    // Rollback swaps back to `prev`: `compact` slot is builtin again and custom_flag is gone.
    mare_shared::lua::core::config::set_state(&lua, prev).unwrap();
    assert_eq!(slots.get::<mlua::Table>("compact").unwrap().get::<String>("origin").unwrap(), "builtin");
    assert!(defaults.get::<mlua::Table>("compact").unwrap().get::<mlua::Value>("custom_flag").unwrap().is_nil());
}

#[test]
fn reload_config_lazy_registry_does_not_leak_tables_or_views() {
    let lua = crate::new_lua().unwrap();
    let env = crate::Env {
        cwd: std::env::temp_dir(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: serde_json::json!({}),
        args: serde_json::Value::Null,
    };
    let mare = crate::install(&lua, &env).unwrap();

    // Track every reload cycle's `plugin_schemas`, `plugin_defaults`, `plugin_slots`,
    // `lazy_builtins` userdata, and staged `config_view` in a weak-valued Lua table.
    let weak: mlua::Table = lua.load("return setmetatable({}, { __mode = 'v' })").eval().unwrap();
    let mut mem_after_warmup = 0.0f64;

    for iter in 0..20 {
        let undo = lua.create_table().unwrap();
        let _prev = mare_shared::lua::core::config::begin_reeval_state(&lua, undo).unwrap();
        let staged_cfg = lua.create_table().unwrap();
        let staged_view = lua.create_table().unwrap();
        staged_view.raw_set("config", staged_cfg.clone()).unwrap();
        super::install_plugin_config_apis(&lua, &mare, &staged_cfg, &std::env::temp_dir(), false, Some(&staged_view))
            .unwrap();

        // Touch one lazy built-in in half the reloads to exercise `__index` materialization too.
        if iter % 2 == 0 {
            let s = mare_shared::lua::core::config::ensure_plugin_schemas(&lua).unwrap();
            let _ = s.get::<mlua::Value>("statusline").unwrap();
        }

        // Commit the reload (matches `reevaluate_config`, releasing the previous cycle's undo list).
        mare_shared::lua::core::config::set_api_undo(&lua, mlua::Value::Nil).unwrap();

        // Record the previous cycle's replaced state objects (everything except the final active state).
        if iter < 19 {
            let st = mare_shared::lua::core::config::state(&lua).unwrap();
            weak.raw_set(format!("schemas_{iter}"), st.raw_get::<mlua::Value>("plugin_schemas").unwrap()).unwrap();
            weak.raw_set(format!("defaults_{iter}"), st.raw_get::<mlua::Value>("plugin_defaults").unwrap()).unwrap();
            weak.raw_set(format!("slots_{iter}"), st.raw_get::<mlua::Value>("plugin_slots").unwrap()).unwrap();
            weak.raw_set(format!("lazy_{iter}"), st.raw_get::<mlua::Value>("lazy_builtins").unwrap()).unwrap();
            weak.raw_set(format!("view_{iter}"), staged_view).unwrap();
        }
        if iter == 2 {
            lua.gc_collect().unwrap();
            lua.gc_collect().unwrap();
            mem_after_warmup = lua.load("return collectgarbage('count')").eval::<f64>().unwrap();
        }
    }

    // Two full GC cycles must collect every superseded reload's tables, userdata, and staged views.
    lua.gc_collect().unwrap();
    lua.gc_collect().unwrap();
    let remaining: Vec<String> = weak.pairs::<String, mlua::Value>().filter_map(|kv| kv.ok().map(|(k, _)| k)).collect();
    assert!(remaining.is_empty(), "leaked reload objects remained alive after GC: {remaining:?}");

    let mem_after_20: f64 = lua.load("return collectgarbage('count')").eval().unwrap();
    assert!(
        mem_after_20 < mem_after_warmup + 256.0,
        "Lua heap grew across 20 reloads: warmup={mem_after_warmup:.1}KB, after_20={mem_after_20:.1}KB"
    );
}
