//! Configuration conventions:
//! - Presets as data + single resolver (`mare.config_resolve_preset`, `ui.working`, `permissions`, `plugins.preset`).
//! - Schema `env`, `choices_from`, `nullable` + plugin option env layer (`MARE_APPROVAL_POLICY`).
//! - `ui.working` default back to `combined`/`ember`.
//! - `lua_memory_mb` is `invocation_only = true`; `slow_callback_ms` defaults to 1000 ms (1 s).
//! - Per-plugin generated LuaLS definitions (`types/mare/plugin_options.gen.lua`).

use crate::common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn presets_as_data_single_resolver_works_for_ui_working_permissions_and_plugins() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup {
              model = "faux/echo",
              ui = {
                working = {
                  presets = {
                    dusk = { like = "mare", glyph = "sail" },
                  },
                  preset = "dusk",
                },
              },
            }
            mare.plugin("permissions", {
              presets = {
                ci = { like = "read-only", label = "CI" },
              },
              preset = "ci",
            })
            "#,
        )
        .unwrap();
        let h = env.host().user_config(true).no_session().build().await;

        let warnings: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        assert!(warnings.is_empty(), "valid custom presets must not warn: {warnings:?}");

        // Single public preset resolver: defaults < inherited preset < explicit overrides; detects cycles.
        let (resolved_glyph, resolved_label, cycle_err, unknown_err, default_working): (
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"
            local res, err = mare.config_resolve_preset({
              defaults = { a = 1, b = 2, c = 3 },
              presets = {
                base = { a = 10, b = 20 },
                child = { like = "base", b = 200 },
              },
            }, { preset = "child", c = 300 })
            assert(err == nil and res.a == 10 and res.b == 200 and res.c == 300, tostring(err))

            local _, cyc = mare.config_resolve_preset({
              defaults = {},
              presets = { x = { like = "y" }, y = { like = "x" } },
            }, { preset = "x" })

            local _, unk = mare.config_resolve_preset({
              defaults = {},
              presets = { combined = { glyph = "swell" } },
            }, { preset = "combnd" })

            local W = require("ui.working")
            local custom = W.resolve()
            local def = W.resolve({ ui = {} })
            return custom.glyph, custom.label, tostring(cyc or ""), tostring(unk or ""), def.glyph .. "/" .. def.label
            "#,
        )
        .await;
        assert_eq!(resolved_glyph, "sail");
        assert_eq!(resolved_label, "foam");
        assert!(cycle_err.contains("cycle"), "expected cycle error, got: {cycle_err}");
        assert!(unknown_err.contains("did you mean") && unknown_err.contains("combined"), "{unknown_err}");
        assert_eq!(default_working, "ember/glint", "default ui.working must be combined/ember");

        // Unknown permissions preset is caught by schema `choices_from = "presets"` with did-you-mean.
        let validate = mare_shared::lua::core::config::validate_options_fn(h.lua()).unwrap();
        let bad_perm =
            mare_shared::lua::json_to_lua(h.lua(), &json!({ "plugins": { "permissions": { "preset": "read-onl" } } }))
                .unwrap();
        let problems = validate.call::<Vec<String>>(bad_perm).unwrap().join("\n");
        assert!(
            problems.contains("read-onl") && problems.contains("read-only"),
            "permissions.preset must validate against presets with did-you-mean: {problems}"
        );

        h.shutdown().await;
    })
    .await
}

const SCHEMA_PROBE_PLUGIN: &str = r#"
return {
  name = "cfg2_probe",
  contracts = {
    test = {
      owner = "cfg2_probe",
      events = {
        ["cfg2-probe"] = { doc = "probe cfg2 schema values", mode = "bail", expose = "process" },
      },
    },
  },
  config_schema = {
    endpoint = {
      type = "string",
      env = "MARE_CFG2_PROBE_ENDPOINT",
      default = "default-ep",
      desc = "Endpoint settable via env.",
    },
    optional_tag = {
      type = "string",
      nullable = true,
      desc = "Nullable string tag.",
    },
    strict_tag = {
      type = "string",
      desc = "Non-nullable string tag.",
    },
    mode = {
      type = "string",
      default = "fast",
      choices = { "fast", "safe" },
      choices_from = "modes",
      desc = "Selected mode from built-ins or modes map.",
    },
    modes = {
      type = "map",
      default = {},
      desc = "Custom modes.",
    },
  },
  apply = function(ctx, cfg)
    ctx:on("test/cfg2-probe", function()
      return { endpoint = cfg.endpoint, optional_tag = cfg.optional_tag, mode = cfg.mode }
    end)
  end,
}
"#;

#[tokio::test]
async fn schema_env_choices_from_nullable_and_mare_approval_policy() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(env.config_dir().join("plugins/cfg2_probe.lua"), SCHEMA_PROBE_PLUGIN).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup { model = "faux/echo" }
            mare.plugin("approvals", { policy = "ask" })
            mare.plugin("cfg2_probe", {
              endpoint = "from-init",
              optional_tag = mare.json.null,
              modes = { turbo = { speed = 10 } },
              mode = "turbo",
            })
            "#,
        )
        .unwrap();
        env.set_var("MARE_APPROVAL_POLICY", "never");
        env.set_var("MARE_CFG2_PROBE_ENDPOINT", "from-env");

        let h = env.host().user_config(true).no_session().build().await;
        expose(&h);

        let warnings: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        assert!(warnings.is_empty(), "valid env/nullable/choices_from must not warn: {warnings:?}");

        // MARE_APPROVAL_POLICY overrides init.lua and records its env source.
        let (policy, policy_src, probe_json): (String, String, String) = eval(
            &h,
            r#"
            local ap = C.cordis:get("approvals")
            local src = mare.config_sources()["plugins.approvals.policy"]
            return tostring(ap:policy()), src and src.layer or "<none>", mare.json.encode(C.cordis:bail("test/cfg2-probe"))
            "#,
        )
        .await;
        assert_eq!(policy, "never", "MARE_APPROVAL_POLICY must override init.lua");
        assert_eq!(policy_src, "env MARE_APPROVAL_POLICY");
        let probe: Value = serde_json::from_str(&probe_json).unwrap();
        assert_eq!(probe["endpoint"], "from-env", "schema `env` must apply to plugin options: {probe}");
        assert_eq!(probe["mode"], "turbo", "choices_from must accept sibling map key: {probe}");

        // nullable vs non-nullable validation and choices_from rejection.
        let validate = mare_shared::lua::core::config::validate_options_fn(h.lua()).unwrap();
        let null_ok = mare_shared::lua::json_to_lua_with_null(
            h.lua(),
            &json!({ "plugins": { "cfg2_probe": { "optional_tag": null } } }),
        )
        .unwrap();
        assert!(validate.call::<Vec<String>>(null_ok).unwrap().is_empty(), "nullable = true must allow null");

        let null_bad = mare_shared::lua::json_to_lua_with_null(
            h.lua(),
            &json!({ "plugins": { "cfg2_probe": { "strict_tag": null } } }),
        )
        .unwrap();
        let strict_probs = validate.call::<Vec<String>>(null_bad).unwrap();
        assert!(!strict_probs.is_empty(), "non-nullable option must reject null");

        let bad_mode = mare_shared::lua::json_to_lua(
            h.lua(),
            &json!({ "plugins": { "cfg2_probe": { "mode": "turb" } } }),
        )
        .unwrap();
        let mode_probs = validate.call::<Vec<String>>(bad_mode).unwrap().join("\n");
        assert!(
            mode_probs.contains("turb") && mode_probs.contains("turbo"),
            "choices_from must reject unknown choice with did-you-mean: {mode_probs}"
        );

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn lua_memory_mb_is_invocation_only_and_slow_callback_defaults_to_1s() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', lua_memory_mb = 32 }\n",
        )
        .unwrap();
        let h = env.host().user_config(true).no_session().build().await;
        let (inv_only, slow_default, warnings): (bool, f64, Vec<String>) = eval(
            &h,
            "return mare.options.lua_memory_mb.invocation_only == true, mare.o.slow_callback_ms, mare.config_warnings()",
        )
        .await;
        assert!(inv_only, "lua_memory_mb must be marked invocation_only = true");
        assert_eq!(slow_default, 1000.0, "slow_callback_ms default warning threshold must be 1000 ms (1 s)");
        assert!(
            warnings.iter().any(|w| w.contains("lua_memory_mb only takes effect via --set or MARE_LUA_MEMORY_MB")),
            "setting lua_memory_mb in init.lua must warn as invocation-only: {warnings:?}"
        );

        let plugin_luals = mare_plugin::types_texts()
            .into_iter()
            .find(|(name, _)| *name == "mare/plugin_options.gen.lua")
            .map(|(_, body)| body)
            .expect("mare/plugin_options.gen.lua must be generated and embedded");
        assert!(
            plugin_luals.contains("mare.PluginOpts.Approvals")
                && plugin_luals.contains("MARE_APPROVAL_POLICY")
                && plugin_luals.contains("mare.PluginOpts.Permissions"),
            "plugin_options.gen.lua must declare per-plugin option classes"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn malformed_mare_approval_policy_json_fails_approvals_startup() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
        // Truncated JSON starting with `{`: must trigger `on_invalid = "fail"` instead of silently falling back to "ask".
        env.set_var("MARE_APPROVAL_POLICY", r#"{"mode":"granular","categories":{"tool":false}"#);

        let h = mare_host::Host::new(env.host().user_config(true).no_session().opts).await.unwrap();
        expose(&h);
        let problems = h.kernel.problems().join("\n");
        let failed: Option<String> = mare_shared::lua::core::config::plugin_failed(h.lua())
            .ok()
            .flatten()
            .and_then(|t| t.get::<Option<String>>("approvals").ok().flatten());
        let approvals_started: bool = eval(&h, "return C.cordis:get('approvals') ~= nil").await;
        assert!(
            !approvals_started,
            "approvals must refuse to start on malformed MARE_APPROVAL_POLICY JSON; problems={problems}"
        );
        assert!(
            failed.as_deref().is_some_and(|s| s.contains("MARE_APPROVAL_POLICY")),
            "plugin_failed.approvals must record MARE_APPROVAL_POLICY parse failure: {failed:?}"
        );
        assert!(
            problems.contains("MARE_APPROVAL_POLICY")
                && problems.contains("essential service `approvals` has no provider"),
            "host startup problems must report malformed MARE_APPROVAL_POLICY and missing essential service: {problems}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn union_override_via_env_cli_and_config_load_does_not_leak_lower_layer_categories() {
    local(async {
        let init_src = r#"
            mare.setup { model = "faux/echo" }
            mare.plugin("approvals", {
              policy = { mode = "granular", categories = { tool = true, network = true } },
            })
            "#;

        // 1) `mare_plugin::config_load::load_files` with env granular policy must replace union whole.
        {
            let mut env = TestEnv::new().await;
            std::fs::create_dir_all(env.config_dir()).unwrap();
            let init_path = env.config_dir().join("init.lua");
            std::fs::write(&init_path, init_src).unwrap();
            env.set_var("MARE_APPROVAL_POLICY", r#"{"mode":"granular","categories":{"tool":false}}"#);
            let loaded =
                mare_plugin::config_load::load_files(&env.cwd, std::slice::from_ref(&init_path)).await.unwrap();
            let cats = &loaded.value["plugins"]["approvals"]["policy"]["categories"];
            assert_eq!(cats["tool"], json!(false), "env category must apply: {loaded:?}");
            assert!(
                cats.get("network").is_none(),
                "lower-layer category `network=true` must NOT leak through config_load merge: {cats}"
            );
        }

        // 2) Host CLI `--set` layer with granular policy must also replace union whole (not merge_json).
        {
            let env = TestEnv::new().await;
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(env.config_dir().join("init.lua"), init_src).unwrap();
            let h = env
                .host()
                .user_config(true)
                .no_session()
                .config(json!({
                    "plugins": {
                        "approvals": {
                            "policy": { "mode": "granular", "categories": { "tool": false } }
                        }
                    }
                }))
                .build()
                .await;
            expose(&h);
            let policy_json: String = eval(&h, "return mare.json.encode(C.cordis:get('approvals'):policy())").await;
            let policy: Value = serde_json::from_str(&policy_json).unwrap();
            assert_eq!(policy["categories"]["tool"], json!(false), "{policy}");
            assert!(
                policy["categories"].get("network").is_none(),
                "lower-layer category `network=true` must NOT leak through CLI merge: {policy}"
            );
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn config_describe_preserves_env_source_for_dotted_overrides_and_clears_stale_child_leaves() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup { model = "faux/echo" }
            mare.plugin("approvals", {
              policy = { mode = "granular", categories = { tool = true, network = true } },
            })
            "#,
        )
        .unwrap();
        env.set_var("MARE_APPROVAL_POLICY", "never");

        let h = env.host().user_config(true).no_session().build().await;
        expose(&h);

        let (described_layer, stale_mode, stale_cat): (String, bool, bool) = eval(
            &h,
            r#"
            local desc = mare.config_describe(
              { "plugins.approvals.policy" },
              { overrides = { ["plugins.approvals.policy"] = "never" } }
            )
            local src = desc["plugins.approvals.policy"].source
            local all_sources = mare.config_sources()
            return src and src.layer or "<none>",
              all_sources["plugins.approvals.policy.mode"] ~= nil,
              all_sources["plugins.approvals.policy.categories.tool"] ~= nil
            "#,
        )
        .await;
        assert_eq!(
            described_layer, "env MARE_APPROVAL_POLICY",
            "config_describe must preserve env source when dotted override matches config"
        );
        assert!(!stale_mode, "stale child source `plugins.approvals.policy.mode` must be cleared");
        assert!(!stale_cat, "stale child source `plugins.approvals.policy.categories.tool` must be cleared");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn permissions_preset_like_chain_inherits_sandbox_constraints() {
    local(async {
        let env = TestEnv::new().await;
        let extra_dir = env.cwd.join("sub_writable");
        std::fs::create_dir_all(&extra_dir).unwrap();
        // Use an existing file so deny_read resolves on every platform (missing paths such as
        // `/etc/shadow` on macOS/Windows stay unresolved and fail-closed on spill writes).
        let denied_file = env.cwd.join("denied_secret.txt");
        std::fs::write(&denied_file, "secret").unwrap();
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                r#"
                mare.setup {{ model = "faux/echo" }}
                mare.plugin("permissions", {{
                  presets = {{
                    auto = {{ network = false }},
                    restricted = {{ like = "auto", deny_read = {{ {:?} }} }},
                    sub_task = {{ like = "restricted", writable = {{ {:?} }} }},
                  }},
                  preset = "sub_task",
                }})
                "#,
                denied_file.to_string_lossy(),
                extra_dir.to_string_lossy()
            ),
        )
        .unwrap();
        let h = env.host().user_config(true).no_session().build().await;
        let spec_json: String = eval(&h, "return mare.json.encode(mare.proc.sandbox.current() or {})").await;
        let spec: Value = serde_json::from_str(&spec_json).unwrap();
        assert_eq!(
            spec["network"],
            json!(false),
            "sub_task must inherit `network = false` from overridden built-in `auto` through `like` chain: {spec}"
        );
        let denied_str = denied_file.to_string_lossy().into_owned();
        let deny_read = spec["deny_read"].as_array().cloned().unwrap_or_default();
        assert!(
            deny_read.iter().any(|v| v.as_str() == Some(denied_str.as_str())),
            "sub_task must inherit `deny_read` from `restricted` through `like` chain: {spec}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn shared_validator_rejects_non_finite_numbers_across_startup_and_runtime() {
    local(async {
        // 1. Startup config evaluation: non-finite values warn and are dropped (both `mare.setup`
        // and `mare.o` dot-path writes) so defaults and previous valid values stay intact.
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/num_probe.lua"),
            r#"
            return {
                name = "num_probe",
                config_schema = {
                    plain_num = { type = "number", default = 1.5 },
                    bounded_num = { type = "number", min = 0, max = 1, default = 0.5 },
                    plain_int = { type = "integer", default = 7 },
                    combo_num = { type = { "number", "string" }, default = "auto" },
                    num_list = { type = "list", items = { type = "number" }, default = { 1, 2 } },
                    num_map = { type = "map", values = { type = "number" }, default = { a = 1 } },
                    nested_obj = {
                        type = "object",
                        fields = {
                            timeout = { type = "number", min = 1, default = 10 },
                            count = { type = "integer", default = 2 },
                        },
                        default = { timeout = 10, count = 2 },
                    },
                    either = {
                        type = "union",
                        variants = {
                            { type = "number" },
                            { type = "string" },
                        },
                        default = "ok",
                    },
                },
                apply = function() end,
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup {
                model = "faux/echo",
                ui = {
                    working = { interval_ms = 0/0, text_throttle_ms = math.huge },
                },
            }
            mare.plugin("ui", {
                widget_area_ratio = 0/0,
                preview_lines = math.huge,
                double_esc_ms = -math.huge,
                diff_fold_lines = 0/0,
            })
            mare.plugin("llm", {
                retries = math.huge,
            })
            -- Startup dot-path writes: set valid values first, then attempt invalid non-finite
            -- overwrites; previous valid values and line provenance must stay intact.
            mare.o.terminal.probe.enabled = false
            mare.o.ui.working.interval_ms = 25
            mare.o.ui.working.interval_ms = math.huge
            mare.o.ui.working.sep = "bullet"
            mare.o.plugins.ui.widget_area_ratio = 0.4
            mare.o.plugins.ui.widget_area_ratio = 0/0
            mare.o.plugins.llm.retries = 3
            mare.o.plugins.llm.retries = math.huge
            mare.o.plugins.timeout = 45
            mare.o.plugins.timeout = math.huge
            mare.o.plugins.concurrency = 6
            mare.o.plugins.concurrency = math.huge
            mare.plugin("num_probe", {
                plain_num = 2,
                combo_num = "custom_combo",
                either = "custom_either",
                num_list = { 5, 6 },
                nested_obj = { timeout = 12, count = 3 },
            })
            mare.o.plugins.num_probe = math.huge
            mare.plugin("num_probe", math.huge)
            -- Composite/union startup snapshot strips invalid leaves while keeping non-default baselines.
            mare.setup {
                plugins = {
                    num_probe = {
                        plain_num = 2,
                        combo_num = 0/0,
                        either = math.huge,
                        num_list = { 1, 0/0 },
                        num_map = { keep = 2.5, k = math.huge },
                        nested_obj = { timeout = 0/0, count = 4 },
                    },
                },
            }
            "#,
        )
        .unwrap();
        let h = env.host().user_config(true).no_session().build().await;
        expose(&h);
        let validate = mare_shared::lua::core::config::validate_options_fn(h.lua()).unwrap();
        global(&h, "VALIDATE", validate);
        let (snap_json, warnings): (String, Vec<String>) = eval(
            &h,
            r#"
            local opt = C.cordis:get("options")
            local got = opt:get({
                "plugins.ui.widget_area_ratio",
                "plugins.ui.preview_lines",
                "plugins.llm.retries",
                "plugins.num_probe.plain_num",
                "plugins.num_probe.combo_num",
                "plugins.num_probe.either",
                "plugins.num_probe.num_list",
                "plugins.num_probe.num_map",
                "plugins.num_probe.nested_obj",
            })
            local snap_ok = got["plugins.num_probe.plain_num"] == 2
                and got["plugins.num_probe.combo_num"] == "custom_combo"
                and got["plugins.num_probe.either"] == "custom_either"
                and type(got["plugins.num_probe.num_list"]) == "table"
                and #got["plugins.num_probe.num_list"] == 2
                and got["plugins.num_probe.num_list"][1] == 5
                and got["plugins.num_probe.num_list"][2] == 6
                and type(got["plugins.num_probe.num_map"]) == "table"
                and got["plugins.num_probe.num_map"].keep == 2.5
                and got["plugins.num_probe.num_map"].k == nil
                and type(got["plugins.num_probe.nested_obj"]) == "table"
                and got["plugins.num_probe.nested_obj"].timeout == 12
                and got["plugins.num_probe.nested_obj"].count == 4
            local srcs = mare.config_sources()
            local isrc = srcs["ui.working.interval_ms"] and srcs["ui.working.interval_ms"].where or ""
            local rsrc = srcs["plugins.ui.widget_area_ratio"] and srcs["plugins.ui.widget_area_ratio"].where or ""
            return mare.json.encode({
                ratio = got["plugins.ui.widget_area_ratio"],
                preview = got["plugins.ui.preview_lines"],
                retries = got["plugins.llm.retries"],
                working_interval = mare.o.ui.working.interval_ms,
                working_sep = mare.o.ui.working.sep,
                probe_enabled = mare.o.terminal.probe.enabled,
                pkg_timeout = mare.o.plugins.timeout,
                pkg_concurrency = mare.o.plugins.concurrency,
                interval_src = isrc,
                ratio_src = rsrc,
                num_probe_snap = snap_ok and "OK" or got,
            }), mare.config_warnings()
            "#,
        )
        .await;
        let snap: Value = serde_json::from_str(&snap_json).unwrap();
        assert_eq!(snap["ratio"], json!(0.4), "non-finite startup dot-path write must preserve 0.4: {warnings:?}");
        assert_eq!(snap["preview"], json!(2), "non-finite startup preview_lines must fall back to default: {warnings:?}");
        assert_eq!(snap["retries"], json!(3), "non-finite startup dot-path write must preserve 3: {warnings:?}");
        assert_eq!(
            snap["probe_enabled"],
            json!(false),
            "valid boolean `false` startup dot-path write must not be dropped: {warnings:?}"
        );
        assert_eq!(snap["pkg_timeout"], json!(45), "non-finite mare.o.plugins.timeout must preserve 45: {warnings:?}");
        assert_eq!(snap["pkg_concurrency"], json!(6), "non-finite mare.o.plugins.concurrency must preserve 6: {warnings:?}");
        assert_eq!(snap["working_interval"], json!(25), "non-finite mare.o.ui.working.interval_ms must preserve 25");
        let interval_src = snap["interval_src"].as_str().unwrap_or("");
        let ratio_src = snap["ratio_src"].as_str().unwrap_or("");
        assert!(
            interval_src.ends_with("init.lua:20"),
            "rejected startup dot-path write must preserve valid write line provenance (`init.lua:20`): {interval_src}"
        );
        assert!(
            ratio_src.ends_with("init.lua:23"),
            "rejected startup dot-path write must preserve valid write line provenance (`init.lua:23`): {ratio_src}"
        );
        assert_eq!(
            snap["num_probe_snap"],
            json!("OK"),
            "startup whole-plugin non-table write & composite/union sanitization must preserve clean snapshot: warnings={warnings:?}"
        );
        assert_eq!(snap["working_sep"], json!("bullet"));
        assert!(
            warnings.len() >= 14,
            "startup must emit warnings for every non-finite option: {warnings:?}"
        );

        // 2. Shared validator & runtime writes: reject NaN, +inf, -inf across all 7 schema shapes
        // (`number`, `integer`, `{"number","string"}`, `list`, `map`, `object`, `union`), accept
        // valid finite values, and leave committed values untouched on failure.
        let (validation_failures, valid_failures, runtime_failures, committed_ok): (
            Vec<String>,
            Vec<String>,
            Vec<String>,
            bool,
        ) = eval(
            &h,
            r#"
            local validate = VALIDATE
            local failures = {}
            local non_finite = {
                { "nan", 0/0 },
                { "+inf", math.huge },
                { "-inf", -math.huge },
            }
            local matrix = {
                { "plain_num", function(v) return { plugins = { num_probe = { plain_num = v } } } end },
                { "bounded_num", function(v) return { plugins = { num_probe = { bounded_num = v } } } end },
                { "plain_int", function(v) return { plugins = { num_probe = { plain_int = v } } } end },
                { "combo_num", function(v) return { plugins = { num_probe = { combo_num = v } } } end },
                { "num_list", function(v) return { plugins = { num_probe = { num_list = { 1, v } } } } end },
                { "num_map", function(v) return { plugins = { num_probe = { num_map = { k = v } } } } end },
                { "nested_obj", function(v) return { plugins = { num_probe = { nested_obj = { timeout = v, count = 2 } } } } end },
                { "either", function(v) return { plugins = { num_probe = { either = v } } } end },
            }
            for _, entry in ipairs(matrix) do
                for _, nf in ipairs(non_finite) do
                    local probs = validate(entry[2](nf[2]))
                    local joined = type(probs) == "table" and table.concat(probs, "; ") or ""
                    if #probs == 0 or not joined:find(entry[1], 1, true) then
                        failures[#failures + 1] = entry[1] .. " (" .. nf[1] .. "): " .. joined
                    end
                end
            end
            local extra_cases = {
                { "diff_fold_lines", { plugins = { ui = { diff_fold_lines = 0/0 } } } },
                { "thresholds", { plugins = { ["repeat-guard"] = { thresholds = { 3, math.huge } } } } },
                { "ui.working.interval_ms", { ui = { working = { interval_ms = math.huge } } } },
                { "ui.working.text_throttle_ms", { ui = { working = { text_throttle_ms = 0/0 } } } },
                { "ui.working.frames.ms", { ui = { working = { frames = { frames = { "." }, ms = math.huge } } } } },
                { "ui.layout.regions.editor.max_height", { ui = { layout = { regions = { editor = { max_height = math.huge } } } } } },
                { "plugins.timeout", { plugins = { timeout = math.huge } } },
                { "plugins.concurrency", { plugins = { concurrency = 0/0 } } },
                { "num_probe", { plugins = { num_probe = math.huge } } },
            }
            for _, c in ipairs(extra_cases) do
                local probs = validate(c[2])
                local joined = type(probs) == "table" and table.concat(probs, "; ") or ""
                if #probs == 0 or not joined:find(c[1], 1, true) then
                    failures[#failures + 1] = c[1] .. ": " .. joined
                end
            end

            -- Valid finite values across all 7 custom plugin shapes must pass with 0 problems.
            local valid_probs = validate({
                plugins = {
                    num_probe = {
                        plain_num = 2.5,
                        bounded_num = 0.75,
                        plain_int = 9,
                        combo_num = 42,
                        num_list = { 1, 2.5 },
                        num_map = { k = 3.25 },
                        nested_obj = { timeout = 15, count = 4 },
                        either = 12.5,
                    },
                },
            })

            -- Seed valid baseline values for runtime immutability assertions.
            mare.o.ui.working.interval_ms = 50
            mare.o.ui.working.frames = { frames = { "*" }, ms = 120 }
            mare.o.ui = { working = { interval_ms = 50, frames = { frames = { "*" }, ms = 120 } }, layout = { regions = { editor = { max_height = 6 } } } }
            mare.plugin("num_probe", {
                plain_num = 2.5,
                num_map = { k = 3.25 },
                nested_obj = { timeout = 15, count = 4 },
            })

            local rt_failures = {}
            local rt_ops = {
                { "mare.o.plugins.ui.widget_area_ratio=nan", function() mare.o.plugins.ui.widget_area_ratio = 0/0 end },
                { "mare.o.plugins.llm.retries=inf", function() mare.o.plugins.llm.retries = math.huge end },
                { "mare.plugin(ui, inf)", function() mare.plugin("ui", { widget_area_ratio = math.huge }) end },
                { "mare.plugin(num_probe, map nan)", function() mare.plugin("num_probe", { num_map = { k = 0/0 } }) end },
                { "mare.plugin(num_probe, obj -inf)", function() mare.plugin("num_probe", { nested_obj = { timeout = -math.huge } }) end },
                { "mare.o.ui.working.interval_ms=inf", function() mare.o.ui.working.interval_ms = math.huge end },
                { "mare.o.ui.working.frames.ms=inf", function() mare.o.ui.working = { frames = { frames = { "*" }, ms = math.huge } } end },
                { "mare.o.ui.layout.max_height=inf", function() mare.o.ui = { layout = { regions = { editor = { max_height = math.huge } } } } end },
                { "mare.o.plugins.timeout=inf", function() mare.o.plugins.timeout = math.huge end },
                { "mare.o.plugins.concurrency=nan", function() mare.o.plugins.concurrency = 0/0 end },
                { "mare.o.plugins.num_probe=inf", function() mare.o.plugins.num_probe = math.huge end },
            }
            for _, op in ipairs(rt_ops) do
                if pcall(op[2]) then
                    rt_failures[#rt_failures + 1] = op[1]
                end
            end

            local opt = C.cordis:get("options")
            local got = opt:get({
                "plugins.ui.widget_area_ratio",
                "plugins.llm.retries",
                "plugins.num_probe.plain_num",
                "plugins.num_probe.num_map",
                "plugins.num_probe.nested_obj",
            })
            local ok_state = got["plugins.ui.widget_area_ratio"] == 0.4
                and got["plugins.llm.retries"] == 3
                and got["plugins.num_probe.plain_num"] == 2.5
                and type(got["plugins.num_probe.num_map"]) == "table"
                and got["plugins.num_probe.num_map"].k == 3.25
                and type(got["plugins.num_probe.nested_obj"]) == "table"
                and got["plugins.num_probe.nested_obj"].timeout == 15
                and got["plugins.num_probe.nested_obj"].count == 4
                and mare.o.ui.working.interval_ms == 50
                and mare.o.ui.working.frames.ms == 120
                and mare.o.ui.layout.regions.editor.max_height == 6
                and mare.o.plugins.timeout == 45
                and mare.o.plugins.concurrency == 6
            return failures, valid_probs, rt_failures, ok_state
            "#,
        )
        .await;
        assert!(
            validation_failures.is_empty(),
            "shared validator failed to reject non-finite cases: {validation_failures:?}"
        );
        assert!(valid_failures.is_empty(), "valid finite values must pass validation: {valid_failures:?}");
        assert!(
            runtime_failures.is_empty(),
            "runtime config writes failed to reject non-finite cases: {runtime_failures:?}"
        );
        assert!(committed_ok, "committed values must remain unchanged after failed writes");
        h.shutdown().await;
        drop(env);

        // Separate startup host verifying whole-table `mare.o.ui = ...` strips invalid non-finite leaves.
        let env_whole = TestEnv::new().await;
        std::fs::create_dir_all(env_whole.config_dir()).unwrap();
        std::fs::write(
            env_whole.config_dir().join("init.lua"),
            "mare.setup { model = \"faux/echo\" }\nmare.o.ui = { working = { interval_ms = 0/0, sep = \"bullet\" } }\n",
        )
        .unwrap();
        let h_whole = env_whole.host().user_config(true).no_session().build().await;
        let (whole_interval, whole_sep): (Option<f64>, String) =
            eval(&h_whole, "return mare.o.ui.working.interval_ms, mare.o.ui.working.sep").await;
        assert!(whole_interval.is_none(), "mare.o.ui whole-table write must strip non-finite leaf: {whole_interval:?}");
        assert_eq!(whole_sep, "bullet");
        h_whole.shutdown().await;
    })
    .await
}
