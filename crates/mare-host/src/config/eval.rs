//! Evaluating the configuration from its six layers (SPEC §9.1).

use std::path::PathBuf;

use anyhow::Result;
use mlua::{Function, Table, Value};

/// Evaluate the configuration in the host VM with the six layers of SPEC §9.1, low → high:
/// option defaults < state.json < user init.lua < project .mare/init.lua < env `MARE_<OPTION>`
/// < CLI (`--model`, `--set k=v`, …). Records each key's source in `mare._sources` for `/config`.
pub(crate) async fn evaluate_config(
    lua: &mlua::Lua,
    mare: &Table,
    cwd: &std::path::Path,
    project_trusted: bool,
    cli: &serde_json::Value,
    errors: Option<&mut Vec<(PathBuf, String)>>,
) -> Result<serde_json::Value> {
    mare_shared::lua::begin_config_eval(lua)?;
    let old_options: Value = mare.get("o")?;
    let old_config: Value = mare.get("config")?;
    let c = lua.create_table()?;
    mare.set("config", c.clone())?;
    mare.set("_sources", lua.create_table()?)?;
    set_preset_cleared(lua, false);
    mare_plugin::load_config_api(lua, mare, &c)?;
    lua.load(mare_config::CONFIG_PACKAGES).set_name("@core/config_packages").call::<()>((mare.clone(), c.clone()))?;
    let new_options: Value = mare.get("o")?;
    let mut options_proxy = None;
    if !mare.get::<Value>("_config_stage")?.is_nil() && !old_options.is_nil() {
        // Config executes in a Lua coroutine and may yield. Until commit, runtime reads must
        // continue through the old option proxy while the config coroutine sees its own values.
        let proxy: Table = lua
            .load(
                r#"local mare, old, new = ...
                local function current()
                  if mare._in_config and mare._config_coroutine == coroutine.running() then return new end
                  return old
                end
                local wrapped = setmetatable({}, {__mode = 'k'})
                local function readonly(value)
                  if type(value) ~= 'table' then return value end
                  if wrapped[value] then return wrapped[value] end
                  local proxy = {}
                  wrapped[value] = proxy
                  return setmetatable(proxy, {
                    __index = function(_, k) return readonly(value[k]) end,
                    __newindex = function() error('option update unavailable during config reload; retry afterwards', 2) end,
                    __len = function() return #value end,
                    __pairs = function()
                      local iter, state, key = pairs(value)
                      return function()
                        local k, v = iter(state, key)
                        key = k
                        if k ~= nil then return k, readonly(v) end
                      end
                    end,
                  })
                end
                return setmetatable({}, {
                  __index = function(_, k)
                    local options = current()
                    local value = options[k]
                    if options == old then return readonly(value) end
                    return value
                  end,
                  __newindex = function(_, k, v)
                    local options = current()
                    if options == old then error('option update unavailable during config reload; retry afterwards', 2) end
                    options[k] = v
                  end,
                  __pairs = function()
                    local options = current()
                    if options ~= old then return pairs(options) end
                    return pairs(readonly(options))
                  end,
                })"#,
            )
            .set_name("@core/config_options_stage")
            .call((mare.clone(), old_options, new_options.clone()))?;
        mare.set("o", proxy.clone())?;
        options_proxy = Some(proxy);
    }
    let config_view: Option<Table> = if !mare.get::<Value>("_config_stage")?.is_nil() {
        Some(
            lua.load(
                r#"local mare, config = ...
          return setmetatable({ config = config, __mare_config_view = true }, {
            __index = mare,
            __newindex = function(_, k, v) mare[k] = v end,
          })"#,
            )
            .call((mare.clone(), c.clone()))?,
        )
    } else {
        None
    };
    let t_plugin_config = std::time::Instant::now();
    mare_plugin::config_load::install_plugin_config_apis(lua, mare, &c, cwd, project_trusted, config_view.as_ref())?;
    mare_shared::profile::record("config: plugin APIs", t_plugin_config.elapsed());
    if config_view.is_some() {
        // Leave the real table in place for concurrently running plugins, including rawget.
        mare.set("config", old_config)?;
    }
    let mut files = vec![(mare_config::user_init(), "user")];
    if project_trusted && let Some(mare_dir) = mare_shared::project::resource_root(cwd).mare_dir() {
        files.push((mare_dir.join("init.lua"), "project"));
    }
    // keymaps and subcontexts bound by the previous evaluation are dropped so /reload config doesn't stack them
    if mare.get::<Value>("_config_stage")?.is_nil() {
        if let Ok(Value::Table(prev)) = mare.get::<Value>("_config_keymaps")
            && let Ok(Value::Table(km)) = mare.get::<Value>("keymap")
            && let Ok(remove) = km.get::<Function>("remove")
        {
            for h in prev.sequence_values::<Value>().flatten() {
                let _ = remove.call::<()>(h);
            }
        }
        if let Ok(Value::Table(prev_ctx)) = mare.get::<Value>("_config_contexts") {
            for entry in prev_ctx.sequence_values::<Table>().flatten() {
                if let Ok(h) = entry.get::<Table>("handle")
                    && let Ok(remove) = h.get::<Function>("remove")
                {
                    let _ = remove.call::<()>(());
                }
            }
        }
    }
    mare.set("_config_keymaps", lua.create_table()?)?;
    mare.set("_config_contexts", lua.create_table()?)?;
    mare.set("_config_components", lua.create_table()?)?;
    mare.set("_in_config", true)?;
    let t_init_files = std::time::Instant::now();
    let r = mare_plugin::config_load::run_init_files(lua, mare, cwd, &files, config_view.as_ref(), errors).await;
    mare_shared::profile::record("config: init files", t_init_files.elapsed());
    mare.set("_in_config", false)?;
    r?;
    if let Some(view) = &config_view {
        mare.set("config", view.get::<Value>("config")?)?;
        mare.set("_config_current_view", view.clone())?;
    }
    if options_proxy.is_some_and(|proxy| mare.get::<Value>("o").ok() == Some(Value::Table(proxy))) {
        mare.set("o", new_options)?;
    }
    // the package declarations of every config file, merged (SPEC §3.3 合并规则)
    mare_plugin::config_load::finalize_packages(mare)?;
    let mut cfg = mare_config::Config {
        value: mare_shared::lua::config_to_json(lua, mare.get::<Value>("config")?)?,
        warnings: vec![],
    };
    if !cfg.value.is_object() {
        cfg.value = serde_json::json!({});
    }
    let sources: Table = mare.get("_sources")?;
    let src = |key: &str, layer: &str| -> mlua::Result<()> {
        let t = lua.create_table()?;
        t.set("layer", layer)?;
        sources.set(key, t)
    };
    for k in cfg.apply_state_defaults() {
        src(&k, "state")?;
    }
    let check: Function = mare.get("_check_config")?;
    for (k, v) in mare_config::env_overrides() {
        let layer = format!("env MARE_{}", k.to_uppercase());
        let values = serde_json::json!({ k.clone(): v.clone() });
        check.call::<()>((mare_shared::lua::config_to_lua(lua, &values)?, layer))?;
        cfg.set_dotted(&k, v);
        src(&k, &format!("env MARE_{}", k.to_uppercase()))?;
    }
    // every leaf of the command-line layer (SPEC 5.8.2 第 4 条; a list is one leaf)
    record_cli_leaves(&src, cli)?;
    // what the checks left of the command-line layer: an invalid declared plugin value is dropped
    let checked: Value = check.call((mare_shared::lua::config_to_lua(lua, cli)?, "cli"))?;
    let cli = match checked {
        Value::Nil => cli.clone(),
        checked => mare_shared::lua::config_to_json(lua, checked)?,
    };
    mare_config::merge_json(&mut cfg.value, cli);
    // the packages' opts, located and checked with the configuration the runtime will use
    mare_plugin::config_load::merge_package_opts(lua, mare, &mut cfg.value, config_view.as_ref())?;
    // If any post-init layer (env, cli, package) failed `plugins.preset` validation, clear any
    // inherited preset so `plugins.preset` behaves as unset ("no preset applies").
    if preset_cleared(lua)
        && let Some(p) = cfg.value.get_mut("plugins").and_then(|v| v.as_object_mut())
    {
        p.remove("preset");
    }
    // refill the table the config API closures write into (no second evaluation of plugin defs)
    let keys: Vec<Value> = c.pairs::<Value, Value>().filter_map(|kv| kv.ok().map(|(k, _)| k)).collect();
    for k in keys {
        c.raw_set(k, Value::Nil)?;
    }
    if let Value::Table(t) = mare_shared::lua::config_to_lua(lua, &cfg.value)? {
        for kv in t.pairs::<Value, Value>() {
            let (k, v) = kv?;
            c.raw_set(k, v)?;
        }
    }
    Ok(cfg.value)
}

fn set_preset_cleared(lua: &mlua::Lua, val: bool) {
    if let Ok(pkg) = lua.globals().get::<Table>("package")
        && let Ok(loaded) = pkg.get::<Table>("loaded")
    {
        let _ = loaded.set("mare.preset_cleared", val);
    }
}

fn preset_cleared(lua: &mlua::Lua) -> bool {
    lua.globals()
        .get::<Table>("package")
        .ok()
        .and_then(|p| p.get::<Table>("loaded").ok())
        .and_then(|l| l.get::<bool>("mare.preset_cleared").ok())
        .unwrap_or(false)
}

fn record_cli_leaves(src: &dyn Fn(&str, &str) -> mlua::Result<()>, cli: &serde_json::Value) -> mlua::Result<()> {
    fn leaves(prefix: &str, v: &serde_json::Value, out: &mut Vec<String>) {
        out.push(prefix.to_string());
        if let Some(obj) = v.as_object() {
            for (k, x) in obj {
                leaves(&format!("{prefix}.{k}"), x, out);
            }
        }
    }
    let mut cli_leaves = vec![];
    for (k, v) in cli.as_object().into_iter().flatten() {
        leaves(k, v, &mut cli_leaves);
    }
    for leaf in cli_leaves {
        src(&leaf, "cli")?;
    }
    Ok(())
}

/// Apply the invocation `--set` layer when `load_init` is false (`--clean` / `--no-plugins`):
/// record its leaf sources, validate/prune via `_check_config`, and publish to `mare.config`.
pub(crate) fn apply_clean_cli(lua: &mlua::Lua, mare: &Table, cli: &serde_json::Value) -> Result<serde_json::Value> {
    if mare.raw_get::<Value>("_sources")?.is_nil() {
        mare.set("_sources", lua.create_table()?)?;
    }
    set_preset_cleared(lua, false);
    let sources: Table = mare.get("_sources")?;
    let src = |key: &str, layer: &str| -> mlua::Result<()> {
        let t = lua.create_table()?;
        t.set("layer", layer)?;
        sources.set(key, t)
    };
    record_cli_leaves(&src, cli)?;
    let check: Function = mare.get("_check_config")?;
    let checked: Value = check.call((mare_shared::lua::config_to_lua(lua, cli)?, "cli"))?;
    let out = match checked {
        Value::Nil => cli.clone(),
        v => mare_shared::lua::config_to_json(lua, v)?,
    };
    mare.set("config", mare_shared::lua::config_to_lua(lua, &out)?)?;
    Ok(out)
}
