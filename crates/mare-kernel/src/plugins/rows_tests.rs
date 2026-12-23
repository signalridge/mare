//! Unit tests for `plugins/rows.rs`.

use crate::{Kernel, Origin, PluginSource};
use mlua::{Lua, Table};

fn load_plugin(k: &Kernel, name: &str, code: &'static str) {
    let src =
        PluginSource { name_hint: name.to_string(), origin: Origin::User, path: None, code: Some(code.as_bytes()) };
    let def = k.load_def(&src).unwrap();
    k.st().defs.push(def);
}

#[test]
fn plugin_rows_reuses_unchanged_config_tables_and_merges_schema_defaults() {
    let cfg = serde_json::json!({
        "plugins": {
            "with-schema": { "mode": "custom" },
            "plain": { "flag": true }
        }
    });
    let k = Kernel::new(Lua::new(), cfg).unwrap();
    load_plugin(
        &k,
        "with-schema",
        r#"return {
                name = "with-schema",
                config_schema = {
                    mode = { type = "string", default = "auto" },
                    count = { type = "integer", default = 3 },
                },
            }"#,
    );
    load_plugin(&k, "plain", r#"return { name = "plain" }"#);
    load_plugin(&k, "empty", r#"return { name = "empty" }"#);

    let rows1 = k.plugin_rows().unwrap();
    let row1: Table = rows1.get(1).unwrap();
    let row2: Table = rows1.get(2).unwrap();
    let row3: Table = rows1.get(3).unwrap();
    let c1: Table = row1.get("config").unwrap();
    let c2: Table = row2.get("config").unwrap();
    let c3: Table = row3.get("config").unwrap();
    assert_eq!(c1.get::<String>("mode").unwrap(), "custom");
    assert_eq!(c1.get::<i64>("count").unwrap(), 3);
    assert!(c2.get::<bool>("flag").unwrap());
    assert_eq!(c3.raw_len(), 0);

    let rows2 = k.plugin_rows().unwrap();
    let r1_again: Table = rows2.get(1).unwrap();
    let c1_again: Table = r1_again.get("config").unwrap();
    assert_eq!(c1.to_pointer(), c1_again.to_pointer(), "unchanged config keeps table identity");

    k.set_config(serde_json::json!({
        "plugins": {
            "with-schema": { "mode": "updated" },
            "plain": { "flag": true }
        }
    }));
    let rows3 = k.plugin_rows().unwrap();
    let r1_upd: Table = rows3.get(1).unwrap();
    let c1_upd: Table = r1_upd.get("config").unwrap();
    assert_ne!(c1.to_pointer(), c1_upd.to_pointer(), "changed config creates updated table");
    assert_eq!(c1_upd.get::<String>("mode").unwrap(), "updated");
    assert_eq!(c1_upd.get::<i64>("count").unwrap(), 3);
}

#[test]
fn plugin_rows_assigns_topological_waves_in_load_order_and_shares_empty_config() {
    let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    // Register consumers before providers: rows stay in load order while `wave` encodes
    // static `provide -> inject` layers.
    load_plugin(&k, "consumer", r#"return { name = "consumer", inject = { "svc_a", "svc_b" } }"#);
    load_plugin(&k, "mid", r#"return { name = "mid", inject = { "svc_a" }, provide = { "svc_b" } }"#);
    load_plugin(&k, "provider", r#"return { name = "provider", provide = { "svc_a" } }"#);
    load_plugin(&k, "empty_a", r#"return { name = "empty_a" }"#);
    load_plugin(&k, "empty_b", r#"return { name = "empty_b" }"#);

    let rows = k.plugin_rows().unwrap();
    let mut order = Vec::new();
    let mut waves = std::collections::HashMap::new();
    let mut configs = std::collections::HashMap::new();
    for row in rows.sequence_values::<Table>() {
        let row = row.unwrap();
        let id: String = row.get("id").unwrap();
        let wave: Option<u32> = row.get("wave").unwrap();
        let cfg: Table = row.get("config").unwrap();
        order.push(id.clone());
        waves.insert(id.clone(), wave);
        configs.insert(id, cfg.to_pointer());
    }
    assert_eq!(order, vec!["consumer", "mid", "provider", "empty_a", "empty_b"], "rows must keep load order");
    assert!(waves["provider"] < waves["mid"], "provider wave must precede mid wave: {waves:?}");
    assert!(waves["mid"] < waves["consumer"], "mid wave must precede consumer wave: {waves:?}");
    assert_eq!(
        configs["empty_a"], configs["empty_b"],
        "schema-less rows without user config must share the empty config table"
    );
}

#[test]
fn measure_apply_prim_is_omitted_unless_startup_profile_enabled() {
    let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let prims = crate::lua_env::cordis_host::prims(k.lua(), std::sync::Arc::downgrade(&k.0)).unwrap();
    assert!(
        prims.get::<mlua::Value>("measure_apply").unwrap().is_nil(),
        "measure_apply must be omitted on normal startup"
    );
    assert!(
        prims.get::<mlua::Value>("measure_third_party_apply").unwrap().is_nil(),
        "third-party plugins must not have a separate measurement wrapper"
    );
    assert!(
        matches!(prims.get::<mlua::Value>("poll_count").unwrap(), mlua::Value::Function(_)),
        "poll_count must be exposed for O(1) yield detection"
    );
    k.set_measure_apply(true);
    let prims_on = crate::lua_env::cordis_host::prims(k.lua(), std::sync::Arc::downgrade(&k.0)).unwrap();
    assert!(
        matches!(prims_on.get::<mlua::Value>("measure_apply").unwrap(), mlua::Value::Function(_)),
        "measure_apply must be installed when startup profiling is enabled on the kernel"
    );
}

#[tokio::test]
async fn kernel_start_dumps_plugin_tree_at_most_once() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let mare = k.lua().create_table().unwrap();
            let task = k.lua().create_table().unwrap();
            task.set(
                "token",
                mare_shared::lua::reg::test_sync_fn(k.lua(), |_, ()| {
                    Ok(mare_shared::lua::Token(tokio_util::sync::CancellationToken::new()))
                })
                .unwrap(),
            )
            .unwrap();
            task.set("clock", mare_shared::lua::reg::test_sync_fn(k.lua(), |_, ()| Ok(0.0_f64)).unwrap()).unwrap();
            mare.set("task", task).unwrap();
            mare.set("log", mare_shared::lua::reg::test_sync_fn(k.lua(), |_, _: mlua::MultiValue| Ok(())).unwrap())
                .unwrap();
            k.lua().globals().set("mare", mare).unwrap();
            load_plugin(&k, "alpha", "return { name = 'alpha', apply = function() end }");
            load_plugin(&k, "beta", "return { name = 'beta', inject = { 'missing_svc' }, apply = function() end }");
            let booted = k.cordis_boot().unwrap();
            let loader_fn: mlua::Function = booted.get("loader").unwrap();
            let loader: Table = mare_shared::lua::call_async(k.lua(), &loader_fn, ()).await.unwrap();
            k.lua().globals().set("_START_LOADER", loader).unwrap();
            k.lua()
                .load(
                    r#"
                        _START_DUMP_CALLS = 0
                        local orig = _START_LOADER.dump
                        _START_LOADER.dump = function(self, ...)
                            _START_DUMP_CALLS = _START_DUMP_CALLS + 1
                            return orig(self, ...)
                        end
                        "#,
                )
                .exec()
                .unwrap();

            k.start().await.unwrap();

            let calls: usize = k.lua().globals().get("_START_DUMP_CALLS").unwrap();
            assert_eq!(calls, 1, "Kernel::start() must dump the plugin tree exactly once, got {calls}");
            assert!(
                k.problems().iter().any(|p| p.contains("missing_svc")),
                "pending plugin problem must still be reported: {:?}",
                k.problems()
            );
        })
        .await;
}

#[tokio::test]
async fn measure_apply_tracks_yields_and_requires_and_prepare_changed_defs_validates_reload() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            let lua = k.lua();
            let measure = super::measure_apply_prim(lua, k.weak()).unwrap();
            lua.globals().set("measure_apply", measure).unwrap();
            lua.globals()
                .set(
                    "yield_once",
                    mare_shared::lua::reg::test_async_fn(lua, |_, ()| async move {
                        tokio::task::yield_now().await;
                        Ok(())
                    })
                    .unwrap(),
                )
                .unwrap();
            let (busy_ms, yielded, reqs, ret): (f64, bool, i64, String) = lua
                .load(
                    r#"
                        return measure_apply(function(tag)
                            yield_once()
                            package.loaded["measured_test_mod"], package.loaded["mare_lib.internal.m"] = true, true
                            return "ok:" .. tag
                        end, "v1")
                        "#,
                )
                .eval_async()
                .await
                .unwrap();
            assert!(busy_ms >= 0.0);
            assert!(yielded);
            assert_eq!(reqs, 1, "a mare_lib.internal.* part counts as part of mare_lib, not as its own module");
            assert_eq!(ret, "ok:v1");

            // prepare_changed_defs rejects a plugin that renames itself or returns a non-function apply.
            let tmp = std::env::temp_dir().join(format!("mare-rows-reload-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(&tmp).unwrap();
            let p_rename = tmp.join("ren.lua");
            let p_bad = tmp.join("badapply.lua");
            std::fs::write(&p_rename, "return { name = 'ren', apply = function() end }\n").unwrap();
            std::fs::write(&p_bad, "return { name = 'badapply', apply = function() end }\n").unwrap();

            let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
            for (name, path) in [("ren", &p_rename), ("badapply", &p_bad)] {
                let src = PluginSource {
                    name_hint: name.to_string(),
                    origin: Origin::User,
                    path: Some(path.clone()),
                    code: None,
                };
                let def = k.load_def(&src).unwrap();
                k.st().defs.push(def);
            }
            std::fs::write(&p_rename, "return { name = 'other_name', apply = function() end }\n").unwrap();
            std::fs::write(&p_bad, "return { name = 'badapply', apply = 123 }\n").unwrap();
            let errs = k.prepare_changed_defs(&["ren".into(), "badapply".into()]).await;
            let _ = std::fs::remove_dir_all(&tmp);
            assert_eq!(errs.len(), 2, "{errs:?}");
            assert!(errs[0].1.contains("renamed itself"), "{errs:?}");
            assert!(errs[1].1.contains("must be a function"), "{errs:?}");
        })
        .await;
}

#[test]
fn default_only_row_matches_json_roundtrip_and_reloads_cleanly() {
    use mlua::{Function, LuaSerdeExt, Value};
    let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let lua = k.lua();
    load_plugin(
        &k,
        "rich_defaults",
        r#"
            local function helper(x) return x + 1 end
            return {
                name = "rich_defaults",
                config_schema = {
                    flag = { type = "boolean", default = false },
                    count = { type = "integer", default = 7 },
                    empty_list = { type = "list", default = {} },
                    tags = { type = "list", default = { "a", "b" } },
                    nested = {
                        type = "object",
                        default = { b = 3 },
                        fields = {
                            a = { type = "boolean", default = false },
                            b = { type = "integer", default = 2 },
                            items = { type = "list", default = { "x" } },
                        },
                    },
                    cb = { type = "function", default = helper },
                },
                apply = function() end,
            }
            "#,
    );
    // 1. Default-only startup fast path vs explicit JSON round-trip equivalence
    let rows = k.plugin_rows().unwrap();
    let row: Table = rows.get(1).unwrap();
    let fast_cfg: Table = row.get("config").unwrap();
    let def = k.def("rich_defaults").unwrap();
    let merged = k.plugin_config_json_with(&def, None, None).unwrap();
    let roundtrip_cfg: Table = match mare_shared::lua::config_to_lua(lua, &merged).unwrap() {
        Value::Table(t) => t,
        other => panic!("expected table, got {other:?}"),
    };

    assert_eq!(fast_cfg.get::<bool>("flag").unwrap(), roundtrip_cfg.get::<bool>("flag").unwrap());
    assert!(!fast_cfg.get::<bool>("flag").unwrap());
    assert_eq!(fast_cfg.get::<i64>("count").unwrap(), roundtrip_cfg.get::<i64>("count").unwrap());
    let array_mt_ptr = lua.array_metatable().to_pointer();
    for key in ["empty_list", "tags"] {
        let f_list: Table = fast_cfg.get(key).unwrap();
        let r_list: Table = roundtrip_cfg.get(key).unwrap();
        assert_eq!(f_list.metatable().unwrap().to_pointer(), array_mt_ptr, "{key} array_metatable");
        assert_eq!(r_list.metatable().unwrap().to_pointer(), array_mt_ptr, "{key} roundtrip array_metatable");
        assert_eq!(
            f_list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>().unwrap(),
            r_list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>().unwrap(),
        );
    }
    let f_nested: Table = fast_cfg.get("nested").unwrap();
    let r_nested: Table = roundtrip_cfg.get("nested").unwrap();
    assert_eq!(f_nested.get::<bool>("a").unwrap(), r_nested.get::<bool>("a").unwrap());
    assert_eq!(f_nested.get::<i64>("b").unwrap(), r_nested.get::<i64>("b").unwrap());
    let f_items: Table = f_nested.get("items").unwrap();
    assert_eq!(f_items.metatable().unwrap().to_pointer(), array_mt_ptr);
    assert_eq!(f_items.get::<String>(1).unwrap(), "x");
    // Function default identity & behavior match round-trip
    let f_cb: Function = fast_cfg.get("cb").unwrap();
    let r_cb: Function = roundtrip_cfg.get("cb").unwrap();
    assert_eq!(f_cb.to_pointer(), r_cb.to_pointer());
    assert_eq!(f_cb.call::<i64>(41).unwrap(), 42);
    assert_eq!(r_cb.call::<i64>(41).unwrap(), 42);

    // 2. Unchanged reload reuses the exact same config table identity
    let rows2 = k.plugin_rows().unwrap();
    let fast_cfg_2: Table = rows2.get::<Table>(1).unwrap().get("config").unwrap();
    assert_eq!(fast_cfg.to_pointer(), fast_cfg_2.to_pointer());

    // 3. Reload with a user override that matches the default reuses the same table via resolve_prev_json
    k.set_config(serde_json::json!({ "plugins": { "rich_defaults": { "count": 7 } } }));
    let rows3 = k.plugin_rows().unwrap();
    let cfg3: Table = rows3.get::<Table>(1).unwrap().get("config").unwrap();
    assert_eq!(fast_cfg.to_pointer(), cfg3.to_pointer());

    // 4. Reload with a changed user override produces a fresh config table
    k.set_config(serde_json::json!({ "plugins": { "rich_defaults": { "count": 99 } } }));
    let rows4 = k.plugin_rows().unwrap();
    let cfg4: Table = rows4.get::<Table>(1).unwrap().get("config").unwrap();
    assert_ne!(fast_cfg.to_pointer(), cfg4.to_pointer());
    assert_eq!(cfg4.get::<i64>("count").unwrap(), 99);
}

#[test]
fn embedded_fingerprint_cache_matches_uncached_computation() {
    use std::hash::{Hash, Hasher};

    const EMBEDDED_CODE: &[u8] = b"return { name = 'cached_fp_builtin', apply = function() end }\n";
    let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
    let src = PluginSource {
        name_hint: "cached_fp_builtin".into(),
        origin: Origin::Builtin,
        path: None,
        code: Some(EMBEDDED_CODE),
    };
    let def = k.load_def(&src).unwrap();

    let mut expected_hasher = std::collections::hash_map::DefaultHasher::new();
    def.source.origin.as_str().hash(&mut expected_hasher);
    def.source.path.hash(&mut expected_hasher);
    Some((EMBEDDED_CODE.as_ptr() as usize, EMBEDDED_CODE.len())).hash(&mut expected_hasher);
    Kernel::hash_modules(&def, &mut expected_hasher);
    let expected = format!("{:016x}", expected_hasher.finish());

    let first = super::fingerprint(&def);
    let second = super::fingerprint(&def);
    assert_eq!(first, expected);
    assert_eq!(second, expected);
}

#[test]
fn canonical_json_string_sorts_nested_objects_and_preserves_arrays() {
    let a: serde_json::Value =
        serde_json::from_str(r#"{"z":{"b":2,"a":1},"a":[{"y":1,"x":2},{"d":4,"c":3}]}"#).unwrap();
    let b: serde_json::Value =
        serde_json::from_str(r#"{"a":[{"x":2,"y":1},{"c":3,"d":4}],"z":{"a":1,"b":2}}"#).unwrap();
    let ja = super::canonical_json_string(&a).unwrap();
    let jb = super::canonical_json_string(&b).unwrap();
    assert_eq!(ja, r#"{"a":[{"x":2,"y":1},{"c":3,"d":4}],"z":{"a":1,"b":2}}"#);
    assert_eq!(ja, jb);
    assert_eq!(super::canonical_json_string(&serde_json::json!({})).unwrap(), "{}");
}

#[test]
fn disabled_cyclic_provider_does_not_refuse_valid_alternative_provider() {
    let cfg = serde_json::json!({
        "plugins": {
            "cyc-x": { "enabled": false },
        }
    });
    let k = Kernel::new(Lua::new(), cfg).unwrap();
    load_plugin(&k, "cyc-x", r#"return { name = "cyc-x", provide = { "x" }, inject = { "y" } }"#);
    load_plugin(&k, "cyc-y", r#"return { name = "cyc-y", provide = { "y" }, inject = { "x" } }"#);
    load_plugin(&k, "alt-x", r#"return { name = "alt-x", provide = { "x" } }"#);

    let rows = k.plugin_rows().unwrap();
    let refused = k.refused_definitions().unwrap();
    assert!(k.problems().is_empty(), "disabled cyclic provider must produce no cycle problems: {:?}", k.problems());
    assert_eq!(refused.raw_len(), 0, "no plugin should be refused");
    assert_eq!(rows.raw_len(), 3);
    let row1: Table = rows.get(1).unwrap();
    let row2: Table = rows.get(2).unwrap();
    let row3: Table = rows.get(3).unwrap();
    assert_eq!(row1.get::<String>("id").unwrap(), "cyc-x");
    assert_eq!(row1.get::<Option<bool>>("disabled").unwrap(), Some(true));
    assert_eq!(row2.get::<String>("id").unwrap(), "cyc-y");
    assert_eq!(row2.get::<Option<bool>>("disabled").unwrap(), None);
    assert_eq!(row3.get::<String>("id").unwrap(), "alt-x");
    assert_eq!(row3.get::<Option<bool>>("disabled").unwrap(), None);
}
