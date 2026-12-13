//! Public config surface invariants (CFG):
//! 1. Walking `mare` and `package.{preload,loaded}` finds zero config-engine `_` fields or plants,
//!    both after startup and after `/reload config`.
//! 2. A user-origin plugin using `ctx.options:get` / `ctx.options:set` validates, commits, and
//!    rolls back identically to RPC `options.get` / `options.set`.

use crate::common::*;
use serde_json::{Value, json};

const CHECK_SURFACE_LUA: &str = r#"
local non_cfg_allowed = {}
local bad_mare = {}
for k in next, mare do
  if type(k) == "string" and k:sub(1, 1) == "_" and not non_cfg_allowed[k] then
    bad_mare[#bad_mare + 1] = k
  end
end
table.sort(bad_mare)

local bad_preload = {}
if type(package) == "table" and type(package.preload) == "table" then
  for _, name in ipairs({ "config_api_ui_layout", "config_api_validate" }) do
    if rawget(package.preload, name) ~= nil then
      bad_preload[#bad_preload + 1] = name
    end
  end
end

local bad_loaded = {}
if type(package) == "table" and type(package.loaded) == "table" then
  for _, name in ipairs({ "mare.plugin_slots", "mare.preset_cleared", "mare.plugin_preset_entry" }) do
    if rawget(package.loaded, name) ~= nil then
      bad_loaded[#bad_loaded + 1] = name
    end
  end
end

return mare.json.encode({
  mare = bad_mare,
  preload = bad_preload,
  loaded = bad_loaded,
})
"#;

#[tokio::test]
async fn config_engine_leaves_no_private_fields_on_mare_or_package() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo', border = 'single' }\n")
            .unwrap();
        let h = env.host().user_config(true).no_session().build().await;

        let check = |stage: &str, raw: String| {
            let v: Value = serde_json::from_str(&raw).unwrap();
            let empty_list = |field: &str| {
                let items = v[field].as_array().cloned().unwrap_or_default();
                assert!(items.is_empty(), "{stage}: unexpected config internals in `{field}`: {items:?}");
            };
            empty_list("mare");
            empty_list("preload");
            empty_list("loaded");
        };

        check("startup", eval::<String>(&h, CHECK_SURFACE_LUA).await);
        h.reload_config().await.unwrap();
        check("after reload", eval::<String>(&h, CHECK_SURFACE_LUA).await);

        h.shutdown().await;
    })
    .await
}

const OWN_PLUGIN: &str = r#"
return {
  name = "own",
  contracts = {
    own = {
      owner = "own",
      events = {
        refuse = { doc = "toggle own plugin refusal", mode = "emit", expose = "process" },
        cfg = { doc = "read own plugin config", mode = "bail", expose = "process" },
      },
    },
  },
  config_schema = {
    num = { type = "integer", default = 1, apply = "live", desc = "a number" },
    obj = {
      type = "object",
      apply = "live",
      desc = "an object",
      fields = {
        a = { type = "integer", default = 1, desc = "a" },
        b = { type = "integer", default = 2, desc = "b" },
      },
    },
    secret_pin = { type = "string", sensitive = true, apply = "live", desc = "a secret" },
    cross_badge = { type = "string", sensitive = true, apply = "live", desc = "cross-plugin opaque badge" },
  },
  apply = function(ctx, cfg)
    local refuse_num = false
    ctx:on("own/refuse", function(flag)
      refuse_num = flag == true
    end)
    ctx:on("own/cfg", function()
      return { num = cfg.num, a = cfg.obj and cfg.obj.a, b = cfg.obj and cfg.obj.b, secret_pin = cfg.secret_pin }
    end)
    ctx:on("option/apply", function(ev)
      if ev.name == "plugins.own.num" and refuse_num and not ev.restore then
        error("own refuses plugins.own.num" .. (mare._precommit_echo and (": " .. tostring(mare._precommit_echo)) or ""))
      end
    end)
  end,
}
"#;

const OPT_PROBE_PLUGIN: &str = r#"
return {
  name = "opt_probe",
  inject = { "options" },
  contracts = {
    opt_probe = {
      owner = "opt_probe",
      events = {
        get = { doc = "probe ctx.options:get", mode = "bail", expose = "process" },
        set = { doc = "probe ctx.options:set", mode = "bail", expose = "process" },
      },
    },
  },
  apply = function(ctx)
    ctx:on("opt_probe/get", function(req)
      return ctx.options:get(req and req.keys or nil, req and req.opts or nil)
    end)
    ctx:on("opt_probe/set", function(req)
      local ok, err = pcall(function()
        ctx.options:set(req.values, req.opts)
      end)
      if ok then
        return { ok = true }
      end
      if type(err) == "table" then
        return {
          ok = false,
          code = err.code,
          message = err.message,
          data = err.data,
          err = tostring(err),
        }
      end
      return { ok = false, err = tostring(err) }
    end)
  end,
}
"#;

#[tokio::test]
async fn user_plugin_options_service_validates_and_commits_like_rpc() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(env.config_dir().join("plugins/own.lua"), OWN_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("plugins/opt_probe.lua"), OPT_PROBE_PLUGIN).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo', border = 'rounded' }\nmare.plugin('own', { secret_pin = 'TOPSECRET' })\n",
        )
        .unwrap();
        let h = env.host().user_config(false).no_session().build().await;
        expose(&h);

        let opt_get = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!("return mare.json.encode(C.cordis:bail('opt_probe/get', mare.json.decode({:?})))", req.to_string()),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };
        let opt_set = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!("return mare.json.encode(C.cordis:bail('opt_probe/set', mare.json.decode({:?})))", req.to_string()),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };

        // 1. Reading options includes live overrides and redacts sensitive plugin leaves.
        let got = opt_get(json!({ "keys": ["model", "border", "plugins.own.secret_pin"] })).await;
        assert_eq!(got["model"], "faux/echo", "{got}");
        assert_eq!(got["border"], "rounded", "{got}");
        assert_eq!(got["plugins.own.secret_pin"], "[REDACTED]", "{got}");

        let described = opt_get(json!({ "keys": ["border"], "opts": { "describe": true } })).await;
        assert_eq!(described["border"]["effective"], "rounded", "{described}");

        // 2. validate_only checks without mutating committed or running values.
        let dry_ok = opt_set(json!({
            "values": { "border": "thick", "plugins.own.num": 99 },
            "opts": { "validate_only": true }
        }))
        .await;
        assert_eq!(dry_ok["ok"], true, "{dry_ok}");
        assert_eq!(eval::<String>(&h, "return mare.o.border").await, "rounded");
        let own_after_dry: Value = serde_json::from_str(
            &eval::<String>(&h, "return mare.json.encode(C.cordis:bail('own/cfg'))").await,
        )
        .unwrap();
        assert_eq!(own_after_dry["num"], 1, "{own_after_dry}");

        // 3. Invalid batches are rejected in both validate_only and commit modes.
        for bad in [
            json!({ "border": 123 }),
            json!({ "plugins.own.num": "not-an-int" }),
            json!({ "approval_constraints": {} }),
            json!({ "plugins": {} }),
        ] {
            for validate_only in [true, false] {
                let res = opt_set(json!({
                    "values": bad,
                    "opts": { "validate_only": validate_only }
                }))
                .await;
                assert_eq!(res["ok"], false, "expected failure for {bad} (validate_only={validate_only}): {res}");
            }
        }

        // 4. Valid batch commits core options + dotted plugin options + model coordination.
        let ok = opt_set(json!({
            "values": {
                "model": "faux/echo2",
                "border": "double",
                "plugins.own.num": 42,
                "plugins.own.obj.a": 7
            }
        }))
        .await;
        assert_eq!(ok["ok"], true, "{ok}");
        let got2 = opt_get(json!({ "keys": ["model", "border", "plugins.own.num"] })).await;
        assert_eq!(got2["model"], "faux/echo2", "{got2}");
        assert_eq!(got2["border"], "double", "{got2}");
        assert_eq!(got2["plugins.own.num"], 42, "{got2}");
        let own_after_set: Value = serde_json::from_str(
            &eval::<String>(&h, "return mare.json.encode(C.cordis:bail('own/cfg'))").await,
        )
        .unwrap();
        assert_eq!(own_after_set["num"], 42, "{own_after_set}");
        assert_eq!(own_after_set["a"], 7, "{own_after_set}");
        assert_eq!(own_after_set["b"], 2, "{own_after_set}");

        // 5. Refusal by a plugin owner keeps earlier model and core options committed without rollback
        //    while leaving the refused plugin option unchanged.
        exec(&h, "C.cordis:emit('own/refuse', true)").await;
        let refused = opt_set(json!({
            "values": {
                "model": "faux/echo",
                "border": "single",
                "plugins.own.num": 77
            }
        }))
        .await;
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(refused["err"].as_str().unwrap_or("").contains("own refuses"), "{refused}");
        let got3 = opt_get(json!({ "keys": ["model", "border", "plugins.own.num"] })).await;
        assert_eq!(got3["model"], "faux/echo", "earlier model write stays committed: {got3}");
        assert_eq!(got3["border"], "single", "earlier border write stays committed: {got3}");
        assert_eq!(got3["plugins.own.num"], 42, "refused plugin num remains unchanged: {got3}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn yielding_reload_concurrent_options_set_does_not_crash_on_missing_config_write() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(env.config_dir().join("plugins/opt_probe.lua"), OPT_PROBE_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
            .unwrap();
        let h = env.host().user_config(true).no_session().build().await;
        expose(&h);

        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
            mare.setup { model = 'faux/echo', border = 'single' }
            mare._cfg_yield_started = true
            for _ = 1, 12000 do
              if mare._cfg_yield_release then break end
              mare.task.sleep(5)
            end
            "#,
        )
        .unwrap();

        let (reload, ()) = tokio::join!(h.reload_config(), async {
            wait_until(15, "yielding reload did not start", || async {
                eval::<bool>(&h, "return mare._cfg_yield_started == true").await
            })
            .await;

            // Updating `model` while init.lua yields must succeed (not crash on nil config_write).
            let model_res: Value = serde_json::from_str(
                &eval::<String>(
                    &h,
                    r#"return mare.json.encode(C.cordis:bail("opt_probe/set", { values = { model = "faux/echo2" } }))"#,
                )
                .await,
            )
            .unwrap();
            assert_eq!(model_res["ok"], true, "concurrent model update during yielding reload failed: {model_res}");

            // Updating a core option during yielding reload must return the clean reload refusal, not nil->Function.
            let border_res: Value = serde_json::from_str(
                &eval::<String>(
                    &h,
                    r#"return mare.json.encode(C.cordis:bail("opt_probe/set", { values = { border = "thick" } }))"#,
                )
                .await,
            )
            .unwrap();
            assert_eq!(border_res["ok"], false, "{border_res}");
            assert!(
                border_res["err"].as_str().unwrap_or("").contains("retry afterwards"),
                "expected clean reload-in-progress refusal, got: {border_res}"
            );

            exec(&h, "mare._cfg_yield_release = true").await;
        });
        reload.unwrap();
        assert_eq!(eval::<String>(&h, "return mare.o.border").await, "single");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn options_service_uses_contract_poison_barrier_and_unified_save() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(env.config_dir().join("plugins/own.lua"), OWN_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("plugins/opt_probe.lua"), OPT_PROBE_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
            .unwrap();
        let h = env.host().user_config(true).no_session().build().await;
        expose(&h);

        // 1. `options` is contracted and has generated LuaLS definitions.
        assert!(
            mare_plugin::types_texts().iter().any(|(name, _)| *name == "mare/services/options.gen.lua"),
            "types/mare/services/options.gen.lua must be generated from contracts/options.lua"
        );

        let opt_get = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!(
                        "return mare.json.encode(C.cordis:bail('opt_probe/get', mare.json.decode({:?})))",
                        req.to_string()
                    ),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };
        let opt_set = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!(
                        "return mare.json.encode(C.cordis:bail('opt_probe/set', mare.json.decode({:?})))",
                        req.to_string()
                    ),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };

        // 2. validate_only rejects unknown model, invalid effort, and null effort.
        for bad in [json!({ "model": "nonexistent/model" }), json!({ "effort": "bogus-effort" })] {
            let res = opt_set(json!({ "values": bad, "opts": { "validate_only": true } })).await;
            assert_eq!(res["ok"], false, "validate_only must reject {bad}: {res}");
        }
        let null_effort: Value = serde_json::from_str(
            &eval::<String>(
                &h,
                r#"return mare.json.encode(C.cordis:bail("opt_probe/set", { values = { effort = mare.json.null }, opts = { validate_only = true } }))"#,
            )
            .await,
        )
        .unwrap();
        assert_eq!(null_effort["ok"], false, "validate_only must reject effort = mare.json.null: {null_effort}");

        // 3. Partial failure in mixed batch keeps earlier model/effort writes committed without rollback.
        let switch_echo2 = opt_set(json!({ "values": { "model": "faux/echo2" } })).await;
        assert_eq!(switch_echo2["ok"], true, "{switch_echo2}");
        assert!(eval::<bool>(&h, "return C.cordis:get('llm'):raw_effort() == nil").await);
        exec(&h, "C.cordis:emit('own/refuse', true)").await;
        let refused_effort = opt_set(json!({
            "values": { "model": "faux/echo", "effort": "high", "plugins.own.num": 77 }
        }))
        .await;
        assert_eq!(refused_effort["ok"], false, "{refused_effort}");
        assert_eq!(
            eval::<String>(&h, "return tostring(C.cordis:get('llm'):raw_effort())").await,
            "high",
            "applied effort stays committed without rollback"
        );
        let got_after_refusal = opt_get(json!({ "keys": ["model", "effort"] })).await;
        assert_eq!(got_after_refusal["model"], "faux/echo", "applied model stays committed: {got_after_refusal}");
        assert_eq!(got_after_refusal["effort"], "high", "applied effort stays committed: {got_after_refusal}");

        // 4. Unified save semantics with RPC: committed model write persists to state.json.
        exec(&h, "C.cordis:emit('own/refuse', false)").await;
        let saved = opt_set(json!({ "values": { "model": "faux/echo2" } })).await;
        assert_eq!(saved["ok"], true, "{saved}");
        let state_after_ok = mare_config::read_state().unwrap().unwrap_or_default();
        assert_eq!(
            state_after_ok["model"], "faux/echo2",
            "ctx.options:set must persist model like RPC options.set: {state_after_ok}"
        );

        // 5. Poisoned session barrier refuses ctx.options:set while allowing read-only ctx.options:get.
        mare_shared::session_barrier::barrier(h.lua()).poison("disk full");
        let get_poisoned = opt_get(json!({ "keys": ["border"] })).await;
        assert_eq!(get_poisoned["border"], "rounded", "read-only options:get must still work when poisoned");
        let set_poisoned = opt_set(json!({ "values": { "border": "single" } })).await;
        assert_eq!(set_poisoned["ok"], false, "poisoned session barrier must refuse ctx.options:set: {set_poisoned}");
        assert!(
            set_poisoned["err"].as_str().unwrap_or("").contains("disk full")
                || set_poisoned["err"].as_str().unwrap_or("").contains("poison"),
            "expected session barrier error, got: {set_poisoned}"
        );

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_warnings_are_redacted_across_all_exits() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let env_secret = "sk-cfg-env-secret-1234567890abcdef";
        let lua_secret = "sk-cfg-lua-secret-1234567890abcdef";
        env.set_var("MARE_PROVIDERS", format!(r#"{{"openai":{{"api_key":"{env_secret}""#));
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!("mare.setup {{ model = 'faux/echo', ui = {{ working = {{ glyph = '{lua_secret}' }} }} }}\n"),
        )
        .unwrap();

        // 1. env_warnings redacts malformed JSON env values before CLI/ACP/strict-config report them.
        let env_warns = mare_config::env_warnings().join("\n");
        assert!(!env_warns.contains(env_secret), "env_warnings leaked secret: {env_warns}");
        assert!(env_warns.contains("[REDACTED]"), "env_warnings must redact secret: {env_warns}");

        // 2. mare.config_warnings(), Rust core::config::warnings_from_lua(), and reload_config() warnings all redact.
        let h = env.host().user_config(true).no_session().build().await;
        let lua_warns = eval::<Vec<String>>(&h, "return mare.config_warnings()").await.join("\n");
        assert!(!lua_warns.contains(lua_secret), "mare.config_warnings leaked secret: {lua_warns}");
        assert!(lua_warns.contains("[REDACTED]"), "mare.config_warnings must redact secret: {lua_warns}");

        let rust_warns = mare_shared::lua::core::config::warnings_from_lua(h.lua()).join("\n");
        assert!(!rust_warns.contains(lua_secret), "warnings_from_lua leaked secret: {rust_warns}");

        let reload = h.reload_config().await.unwrap();
        let reload_warns = reload["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!reload_warns.contains(lua_secret), "reload_config warnings leaked secret: {reload_warns}");
        assert!(reload_warns.contains("[REDACTED]"), "reload_config warnings must redact secret: {reload_warns}");

        h.shutdown().await;
    })
    .await
}

/// Regression for #1042: env warnings and plugin config warnings (tools, compact, theme) must
/// all funnel into the shared config warnings list read by `mare.config_warnings()`,
/// `warnings_from_lua()`, and `config.describe` (`redacted_warnings`), while preserving
/// #1029's `compact stages` doctor failure (`ok = false`).
#[tokio::test]
async fn config_warnings_unify_env_and_plugin_sources_across_lua_rust_and_describe() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        env.set_var("MARE_PROVIDERS", r#"{"openai":{"api_key":"broken"#);
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
mare.setup {
    model = "faux/echo",
    flavor = "no_such_theme_xyz",
    plugins = {
        compact = { stages = { "bogus_stage" } },
    },
}
"#,
        )
        .unwrap();

        let h =
            env.host().user_config(true).config(json!({ "tools_excluded": ["BogusTool"] })).no_session().build().await;

        let lua_warns: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        let rust_warns = mare_shared::lua::core::config::warnings_from_lua(h.lua());
        let describe_warns = mare_host::config::options::redacted_warnings(&h.kernel).await.unwrap();

        for (label, warns) in [
            ("mare.config_warnings()", &lua_warns),
            ("warnings_from_lua()", &rust_warns),
            ("config.describe redacted_warnings()", &describe_warns),
        ] {
            assert!(warns.iter().any(|w| w.contains("MARE_PROVIDERS")), "{label} missing env warning: {warns:?}");
            assert!(
                warns.iter().any(|w| w.contains("BogusTool")),
                "{label} missing tools warning (--exclude-tools BogusTool): {warns:?}"
            );
            assert!(
                warns.iter().any(|w| w.contains("bogus_stage")),
                "{label} missing compact.stages warning: {warns:?}"
            );
            assert!(warns.iter().any(|w| w.contains("no_such_theme_xyz")), "{label} missing theme warning: {warns:?}");
        }

        // Preserve #1029: compact stages doctor check remains a hard failure (`ok = false`).
        expose(&h);
        let doctor_ok: Option<bool> = eval(
            &h,
            r#"
            local checks = {}
            C.cordis:emit("kernel/doctor", checks)
            for _, c in ipairs(checks) do
                if c.name == "compact stages" then return c.ok end
            end
            return nil
            "#,
        )
        .await;
        assert_eq!(doctor_ok, Some(false), "compact stages doctor check must stay ok = false");

        h.shutdown().await;
    })
    .await
}

/// Regression for #1042: disabling/unloading a plugin must clear its warnings from
/// `mare.config_warnings()` / `config.describe`, while reloading `tools` must preserve
/// active `--exclude-tools` warnings.
#[tokio::test]
async fn disabling_plugin_clears_warnings_and_reloading_tools_preserves_warning() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
mare.setup {
    model = "faux/echo",
    plugins = {
        compact = { stages = { "bogus_stage" } },
    },
}
"#,
        )
        .unwrap();

        let h =
            env.host().user_config(true).config(json!({ "tools_excluded": ["BogusTool"] })).no_session().build().await;

        let before_lua: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        let before_desc = mare_host::config::options::redacted_warnings(&h.kernel).await.unwrap();
        assert!(before_lua.iter().any(|w| w.contains("bogus_stage")), "{before_lua:?}");
        assert!(before_lua.iter().any(|w| w.contains("BogusTool")), "{before_lua:?}");
        assert!(before_desc.iter().any(|w| w.contains("bogus_stage")), "{before_desc:?}");
        assert!(before_desc.iter().any(|w| w.contains("BogusTool")), "{before_desc:?}");

        // Disable `compact` and change a `tools` option (forcing `tools` to reload on `/reload config`).
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"
mare.setup {
    model = "faux/echo",
    plugins = {
        compact = { enabled = false, stages = { "bogus_stage" } },
        tools = { env = { include = { "FOO" } } },
    },
}
"#,
        )
        .unwrap();
        h.reload_config().await.unwrap();

        let after_lua: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        let after_desc = mare_host::config::options::redacted_warnings(&h.kernel).await.unwrap();
        for (label, warns) in [("mare.config_warnings()", &after_lua), ("config.describe", &after_desc)] {
            assert!(
                !warns.iter().any(|w| w.contains("bogus_stage")),
                "{label} must clear stale compact warning after disabling compact: {warns:?}"
            );
            assert!(
                warns.iter().any(|w| w.contains("BogusTool")),
                "{label} must preserve tools warning after reloading tools: {warns:?}"
            );
        }

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn config_eval_exposes_no_config_staging_fields_and_preserves_keys_components_reload() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        let init = env.config_dir().join("init.lua");

        let inspect_snippet = r#"
local real_mare = (getmetatable(mare) and getmetatable(mare).__index) or mare
local seen = {}
for k in next, real_mare do
  if type(k) == "string" and (k == "_in_config" or k:sub(1, 7) == "_config") then
    seen[#seen + 1] = k
  end
end
table.sort(seen)
mare.test_cfg_bridge_seen = mare.test_cfg_bridge_seen or {}
mare.test_cfg_bridge_seen[#mare.test_cfg_bridge_seen + 1] = table.concat(seen, ",")
"#;

        // 1. Startup evaluation with keymap context, unique keymap, setup.keys, renderer, and status.
        std::fs::write(
            &init,
            format!(
                r#"
{inspect_snippet}
mare.setup {{
  model = "faux/echo",
  keys = {{ ["<A-1>"] = "transcript" }},
}}
mare.keymap.context("editor.cfgbridge", {{ parent = "editor", active = true }})
mare.keymap.set("editor.cfgbridge", "<C-g>", function() end, {{ unique = true, desc = "v1-unique" }})
mare.ui.renderer("tool:cfgbridge", {{ compact = function() return "v1" end }})
mare.test_cfg_bridge_status_v = nil
mare.ui.status("cfgbridge_status", {{
  render = function()
    mare.test_cfg_bridge_status_v = "v1"
    return mare.ui.Span("v1")
  end,
}})
"#
            ),
        )
        .unwrap();

        let h = env.host().user_config(true).no_session().build().await;

        let check_no_staging_fields = |phase: &str, runs: Vec<String>| {
            assert!(!runs.is_empty(), "{phase}: init.lua did not record mare keys");
            for (idx, seen) in runs.iter().enumerate() {
                assert!(
                    seen.is_empty(),
                    "{phase} run #{idx}: mare must expose zero _in_config/_config* fields during evaluation, saw: [{seen}]"
                );
            }
        };

        check_no_staging_fields("startup", eval::<Vec<String>>(&h, "return mare.test_cfg_bridge_seen or {}").await);
        assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('tool:cfgbridge').compact()").await, "v1");
        assert_eq!(eval::<String>(&h, "return mare.test_cfg_bridge_status_v").await, "v1");
        assert_eq!(
            eval::<String>(
                &h,
                r#"
                for _, e in ipairs(mare.keymap.list({ context = "editor.cfgbridge" })) do
                  if e.key == "ctrl+g" then return e.desc or "" end
                end
                return ""
                "#
            )
            .await,
            "v1-unique"
        );
        assert!(
            eval::<bool>(
                &h,
                r#"
                for _, e in ipairs(mare.keymap.list({ context = "editor" })) do
                  if e.key == "alt+1" then return true end
                end
                return false
                "#
            )
            .await,
            "v1 setup.keys <A-1> must be bound"
        );

        // 2. Failing staged reload: stages v2 keys/context/setup.keys/renderer/status, yields so
        //    runtime observer also checks `mare`, then errors to trigger full rollback.
        exec(&h, "mare.test_cfg_bridge_seen = {}").await;
        std::fs::write(
            &init,
            format!(
                r#"
{inspect_snippet}
mare.setup {{
  model = "faux/echo",
  keys = {{ ["<A-2>"] = "transcript" }},
}}
mare.keymap.context("editor.cfgbridge", {{ parent = "editor", active = true }})
mare.keymap.context("editor.cfgbridge_bad", {{ parent = "editor", active = true }})
mare.keymap.set("editor.cfgbridge", "<C-g>", function() end, {{ unique = true, desc = "v2-rolled-back" }})
mare.keymap.set("editor", "<F9>", function() end, {{ desc = "v2-extra" }})
mare.ui.renderer("tool:cfgbridge", {{ compact = function() return "v2-rolled-back" end }})
mare.ui.renderer("tool:cfgbridge_bad", {{ compact = function() return "bad" end }})
mare.ui.status("cfgbridge_status", {{
  render = function()
    mare.test_cfg_bridge_status_v = "v2-rolled-back"
    return mare.ui.Span("v2-rolled-back")
  end,
}})
mare.test_cfg_bridge_waiting = true
for _ = 1, 6000 do
  if mare.test_cfg_bridge_release then break end
  mare.task.sleep(5)
end
error("cfg-bridge rollback boom")
"#
            ),
        )
        .unwrap();

        let (failed_reload, runtime_seen) = tokio::join!(h.reload_config(), async {
            wait_until(15, "yielding reload did not start", || async {
                eval::<bool>(&h, "return mare.test_cfg_bridge_waiting == true").await
            })
            .await;
            let seen_raw = eval::<String>(
                &h,
                r#"
                local bad = {}
                for k in next, mare do
                  if type(k) == "string" and (k == "_in_config" or k:sub(1, 7) == "_config") then
                    bad[#bad + 1] = k
                  end
                end
                table.sort(bad)
                return table.concat(bad, ",")
                "#,
            )
            .await;
            exec(&h, "mare.test_cfg_bridge_release = true").await;
            seen_raw
        });
        assert!(failed_reload.is_err(), "failing init.lua must fail reload");
        assert!(
            runtime_seen.is_empty(),
            "runtime observer saw staging fields on mare while init.lua yielded: [{runtime_seen}]"
        );
        check_no_staging_fields(
            "failed reload",
            eval::<Vec<String>>(&h, "return mare.test_cfg_bridge_seen or {}").await,
        );

        // Verify v1 keymaps, contexts, setup.keys, and UI components rolled back intact.
        assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('tool:cfgbridge').compact()").await, "v1");
        assert!(eval::<bool>(&h, "return mare.ui.get_renderer('tool:cfgbridge_bad') == nil").await);
        exec(&h, "mare.ui.status_redraw('cfgbridge_status')").await;
        assert_eq!(eval::<String>(&h, "return mare.test_cfg_bridge_status_v").await, "v1");
        assert_eq!(
            eval::<String>(
                &h,
                r#"
                for _, e in ipairs(mare.keymap.list({ context = "editor.cfgbridge" })) do
                  if e.key == "ctrl+g" then return e.desc or "" end
                end
                return ""
                "#
            )
            .await,
            "v1-unique"
        );
        assert!(
            !eval::<bool>(
                &h,
                r#"
                for _, e in ipairs(mare.keymap.list({ context = "editor" })) do
                  if e.key == "f9" or e.key == "alt+2" then return true end
                end
                return false
                "#
            )
            .await,
            "rolled-back bindings must not leak"
        );
        assert!(
            eval::<bool>(
                &h,
                r#"
                for _, e in ipairs(mare.keymap.list({ context = "editor" })) do
                  if e.key == "alt+1" then return true end
                end
                return false
                "#
            )
            .await,
            "v1 setup.keys <A-1> must survive rollback"
        );

        // 3. Succeeding hot reload: replaces unique keymap (exercising stage validate against
        //    previous keymaps), replaces setup.keys, reuses context, and swaps UI components.
        exec(&h, "mare.test_cfg_bridge_seen = {}").await;
        std::fs::write(
            &init,
            format!(
                r#"
{inspect_snippet}
mare.setup {{
  model = "faux/echo",
  keys = {{ ["<A-2>"] = "transcript" }},
}}
mare.keymap.context("editor.cfgbridge", {{ parent = "editor", active = true }})
mare.keymap.set("editor.cfgbridge", "<C-g>", function() end, {{ unique = true, desc = "v2-unique" }})
mare.ui.renderer("tool:cfgbridge", {{ compact = function() return "v2" end }})
mare.ui.status("cfgbridge_status", {{
  render = function()
    mare.test_cfg_bridge_status_v = "v2"
    return mare.ui.Span("v2")
  end,
}})
"#
            ),
        )
        .unwrap();

        h.reload_config().await.unwrap();
        check_no_staging_fields(
            "hot reload",
            eval::<Vec<String>>(&h, "return mare.test_cfg_bridge_seen or {}").await,
        );
        assert_eq!(eval::<String>(&h, "return mare.ui.get_renderer('tool:cfgbridge').compact()").await, "v2");
        exec(&h, "mare.ui.status_redraw('cfgbridge_status')").await;
        assert_eq!(eval::<String>(&h, "return mare.test_cfg_bridge_status_v").await, "v2");
        assert_eq!(
            eval::<(i64, String)>(
                &h,
                r#"
                local n, desc = 0, ""
                for _, e in ipairs(mare.keymap.list({ context = "editor.cfgbridge" })) do
                  if e.key == "ctrl+g" then
                    n = n + 1
                    desc = e.desc or ""
                  end
                end
                return n, desc
                "#
            )
            .await,
            (1, "v2-unique".into())
        );
        assert_eq!(
            eval::<(bool, bool)>(
                &h,
                r#"
                local has1, has2 = false, false
                for _, e in ipairs(mare.keymap.list({ context = "editor" })) do
                  if e.key == "alt+1" then has1 = true end
                  if e.key == "alt+2" then has2 = true end
                end
                return has1, has2
                "#
            )
            .await,
            (false, true),
            "setup.keys must hot-reload from <A-1> to <A-2>"
        );

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn options_service_post_commit_reload_failure_is_structured_and_retry_is_not_masked() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/coldplug.lua"),
            r#"return {
              name = "coldplug",
              config_schema = {
                mode = { type = "string", default = "ok", desc = "reloads plugin" },
                live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                tokens = { type = "number", default = 42, desc = "non-sensitive token count" },
                opaque_handle = { type = "string", sensitive = true, desc = "opaque" },
                enum_secret = { type = "enum", choices = { "a", "b" }, sensitive = true, desc = "sensitive enum" },
                numeric_badge = { type = "number", sensitive = true, desc = "sensitive num without keyword" },
                default_badge = {
                  type = "string",
                  sensitive = true,
                  default = "schema-default-badge-99",
                  desc = "default opaque",
                },
              },
              apply = function(_, cfg)
                mare._coldplug_applies = (mare._coldplug_applies or 0) + 1
                if cfg.mode == "boom" then
                  error(
                    "coldplug rejected boom (opaque="
                      .. tostring(cfg.opaque_handle)
                      .. ", nbadge="
                      .. tostring(cfg.numeric_badge)
                      .. ", tokens="
                      .. tostring(cfg.tokens)
                      .. ", badge="
                      .. tostring(cfg.default_badge)
                      .. ", core="
                      .. tostring(mare.o and mare.o.core_opaque_test or "")
                      .. ", token=sk-proj-0123456789abcdefABCDEF0123456789)"
                  )
                end
                mare._coldplug_mode = cfg.mode
              end,
            }"#,
        )
        .unwrap();
        std::fs::write(env.config_dir().join("plugins/own.lua"), OWN_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("plugins/opt_probe.lua"), OPT_PROBE_PLUGIN).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo2', border = 'rounded', plugins = { allow_insecure = false } }\n",
        )
        .unwrap();
        let h = env.host().user_config(false).no_session().build().await;
        expose(&h);

        exec(
            &h,
            r#"
            mare._opt_changed = {}
            C.cordis:on("option/current", function(ev)
              if ev.name == "plugins.coldplug.mode" then
                mare._option_current_reads = (mare._option_current_reads or 0) + 1
                return mare._coldplug_mode
              end
            end)
            C.cordis:on("option/changed", function(ev)
              mare._opt_changed[#mare._opt_changed + 1] = { name = ev.name, value = ev.value, redacted = ev.redacted }
            end)
            "#,
        )
        .await;

        let opt_set = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!(
                        "return mare.json.encode(C.cordis:bail('opt_probe/set', mare.json.decode({:?})))",
                        req.to_string()
                    ),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };
        let opt_get = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!(
                        "return mare.json.encode(C.cordis:bail('opt_probe/get', mare.json.decode({:?})))",
                        req.to_string()
                    ),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };

        // 1. Pre-commit refusal (owner listener AND schema validator) raises `invalid_arguments`
        //    with no reload_failed data and strips sensitive candidates even when raw errors embed them.
        exec(&h, "C.cordis:emit('own/refuse', true)").await;
        let precommit_secret = "precommit-opaque-sentinel-88";
        exec(&h, &format!("mare._precommit_echo = {precommit_secret:?}")).await;
        let pre_err = opt_set(json!({
            "values": {
                "border": "thick",
                "plugins.coldplug.opaque_handle": precommit_secret,
                "plugins.own.num": 77,
            }
        }))
        .await;
        exec(&h, "mare._precommit_echo = nil; C.cordis:emit('own/refuse', false)").await;
        assert_eq!(pre_err["ok"], false, "{pre_err}");
        assert_eq!(pre_err["code"], "invalid_arguments", "{pre_err}");
        assert!(pre_err.get("data").is_none() || pre_err["data"].is_null(), "{pre_err}");
        assert!(!pre_err.to_string().contains(precommit_secret), "{pre_err}");
        assert!(!pre_err.to_string().contains("schema-default-badge-99"), "{pre_err}");

        let bad_enum_secret = "bad-enum-sentinel-77";
        let val_err = opt_set(json!({
            "values": {
                "plugins.coldplug.enum_secret": bad_enum_secret,
            }
        }))
        .await;
        assert_eq!(val_err["ok"], false, "{val_err}");
        assert_eq!(val_err["code"], "invalid_arguments", "{val_err}");
        assert!(!val_err.to_string().contains(bad_enum_secret), "validator must not leak sensitive invalid value: {val_err}");

        // 2. Pure plugin batch post-commit reload failure returns structured `options.reload_failed`,
        //    protecting plugin schema defaults AND `mare.options` sensitive defaults.
        exec(
            &h,
            r#"
            mare._opt_changed = {}
            mare.options.core_opaque_test = {
              type = "string",
              sensitive = true,
              default = "core-default-sentinel-55",
              desc = "core opaque default",
            }
            "#,
        )
        .await;
        let default_only_err = opt_set(json!({ "values": { "plugins.coldplug.mode": "boom" } })).await;
        assert_eq!(default_only_err["ok"], false, "{default_only_err}");
        assert_eq!(default_only_err["code"], "options.reload_failed", "{default_only_err}");
        assert!(
            !default_only_err.to_string().contains("schema-default-badge-99"),
            "schema default sensitive value must not leak: {default_only_err}"
        );
        assert!(
            !default_only_err.to_string().contains("core-default-sentinel-55"),
            "mare.options default sensitive value must not leak: {default_only_err}"
        );

        exec(&h, "mare._opt_changed = {}").await;
        let secret = "arbitrary-non-pattern-sentinel-42";
        let pure_err = opt_set(json!({
            "values": {
                "plugins.coldplug.mode": "boom",
                "plugins.coldplug.opaque_handle": secret,
            }
        }))
        .await;
        assert_eq!(pure_err["ok"], false, "{pure_err}");
        assert_eq!(pure_err["code"], "options.reload_failed", "{pure_err}");
        assert_eq!(
            pure_err["data"],
            json!({
                "kind": "reload_failed",
                "committed": true,
                "plugins": ["coldplug"]
            }),
            "{pure_err}"
        );
        let pure_str = pure_err.to_string();
        assert!(!pure_str.contains(secret), "secret must not leak in error: {pure_str}");
        assert!(!pure_str.contains("schema-default-badge-99"), "schema default must not leak: {pure_str}");
        assert!(!pure_str.contains("sk-proj-"), "provider key pattern must be redacted: {pure_str}");
        let pure_msg = pure_err["message"].as_str().unwrap_or_default();
        assert!(
            pure_msg.contains("coldplug rejected boom") && pure_msg.contains("tokens=42"),
            "normal diagnostics and non-sensitive numeric `tokens` field must be preserved: {pure_msg}"
        );

        // 3. Same-value retry exercises non-empty `option/current` reconciliation drift while emitting ZERO duplicate `option/changed`.
        assert_eq!(
            eval::<String>(&h, "return mare._coldplug_mode").await,
            "ok",
            "live runtime value must remain 'ok' after failed reload"
        );
        let reads_before: i64 = eval(&h, "return mare._option_current_reads or 0").await;
        exec(&h, "mare._opt_changed = {}").await;
        let retry_err = opt_set(json!({
            "values": {
                "plugins.coldplug.mode": "boom",
            }
        }))
        .await;
        let reads_after: i64 = eval(&h, "return mare._option_current_reads or 0").await;
        assert!(reads_after > reads_before, "expected option/current probe during retry ({reads_before} -> {reads_after})");
        assert_eq!(retry_err["ok"], false, "same-value retry must surface reload failure: {retry_err}");
        assert_eq!(retry_err["code"], "options.reload_failed", "{retry_err}");
        assert_eq!(
            retry_err["data"],
            json!({
                "kind": "reload_failed",
                "committed": true,
                "plugins": ["coldplug"]
            }),
            "{retry_err}"
        );
        let changed_on_retry: Value =
            serde_json::from_str(&eval::<String>(&h, "return mare.json.encode(mare._opt_changed)").await).unwrap();
        assert!(
            changed_on_retry == json!([]) || changed_on_retry == json!({}),
            "same-value retry must not emit duplicate option/changed: {changed_on_retry}"
        );

        // 4. Touching a live option on the same plugin while reload is unresolved retries and surfaces failure.
        let live_touch_err = opt_set(json!({
            "values": {
                "plugins.coldplug.live_flag": false,
            }
        }))
        .await;
        assert_eq!(live_touch_err["ok"], false, "{live_touch_err}");
        assert_eq!(live_touch_err["code"], "options.reload_failed", "{live_touch_err}");

        // 5. Mixed core + model + effort + manager + plugin batch keeps all writes committed without rollback.
        let mixed_err = opt_set(json!({
            "values": {
                "model": "faux/echo",
                "effort": "high",
                "border": "thick",
                "plugins.allow_insecure": true,
                "plugins.concurrency": 4,
                "plugins.coldplug.mode": "boom",
            }
        }))
        .await;
        assert_eq!(mixed_err["ok"], false, "{mixed_err}");
        assert_eq!(mixed_err["code"], "options.reload_failed", "{mixed_err}");
        assert_eq!(
            mixed_err["data"],
            json!({
                "kind": "reload_failed",
                "committed": true,
                "plugins": ["coldplug"]
            }),
            "{mixed_err}"
        );
        let mixed_str = mixed_err.to_string();
        assert!(!mixed_str.contains(secret), "secret must not leak in mixed batch retry: {mixed_str}");
        let after_mixed = opt_get(json!({
            "keys": ["model", "effort", "border", "plugins.allow_insecure", "plugins.concurrency", "plugins.coldplug.mode"]
        }))
        .await;
        assert_eq!(after_mixed["model"], "faux/echo", "{after_mixed}");
        assert_eq!(after_mixed["effort"], "high", "{after_mixed}");
        assert_eq!(after_mixed["border"], "thick", "{after_mixed}");
        assert_eq!(after_mixed["plugins.allow_insecure"], true, "{after_mixed}");
        assert_eq!(after_mixed["plugins.concurrency"], 4, "{after_mixed}");
        assert_eq!(after_mixed["plugins.coldplug.mode"], "boom", "{after_mixed}");

        // 6. Isolate short (< 4 byte), cross-plugin short sensitive, normal diagnostic recovery,
        //    and non-string non-keyword sensitive checks so none masks another.
        let short_secret = "x9";
        let short_err = opt_set(json!({
            "values": {
                "plugins.coldplug.mode": "boom",
                "plugins.coldplug.opaque_handle": short_secret,
            }
        }))
        .await;
        assert_eq!(short_err["ok"], false, "{short_err}");
        assert_eq!(short_err["code"], "options.reload_failed", "{short_err}");
        assert!(!short_err["message"].as_str().unwrap_or_default().contains(short_secret), "{short_err}");
        assert!(
            short_err["message"].as_str().unwrap_or_default().contains("sensitive configuration is set"),
            "{short_err}"
        );

        // Clear short secret before testing cross-plugin masking.
        assert_eq!(
            opt_set(json!({
                "values": {
                    "plugins.coldplug.mode": "ok",
                    "plugins.coldplug.opaque_handle": "cleared-long-opaque-00",
                }
            }))
            .await["ok"],
            true
        );
        assert_eq!(
            opt_set(json!({ "values": { "plugins.own.cross_badge": "z3" } })).await["ok"],
            true
        );
        let cross_err = opt_set(json!({ "values": { "plugins.coldplug.mode": "boom" } })).await;
        assert_eq!(cross_err["ok"], false, "{cross_err}");
        assert_eq!(cross_err["code"], "options.reload_failed", "{cross_err}");
        assert!(
            cross_err["message"].as_str().unwrap_or_default().contains("sensitive configuration is set"),
            "cross-plugin short sensitive value must trigger safe summary: {cross_err}"
        );
        assert!(
            !cross_err["message"].as_str().unwrap_or_default().contains("coldplug rejected boom"),
            "cross-plugin short sensitive value must omit raw reload text: {cross_err}"
        );

        // Clear cross-plugin short value and prove normal diagnostic text (`coldplug rejected boom`) returns.
        assert_eq!(
            opt_set(json!({ "values": { "plugins.own.cross_badge": "cleared-cross-badge-00" } })).await["ok"],
            true
        );
        let unmasked_err =
            opt_set(json!({ "values": { "plugins.coldplug.mode": "boom", "plugins.coldplug.tokens": 77 } })).await;
        assert_eq!(unmasked_err["code"], "options.reload_failed", "{unmasked_err}");
        let unmasked_msg = unmasked_err["message"].as_str().unwrap_or_default();
        assert!(
            unmasked_msg.contains("coldplug rejected boom") && unmasked_msg.contains("tokens=77"),
            "clearing short/non-string sensitive values must restore normal diagnostic text: {unmasked_msg}"
        );

        // Now test non-keyword non-string `numeric_badge` in isolation after normal diagnostics were confirmed.
        let num_err = opt_set(json!({
            "values": {
                "plugins.coldplug.mode": "boom",
                "plugins.coldplug.numeric_badge": 987654,
            }
        }))
        .await;
        assert_eq!(num_err["ok"], false, "{num_err}");
        assert_eq!(num_err["code"], "options.reload_failed", "{num_err}");
        assert!(!num_err.to_string().contains("987654"), "non-string sensitive value must not leak: {num_err}");
        assert!(
            num_err["message"].as_str().unwrap_or_default().contains("sensitive configuration is set"),
            "expected deterministic safe summary for non-string sensitive value: {num_err}"
        );

        // 7. Fixing the option reloads cleanly and clears pending reload; subsequent same-value write succeeds.
        let fixed = opt_set(json!({ "values": { "plugins.coldplug.mode": "ok" } })).await;
        assert_eq!(fixed["ok"], true, "{fixed}");
        assert_eq!(eval::<String>(&h, "return mare._coldplug_mode").await, "ok");
        let steady = opt_set(json!({ "values": { "plugins.coldplug.mode": "ok" } })).await;
        assert_eq!(steady["ok"], true, "{steady}");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn pending_option_reloads_survive_config_reload_and_sync_with_host_reloads() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/coldplug.lua"),
            r#"return {
              name = "coldplug",
              config_schema = {
                mode = { type = "string", default = "ok", desc = "reloads plugin" },
              },
              apply = function(_, cfg)
                mare._coldplug_applies = (mare._coldplug_applies or 0) + 1
                if cfg.mode == "boom" then error("coldplug rejected boom") end
                mare._coldplug_mode = cfg.mode
              end,
            }"#,
        )
        .unwrap();
        std::fs::write(env.config_dir().join("plugins/opt_probe.lua"), OPT_PROBE_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
        let h = env.host().user_config(false).no_session().build().await;
        expose(&h);

        let opt_set = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!(
                        "return mare.json.encode(C.cordis:bail('opt_probe/set', mare.json.decode({:?})))",
                        req.to_string()
                    ),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };

        // 1. Failing runtime write creates pending option reload for `coldplug`.
        let err1 = opt_set(json!({ "values": { "plugins.coldplug.mode": "boom" } })).await;
        assert_eq!(err1["code"], "options.reload_failed", "{err1}");

        // 2. `/reload config` with `boom` still configured keeps the failure and `install_config_runtime()`
        //    must NOT wipe `PendingReloads`, so same-value retry still surfaces `options.reload_failed`.
        std::fs::write(
            env.config_dir().join("init.lua"),
            "mare.setup { model = 'faux/echo' }\nmare.plugin('coldplug', { mode = 'boom' })\n",
        )
        .unwrap();
        let cfg_reload_fail = h.reload_config().await.unwrap();
        assert!(
            !cfg_reload_fail["failures"].as_array().unwrap().is_empty(),
            "expected config reload failure while mode = 'boom': {cfg_reload_fail}"
        );
        let retry_after_cfg_reload = opt_set(json!({ "values": { "plugins.coldplug.mode": "boom" } })).await;
        assert_eq!(
            retry_after_cfg_reload["code"], "options.reload_failed",
            "reload_config failure must preserve pending option reload: {retry_after_cfg_reload}"
        );

        // 3. `/reload config` back to clean `ok` genuinely applies `coldplug` and clears `PendingReloads`:
        //    subsequent same-value `ok` write must succeed WITHOUT re-running `coldplug.apply`.
        let applies_before_cfg_ok: i64 = eval(&h, "return mare._coldplug_applies").await;
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
        let cfg_reload_ok = h.reload_config().await.unwrap();
        assert_eq!(cfg_reload_ok["failures"], json!([]), "{cfg_reload_ok}");
        let applies_after_cfg_ok: i64 = eval(&h, "return mare._coldplug_applies").await;
        assert_eq!(applies_after_cfg_ok, applies_before_cfg_ok + 1, "reload_config must genuinely apply coldplug");
        assert_eq!(eval::<String>(&h, "return mare._coldplug_mode").await, "ok");
        assert_eq!(opt_set(json!({ "values": { "plugins.coldplug.mode": "ok" } })).await["ok"], true);
        assert_eq!(
            eval::<i64>(&h, "return mare._coldplug_applies").await,
            applies_after_cfg_ok,
            "cleared PendingReloads must not re-apply on subsequent same-value ok write"
        );

        // 4. Repeat failure then full `/reload` genuinely reloads `coldplug` and clears `PendingReloads`.
        let err2 = opt_set(json!({ "values": { "plugins.coldplug.mode": "boom" } })).await;
        assert_eq!(err2["code"], "options.reload_failed", "{err2}");
        let applies_before_full: i64 = eval(&h, "return mare._coldplug_applies").await;
        let full_reload = h.reload_all().await.unwrap();
        assert_eq!(full_reload["notices"], json!([]), "{full_reload}");
        let applies_after_full: i64 = eval(&h, "return mare._coldplug_applies").await;
        assert_eq!(applies_after_full, applies_before_full + 1, "reload_all must genuinely apply coldplug");
        assert_eq!(opt_set(json!({ "values": { "plugins.coldplug.mode": "ok" } })).await["ok"], true);
        assert_eq!(
            eval::<i64>(&h, "return mare._coldplug_applies").await,
            applies_after_full,
            "cleared PendingReloads after full reload must not re-apply on same-value ok write"
        );

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn reentrant_config_write_during_reload_fails_fast_without_deadlock() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/reentplug.lua"),
            r#"return {
              name = "reentplug",
              config_schema = {
                mode = { type = "string", default = "init", desc = "reloads plugin" },
              },
              apply = function(ctx, cfg)
                mare._reent_applies = (mare._reent_applies or 0) + 1
                if cfg.mode == "trigger" then
                  local opts = ctx:get("options")
                  local ok, err = pcall(function()
                    opts:set({ ["plugins.reentplug.mode"] = "nested" })
                  end)
                  mare._nested_ok = ok
                  mare._nested_err = ok and "" or tostring(err)
                end
                mare._reent_mode = cfg.mode
              end,
            }"#,
        )
        .unwrap();
        std::fs::write(env.config_dir().join("plugins/opt_probe.lua"), OPT_PROBE_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
        let h = env.host().user_config(false).no_session().build().await;
        expose(&h);

        let opt_set = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!(
                        "return mare.json.encode(C.cordis:bail('opt_probe/set', mare.json.decode({:?})))",
                        req.to_string()
                    ),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };

        let outer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            opt_set(json!({ "values": { "plugins.reentplug.mode": "trigger" } })),
        )
        .await
        .expect("reentrant write inside reload lifecycle must not deadlock");
        assert_eq!(outer["ok"], true, "{outer}");
        assert!(eval::<bool>(&h, "return mare._nested_ok == false").await);
        let nested_err = eval::<String>(&h, "return mare._nested_err").await;
        assert!(
            nested_err.contains("options.reload_failed") && nested_err.contains("reload already in progress"),
            "reentrant write must fail fast with busy reload error: {nested_err}"
        );

        // Subsequent non-reentrant retry settles cleanly to `"nested"`.
        let recover = opt_set(json!({ "values": { "plugins.reentplug.mode": "nested" } })).await;
        assert_eq!(recover["ok"], true, "{recover}");
        assert_eq!(eval::<String>(&h, "return mare._reent_mode").await, "nested");

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn pending_waiting_plugin_surfaces_reload_failed_and_retains_pending() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir().join("plugins")).unwrap();
        std::fs::write(
            env.config_dir().join("plugins/waitplug.lua"),
            r#"return {
              name = "waitplug",
              inject = { "missing_service_xyz" },
              config_schema = {
                mode = { type = "string", default = "a", desc = "mode" },
              },
              apply = function()
                mare._waitplug_applied = true
              end,
            }"#,
        )
        .unwrap();
        std::fs::write(env.config_dir().join("plugins/opt_probe.lua"), OPT_PROBE_PLUGIN).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
        let h = env.host().user_config(false).no_session().build_unchecked_exposed().await;

        let opt_set = |req: Value| {
            let h = h.clone();
            async move {
                let s: String = eval(
                    &h,
                    &format!(
                        "return mare.json.encode(C.cordis:bail('opt_probe/set', mare.json.decode({:?})))",
                        req.to_string()
                    ),
                )
                .await;
                serde_json::from_str::<Value>(&s).unwrap()
            }
        };

        // `waitplug` stays Cordis PENDING (`report.failures == []`, `applied == []`, `started == []`):
        // must NOT report success!
        let err1 = opt_set(json!({ "values": { "plugins.waitplug.mode": "b" } })).await;
        assert_eq!(err1["ok"], false, "PENDING plugin must not silently succeed: {err1}");
        assert_eq!(err1["code"], "options.reload_failed", "{err1}");
        assert_eq!(
            err1["data"],
            json!({
                "kind": "reload_failed",
                "committed": true,
                "plugins": ["waitplug"]
            }),
            "{err1}"
        );
        assert!(
            err1["message"].as_str().unwrap_or_default().contains("pending")
                || err1["message"].as_str().unwrap_or_default().contains("did not apply"),
            "{err1}"
        );

        // Same-value retry continues surfacing `options.reload_failed`.
        let retry = opt_set(json!({ "values": { "plugins.waitplug.mode": "b" } })).await;
        assert_eq!(retry["ok"], false, "{retry}");
        assert_eq!(retry["code"], "options.reload_failed", "{retry}");

        // Genuine disablement settles cleanly when the plugin is no longer enabled or active.
        let disabled = opt_set(json!({ "values": { "plugins.waitplug.enabled": false } })).await;
        assert_eq!(disabled["ok"], true, "disabling pending plugin must settle cleanly: {disabled}");

        h.shutdown().await;
    })
    .await
}
