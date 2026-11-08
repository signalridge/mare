//! Run init.lua in a short-lived VM (for `mare pkg` / `mare doctor`) and install the config
//! functions plugins declare in `config_api`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mare_config::Config;
use serde_json::{Map, Value};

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
    // plugin default opts, for typo / type warnings in mare.plugin(name, opts) (SPEC §9.1)
    let defaults: mlua::Table = match mare.get::<mlua::Value>("_plugin_defaults")? {
        mlua::Value::Table(t) => t,
        _ => {
            let t = lua.create_table()?;
            mare.set("_plugin_defaults", t.clone())?;
            t
        }
    };
    for src in crate::loader::discover(&Value::Object(Map::new()), cwd, project_trusted, false) {
        let Ok(code) = src.bytes(lua) else { continue };
        let mode =
            if code.starts_with(b"\x1bLua") { mlua::chunk::ChunkMode::Binary } else { mlua::chunk::ChunkMode::Text };
        let def: mlua::Result<mlua::Table> = lua
            .load(&code[..])
            .set_mode(mode)
            .set_name(src.chunk_name())
            .set_environment(mare_shared::lua::isolated_env(lua)?)
            .eval();
        let Ok(def) = def else { continue };
        let name: String = def.get::<Option<String>>("name").ok().flatten().unwrap_or_else(|| src.name_hint.clone());
        let opts = match def.get::<mlua::Value>("config") {
            Ok(mlua::Value::Table(t)) => t,
            _ => lua.create_table()?,
        };
        defaults.set(name, opts)?;
        if let Ok(mlua::Value::Table(api)) = def.get::<mlua::Value>("config_api") {
            apis.push(api)?;
        }
    }
    lua.load(mare_config::PLUGIN_CONFIG_API).set_name("@core/plugin_config_api").call::<()>((
        mare.clone(),
        c.clone(),
        apis,
    ))?;
    Ok(())
}

/// Merge the package declarations the config files made (`mare.packages`, SPEC §3.3): once per
/// evaluation, after every config file ran.
pub fn finalize_packages(mare: &mlua::Table) -> mlua::Result<()> {
    if let Ok(f) = mare.get::<mlua::Function>("_finalize_packages") {
        f.call::<()>(())?;
    }
    Ok(())
}

/// Run `init.lua` (and the trusted project's `.mare/init.lua`) and collect the settings.
pub async fn load(cwd: &Path, project_trusted: bool) -> Result<Config> {
    let mut files = vec![mare_config::user_init()];
    if project_trusted {
        files.push(cwd.join(".mare/init.lua"));
    }
    load_files(cwd, &files).await
}

pub async fn load_files(cwd: &Path, files: &[PathBuf]) -> Result<Config> {
    let lua = crate::new_lua()?;
    let env = crate::Env {
        cwd: cwd.to_path_buf(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: Value::Object(Map::new()),
        args: Value::Null,
    };
    let mare = crate::install(&lua, &env)?;
    let trusted = files.len() > 1;
    install_plugin_config_apis(&lua, &mare, &mare.get::<mlua::Table>("config")?, cwd, trusted)?;
    for (i, f) in files.iter().enumerate() {
        if !f.exists() {
            continue;
        }
        mare.set("_layer", if i == 0 { "user" } else { "project" })?;
        let code = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        lua.load(&code)
            .set_name(format!("@{}", f.display()))
            .set_environment(mare_shared::lua::isolated_env(&lua)?)
            .exec_async()
            .await
            .map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
    }
    finalize_packages(&mare)?;
    let c: mlua::Value = mare.get("config")?;
    let value = mare_shared::lua::lua_to_json(&lua, c)?;
    let warnings: Vec<String> = mare.get::<Option<Vec<String>>>("_warnings")?.unwrap_or_default();
    let mut cfg = Config { value: if value.is_object() { value } else { Value::Object(Map::new()) }, warnings };
    cfg.apply_state_defaults();
    for (k, v) in mare_config::env_overrides() {
        cfg.set_dotted(&k, v);
    }
    Ok(cfg)
}
