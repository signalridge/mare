//! `mare.test` spec execution: the spec report types, snapshot file IO and [`run_spec`].

use mlua::{Lua, Table};

use crate::isolated_env;

/// A single failed case in a `mare.test` spec file.
#[derive(Debug, Clone)]
pub struct SpecFailure {
    pub name: String,
    pub error: String,
}

/// Options controlling `mare.test` spec execution.
#[derive(Debug, Clone, Default)]
pub struct SpecOptions {
    /// Only run test cases whose full name contains this substring.
    pub filter: Option<String>,
    /// Update `.snap` files directly instead of failing or writing `.snap.new`.
    pub update_snapshots: bool,
    /// File path of the spec being executed (used to locate sibling `snapshots/`).
    pub spec_path: Option<std::path::PathBuf>,
}

/// Execution summary of one `*_spec.lua` file via [`run_spec`] or [`run_spec_with_options`].
#[derive(Debug, Clone)]
pub struct SpecReport {
    pub total: usize,
    pub passed: usize,
    pub filtered: usize,
    pub load_error: bool,
    pub failures: Vec<SpecFailure>,
}

fn resolve_snapshot_update_mode(override_update: bool) -> &'static str {
    if override_update {
        return "always";
    }
    if let Ok(val) = std::env::var("MARE_UPDATE_SNAPSHOTS") {
        let lower = val.trim().to_ascii_lowercase();
        match lower.as_str() {
            "always" => return "always",
            "unseen" => return "unseen",
            "new" => return "new",
            "no" => return "no",
            _ => {}
        }
    }
    if std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0" && v != "false") { "no" } else { "new" }
}

pub(crate) fn build_snapshot_io(lua: &Lua) -> mlua::Result<Table> {
    let io_tbl = lua.create_table()?;
    io_tbl.set(
        "read_file",
        mare_shared::lua::reg::internal_sync_fn(lua, |_, path: String| Ok(std::fs::read_to_string(&path).ok()))?,
    )?;
    io_tbl.set(
        "write_file",
        mare_shared::lua::reg::internal_sync_fn(lua, |_, (path, content): (String, String)| {
            let p = std::path::Path::new(&path);
            if let Some(parent) = p.parent()
                && !parent.as_os_str().is_empty()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return Ok((false, Some(e.to_string())));
            }
            match std::fs::write(p, content) {
                Ok(()) => Ok((true, None::<String>)),
                Err(e) => Ok((false, Some(e.to_string()))),
            }
        })?,
    )?;
    io_tbl.set(
        "remove_file",
        mare_shared::lua::reg::internal_sync_fn(lua, |_, path: String| Ok(std::fs::remove_file(&path).is_ok()))?,
    )?;
    io_tbl.set(
        "update_mode",
        mare_shared::lua::reg::internal_sync_fn(lua, |_, override_update: bool| {
            Ok(resolve_snapshot_update_mode(override_update))
        })?,
    )?;
    Ok(io_tbl)
}

/// Execute a single `mare.test` spec chunk in an isolated environment inside `lua`.
///
/// `name` is used as the Lua chunk name (`@{name}`), so syntax and runtime errors include the
/// spec file path and line number.
pub async fn run_spec(lua: &Lua, name: &str, source: &str) -> mlua::Result<SpecReport> {
    let opts = SpecOptions { spec_path: Some(std::path::PathBuf::from(name)), ..Default::default() };
    run_spec_with_options(lua, name, source, &opts).await
}

/// Execute a single `mare.test` spec chunk with explicit [`SpecOptions`].
pub async fn run_spec_with_options(
    lua: &Lua,
    name: &str,
    source: &str,
    opts: &SpecOptions,
) -> mlua::Result<SpecReport> {
    let env = isolated_env(lua)?;
    let chunk = match lua.load(source).set_name(format!("@{name}")).set_environment(env).into_function() {
        Ok(f) => f,
        Err(err) => {
            return Ok(SpecReport {
                total: 0,
                passed: 0,
                filtered: 0,
                load_error: true,
                failures: vec![SpecFailure { name: "<syntax>".into(), error: err.to_string() }],
            });
        }
    };
    let runner: mlua::Function = lua.named_registry_value("mare_test_runner")?;
    let lua_opts = lua.create_table()?;
    if let Some(filter) = &opts.filter {
        lua_opts.set("filter", filter.as_str())?;
    }
    lua_opts.set("update_snapshots", opts.update_snapshots)?;
    if let Some(spec_path) = &opts.spec_path {
        lua_opts.set("spec_path", spec_path.to_string_lossy().into_owned())?;
    }
    let result: Table = runner.call_async((chunk, lua_opts)).await?;
    let total: usize = result.get("total")?;
    let passed: usize = result.get("passed")?;
    let filtered: usize = result.get("filtered").unwrap_or(0);
    let load_error: bool = result.get("load_error").unwrap_or(false);
    let failures_tbl: Table = result.get("failures")?;
    let mut failures = Vec::new();
    for entry in failures_tbl.sequence_values::<Table>() {
        let entry = entry?;
        failures.push(SpecFailure { name: entry.get("name")?, error: entry.get("error")? });
    }
    Ok(SpecReport { total, passed, filtered, load_error, failures })
}
