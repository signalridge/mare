//! Core Lua configuration engine loader (`config_api`, `config_packages`, `config_introspect`,
//! `config_txn`, `plugin_config_api`).
//!
//! Release builds embed precompiled Lua 5.5 bytecode produced by `build.rs`; debug builds load
//! source text directly from `mare_config`. Loaded chunks are cached on `core.config` so
//! `/reload config` never re-parses or re-loads bytecode.

use mlua::{Function, Lua, Table, Value};

#[cfg(not(debug_assertions))]
mod bytecode {
    pub const CONFIG_API: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_api.luac"));
    pub const CONFIG_API_UI_LAYOUT: &[u8] =
        include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_api_ui_layout.luac"));
    pub const CONFIG_API_APPEARANCE: &[u8] =
        include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_api_appearance.luac"));
    pub const CONFIG_API_INVOCATION: &[u8] =
        include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_api_invocation.luac"));
    pub const CONFIG_API_VALIDATE: &[u8] =
        include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_api_validate.luac"));
    pub const CONFIG_PACKAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_packages.luac"));
    pub const CONFIG_INTROSPECT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_introspect.luac"));
    pub const CONFIG_TXN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/config_txn.luac"));
    pub const PLUGIN_CONFIG_API: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bytecode/plugin_config_api.luac"));
}

#[cfg(debug_assertions)]
mod bytecode {
    pub const CONFIG_API: &[u8] = mare_config::CONFIG_API.as_bytes();
    pub const CONFIG_API_UI_LAYOUT: &[u8] = mare_config::CONFIG_API_UI_LAYOUT.as_bytes();
    pub const CONFIG_API_APPEARANCE: &[u8] = mare_config::CONFIG_API_APPEARANCE.as_bytes();
    pub const CONFIG_API_INVOCATION: &[u8] = mare_config::CONFIG_API_INVOCATION.as_bytes();
    pub const CONFIG_API_VALIDATE: &[u8] = mare_config::CONFIG_API_VALIDATE.as_bytes();
    pub const CONFIG_PACKAGES: &[u8] = mare_config::CONFIG_PACKAGES.as_bytes();
    pub const CONFIG_INTROSPECT: &[u8] = mare_config::CONFIG_INTROSPECT.as_bytes();
    pub const CONFIG_TXN: &[u8] = mare_config::CONFIG_TXN.as_bytes();
    pub const PLUGIN_CONFIG_API: &[u8] = mare_config::PLUGIN_CONFIG_API.as_bytes();
}

fn cached_chunk(lua: &Lua, cfg: &Table, key: &str, name: &str, bytes: &[u8]) -> mlua::Result<Function> {
    if let Value::Function(f) = cfg.raw_get::<Value>(key)? {
        return Ok(f);
    }
    let f = lua.load(bytes).set_name(name).into_function()?;
    cfg.raw_set(key, f.clone())?;
    Ok(f)
}

/// Evaluate [`mare_config::CONFIG_API`] with
/// `(mare, config, core, ui_layout_factory, validate_factory, appearance_factory, invocation_factory)`
/// without touching `package.preload`.
pub fn load_config_api(lua: &Lua, mare: &Table, config: &Table) -> mlua::Result<()> {
    let core = mare_shared::lua::core::ensure(lua)?;
    let cfg = mare_shared::lua::core::config::handle(lua)?;
    let ui_layout: Function = match cfg.raw_get::<Value>("ui_layout_factory")? {
        Value::Function(f) => f,
        _ => {
            let f: Function = lua.load(bytecode::CONFIG_API_UI_LAYOUT).set_name("@core/config_api_ui_layout").eval()?;
            cfg.raw_set("ui_layout_factory", f.clone())?;
            f
        }
    };
    let validate: Function = match cfg.raw_get::<Value>("validate_factory")? {
        Value::Function(f) => f,
        _ => {
            let f: Function = lua.load(bytecode::CONFIG_API_VALIDATE).set_name("@core/config_api_validate").eval()?;
            cfg.raw_set("validate_factory", f.clone())?;
            f
        }
    };
    let appearance: Function = match cfg.raw_get::<Value>("appearance_factory")? {
        Value::Function(f) => f,
        _ => {
            let f: Function =
                lua.load(bytecode::CONFIG_API_APPEARANCE).set_name("@core/config_api_appearance").eval()?;
            cfg.raw_set("appearance_factory", f.clone())?;
            f
        }
    };
    let invocation: Function = match cfg.raw_get::<Value>("invocation_factory")? {
        Value::Function(f) => f,
        _ => {
            let f: Function =
                lua.load(bytecode::CONFIG_API_INVOCATION).set_name("@core/config_api_invocation").eval()?;
            cfg.raw_set("invocation_factory", f.clone())?;
            f
        }
    };
    let chunk = cached_chunk(lua, &cfg, "config_api_chunk", "@core/config_api", bytecode::CONFIG_API)?;
    chunk.call::<()>((mare.clone(), config.clone(), core, ui_layout, validate, appearance, invocation))
}

/// Evaluate [`mare_config::CONFIG_PACKAGES`] with `(mare, config, core)`.
pub fn load_config_packages(lua: &Lua, mare: &Table, config: &Table) -> mlua::Result<()> {
    let core = mare_shared::lua::core::ensure(lua)?;
    let cfg = mare_shared::lua::core::config::handle(lua)?;
    let chunk = cached_chunk(lua, &cfg, "config_packages_chunk", "@core/config_packages", bytecode::CONFIG_PACKAGES)?;
    chunk.call::<()>((mare.clone(), config.clone(), core))
}

/// Evaluate [`mare_config::CONFIG_INTROSPECT`] with `(mare, core)`.
pub fn load_config_introspect(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let core = mare_shared::lua::core::ensure(lua)?;
    lua.load(bytecode::CONFIG_INTROSPECT).set_name("@core/config_introspect").call::<()>((mare.clone(), core))
}

/// Evaluate [`mare_config::PLUGIN_CONFIG_API`] with `(mare, config, apis, core)`.
pub fn load_plugin_config_api(lua: &Lua, mare: &Table, config: &Table, apis: Table) -> mlua::Result<()> {
    let core = mare_shared::lua::core::ensure(lua)?;
    let cfg = mare_shared::lua::core::config::handle(lua)?;
    let chunk =
        cached_chunk(lua, &cfg, "plugin_config_api_chunk", "@core/plugin_config_api", bytecode::PLUGIN_CONFIG_API)?;
    chunk.call::<()>((mare.clone(), config.clone(), apis, core))
}

/// Evaluate [`mare_config::CONFIG_TXN`] with `(mare, core)`.
pub fn load_config_txn(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let core = mare_shared::lua::core::ensure(lua)?;
    let cfg = mare_shared::lua::core::config::handle(lua)?;
    let chunk = cached_chunk(lua, &cfg, "config_txn_chunk", "@core/config_txn", bytecode::CONFIG_TXN)?;
    chunk.call::<()>((mare.clone(), core))
}

/// Install the core configuration Lua chunks into `lua` during `mare_plugin::install`.
pub fn install(lua: &Lua, mare: &Table, config: &Table) -> mlua::Result<()> {
    load_config_api(lua, mare, config)?;
    load_config_packages(lua, mare, config)?;
    load_config_introspect(lua, mare)?;
    mare_shared::lua::core::config::set_fresh_install_config(lua, Some(config))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn generated_config_artifacts_match_registry() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        let cfg = lua.create_table().unwrap();
        super::load_config_api(&lua, &mare, &cfg).unwrap();

        let options: mlua::Table = mare.get("options").unwrap();
        let mut rows: Vec<(String, String, String)> = vec![];
        for pair in options.pairs::<String, mlua::Table>() {
            let (name, o) = pair.unwrap();
            let luals = match o.get::<mlua::Value>("luals_type").unwrap() {
                mlua::Value::String(s) => s.to_str().unwrap().to_string(),
                _ => match o.get::<mlua::Value>("type").unwrap() {
                    mlua::Value::String(s) => s.to_str().unwrap().to_string(),
                    mlua::Value::Table(t) => {
                        t.sequence_values::<String>().map(|r| r.unwrap()).collect::<Vec<_>>().join("|")
                    }
                    other => panic!("unexpected option type for {name}: {other:?}"),
                },
            };
            let raw_desc = o.get::<Option<String>>("desc").unwrap().unwrap_or_default();
            let desc = raw_desc.split(['\t', '\r', '\n']).collect::<Vec<_>>().join(" ");
            let desc = desc.trim().to_string();
            rows.push((name, luals, desc));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));

        // 1. CORE_OPTIONS matches the registry.
        let expected_core: Vec<&str> = rows.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(mare_config::CORE_OPTIONS, expected_core.as_slice(), "CORE_OPTIONS drifted from config_api.lua");

        // 2. Checked-in SetupOpts in preset/types/mare/config.lua matches registry
        use std::fmt::Write as _;
        let mut expected_block =
            String::from("-- BEGIN GENERATED SetupOpts (scripts/gen_options.py)\n---@class (exact) mare.SetupOpts\n");
        for (name, luals, desc) in &rows {
            if desc.is_empty() {
                let _ = writeln!(expected_block, "---@field {name}? {luals}");
            } else {
                let _ = writeln!(expected_block, "---@field {name}? {luals} {desc}");
            }
        }
        expected_block.push_str("-- END GENERATED SetupOpts");

        let config_lua_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/types/mare/config.lua");
        let config_lua = std::fs::read_to_string(&config_lua_path).unwrap();
        let begin = "-- BEGIN GENERATED SetupOpts (scripts/gen_options.py)";
        let end = "-- END GENERATED SetupOpts";
        let start_idx = config_lua.find(begin).expect("SetupOpts begin marker");
        let end_idx = config_lua.find(end).expect("SetupOpts end marker") + end.len();
        assert_eq!(
            &config_lua[start_idx..end_idx],
            expected_block,
            "SetupOpts in preset/types/mare/config.lua drifted from config_api.lua; run `python3 scripts/gen_options.py`"
        );
    }
}
