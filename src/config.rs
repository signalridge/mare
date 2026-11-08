//! Configuration is Lua (SPEC §9): `~/.config/mare/init.lua`, then a trusted project's
//! `.mare/init.lua`. Both run in a short-lived VM with the full `mare` API; the config calls
//! (`mare.setup`, `mare.plugin`, `mare.packages`, plus whatever plugins declare in `config_api`,
//! record plain data, which becomes the JSON config handed to the host and `mare pkg`.
//!
//! Runtime choices (`/model`, `/effort`, …) are persisted to `~/.local/state/mare/state.json`
//! and used as defaults on the next start; values set explicitly in init.lua win.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Map, Value};

#[derive(Clone, Debug)]
pub struct Config {
    pub value: Value,
}

impl Default for Config {
    fn default() -> Self {
        Config { value: Value::Object(Map::new()) }
    }
}

/// Install the `config_api` functions declared by plugin definitions:
/// `config_api = { ["tool.command"] = function(C, def) ... end }` becomes `mare.tool.command(def)`,
/// writing into the config table `C`. Later definitions win on name clashes.
pub const PLUGIN_CONFIG_API: &str = r#"
local mare, C, apis = ...
for _, api in ipairs(apis) do
  for path, fn in pairs(api) do
    local t, last = mare, nil
    local parts = {}
    for seg in string.gmatch(path, "[^%.]+") do parts[#parts + 1] = seg end
    for i = 1, #parts - 1 do
      t[parts[i]] = t[parts[i]] or {}
      t = t[parts[i]]
    end
    last = parts[#parts]
    t[last] = function(...) return fn(C, ...) end
  end
end
"#;

/// Config API installed into every VM (config VM and host VM). `C` is the table that collects
/// settings (in the host VM it is the live `mare.config`).
pub const CONFIG_API: &str = r#"
local mare, C = ...
local function merge(dst, src)
  for k, v in pairs(src) do
    if type(v) == "table" and type(dst[k]) == "table" and #v == 0 and next(v) ~= nil then
      merge(dst[k], v)
    else
      dst[k] = v
    end
  end
end
--- mare.setup { model = ..., effort = ..., keys = {...}, theme = {...}, models = {...} }
function mare.setup(t) merge(C, t) end
--- mare.plugin(name, overrides): override a plugin's default config
function mare.plugin(name, t)
  C.plugins = C.plugins or {}
  C.plugins[name] = C.plugins[name] or {}
  merge(C.plugins[name], t or {})
end
--- mare.packages { { "owner/repo", only = {...}, rev = "v1" }, ... }
function mare.packages(list)
  C.packages = C.packages or {}
  for _, p in ipairs(list) do
    if type(p) == "string" then p = { p } end
    local e = {}
    for k, v in pairs(p) do
      if type(k) == "string" then e[k] = v end
    end
    e.name = p[1] or p.name
    table.insert(C.packages, e)
  end
end
-- Feature-specific config functions (mare.tool.command, mare.model, …) are not defined
-- here: plugins declare them in their `config_api` field and the core installs them
-- (see install_plugin_config_api), so the kernel stays free of feature knowledge.
"#;

/// Evaluate plugin definitions (builtin, user, trusted project) and install the config functions
/// they declare in `config_api`, so init.lua can call e.g. `mare.tool.command{...}`.
pub fn install_plugin_config_apis(
    lua: &mlua::Lua,
    mare: &mlua::Table,
    c: &mlua::Table,
    cwd: &Path,
    project_trusted: bool,
) -> Result<()> {
    let apis = lua.create_table()?;
    for src in crate::kernel::loader::discover(&Value::Object(Map::new()), cwd, project_trusted, false) {
        let Ok(code) = src.read() else { continue };
        let def: mlua::Result<mlua::Table> =
            lua.load(&code).set_name(src.chunk_name()).set_environment(crate::lua::isolated_env(lua)?).eval();
        if let Ok(def) = def
            && let Ok(mlua::Value::Table(api)) = def.get::<mlua::Value>("config_api")
        {
            apis.push(api)?;
        }
    }
    lua.load(PLUGIN_CONFIG_API).set_name("@core/plugin_config_api").call::<()>((mare.clone(), c.clone(), apis))?;
    Ok(())
}

pub fn user_init() -> PathBuf {
    crate::paths::config_dir().join("init.lua")
}

pub fn state_file() -> PathBuf {
    crate::paths::state_dir().join("state.json")
}

impl Config {
    /// Run `init.lua` (and the trusted project's `.mare/init.lua`) and collect the settings.
    pub async fn load(cwd: &Path, project_trusted: bool) -> Result<Config> {
        let mut files = vec![user_init()];
        if project_trusted {
            files.push(cwd.join(".mare/init.lua"));
        }
        Self::load_files(cwd, &files).await
    }

    pub async fn load_files(cwd: &Path, files: &[PathBuf]) -> Result<Config> {
        let lua = crate::lua::new_lua()?;
        let env = crate::lua::Env {
            cwd: cwd.to_path_buf(),
            mode: crate::lua::Mode::Child,
            ui: crate::lua::ui::UiShared::new(),
            config: Value::Object(Map::new()),
            args: Value::Null,
        };
        let mare = crate::lua::install(&lua, &env)?;
        let trusted = files.len() > 1;
        install_plugin_config_apis(&lua, &mare, &mare.get::<mlua::Table>("config")?, cwd, trusted)?;
        for f in files {
            if !f.exists() {
                continue;
            }
            let code = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
            lua.load(&code)
                .set_name(format!("@{}", f.display()))
                .set_environment(crate::lua::isolated_env(&lua)?)
                .exec_async()
                .await
                .map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
        }
        let c: mlua::Value = mare.get("config")?;
        let value = crate::lua::util::lua_to_json(&lua, c)?;
        let mut cfg = Config { value: if value.is_object() { value } else { Value::Object(Map::new()) } };
        cfg.apply_state_defaults();
        Ok(cfg)
    }

    /// Fill unset keys from state.json (runtime choices persisted by plugins, e.g. `/model`).
    /// Generic: whatever top-level keys plugins stored there; explicit init.lua values win.
    pub fn apply_state_defaults(&mut self) {
        let Some(serde_json::Value::Object(state)) = read_state() else { return };
        let obj = self.value.as_object_mut().unwrap();
        for (key, v) in state {
            obj.entry(key).or_insert(v);
        }
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.value.get(key).and_then(|v| v.as_str())
    }

    /// Set a dotted key like `plugins.tools.edit_mode`.
    pub fn set_dotted(&mut self, key: &str, value: Value) {
        let parts: Vec<&str> = key.split('.').collect();
        let mut cur = &mut self.value;
        for p in &parts[..parts.len() - 1] {
            if !cur.get(*p).is_some_and(|v| v.is_object()) {
                cur[*p] = Value::Object(Map::new());
            }
            cur = cur.get_mut(*p).unwrap();
        }
        cur[parts[parts.len() - 1]] = value;
    }
}

pub fn read_state() -> Option<Value> {
    std::fs::read_to_string(state_file()).ok().and_then(|s| serde_json::from_str(&s).ok())
}

/// Parse `key=value` CLI overrides; value is parsed as JSON when possible, else a string.
pub fn parse_override(s: &str) -> Option<(String, Value)> {
    let (k, v) = s.split_once('=')?;
    let value = serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.to_string()));
    Some((k.trim().to_string(), value))
}

pub fn merge_json(base: &mut Value, other: Value) {
    match (base, other) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) if bv.is_object() && v.is_object() => merge_json(bv, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}
