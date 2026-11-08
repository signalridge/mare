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
    for src in crate::loader::discover(&Value::Object(Map::new()), cwd, project_trusted, false) {
        let Ok(code) = src.read() else { continue };
        let def: mlua::Result<mlua::Table> =
            lua.load(&code).set_name(src.chunk_name()).set_environment(mare_shared::lua::isolated_env(lua)?).eval();
        if let Ok(def) = def
            && let Ok(mlua::Value::Table(api)) = def.get::<mlua::Value>("config_api")
        {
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
    for f in files {
        if !f.exists() {
            continue;
        }
        let code = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        lua.load(&code)
            .set_name(format!("@{}", f.display()))
            .set_environment(mare_shared::lua::isolated_env(&lua)?)
            .exec_async()
            .await
            .map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
    }
    let c: mlua::Value = mare.get("config")?;
    let value = mare_shared::lua::lua_to_json(&lua, c)?;
    let mut cfg = Config { value: if value.is_object() { value } else { Value::Object(Map::new()) } };
    cfg.apply_state_defaults();
    Ok(cfg)
}
