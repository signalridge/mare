//! The `mare` global: [`install`] puts every primitive, sub-table and scalar field into a VM.

use std::path::PathBuf;
use std::sync::Arc;

use mlua::{Lua, Table};

use crate::hostname::os_hostname;
use crate::preset_texts::test_chunk;
use crate::spec_runner::build_snapshot_io;
use crate::vm::{freeze_stdlib, redirect_lua_stdout, text_only_loaders};
use crate::{Mode, config_origin, engines, flags, pkg_binding, runtime, test_host};

/// Built-in subagent global table and service namespace (`mare.subagent` / `contracts/subagent.lua`).
pub const SUBAGENT_GLOBAL_NAME: &str = "subagent";
/// Built-in webserver global table and service namespace (`mare.webserver` / `contracts/webserver.lua`).
pub const WEBSERVER_GLOBAL_NAME: &str = "webserver";

pub struct Env {
    pub cwd: PathBuf,
    pub mode: Mode,
    pub ui: Arc<mare_shared::ui::UiShared>,
    pub config: serde_json::Value,
    pub args: serde_json::Value,
}

/// Install every primitive into `lua` as the global `mare`.
pub fn install(lua: &Lua, env: &Env) -> mlua::Result<Table> {
    let mare = lua.create_table()?;
    use mare_binding::*;
    task::install(lua, &mare)?;
    mare_binding::time::install(lua, &mare)?;
    proc::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    job::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    fs::install(lua, &mare, env.cwd.clone())?;
    http::install(lua, &mare)?;
    mare_binding::snapshot::install(lua, &mare)?;
    mare_binding::activity::install(lua, &mare)?;
    flags::install(lua, &mare, env.args.get("flags"))?;
    pkg_binding::install(lua, &mare)?;
    mare_binding::mcp::install(lua, &mare)?;
    mare_binding::filelock::install(lua, &mare)?;
    mare_binding::statefile::install(lua, &mare)?;
    mare_binding::spill::install(lua, &mare, env.cwd.clone())?;
    net_unix::install(lua, &mare)?;
    peers::install(lua, &mare)?;
    codec::install(lua, &mare)?;
    approval::install(lua, &mare)?;
    streaming::install(lua, &mare)?;
    text::install(lua, &mare, env.cwd.clone())?;
    mare_binding::projection::install(lua, &mare)?;
    store::install(lua, &mare)?;
    let core = mare_shared::lua::core::ensure(lua)?;
    engines::i18n::install(lua, &mare, &env.ui)?;
    let ui_table = engines::ui::install(lua, &mare, env.ui.clone())?;
    engines::keymap::install(lua, &mare, &ui_table)?;
    let snapshot_io = build_snapshot_io(lua)?;
    let test_host_factory = test_host::build_factory(lua)?;
    let (test_table, test_runner): (Table, mlua::Function) =
        lua.load(test_chunk().as_ref()).set_name("@preset/test.lua").call((snapshot_io, core, test_host_factory))?;
    mare.set("test", test_table.clone())?;
    lua.globals().get::<Table>("package")?.get::<Table>("loaded")?.set("mare.test", test_table)?;
    lua.set_named_registry_value("mare_test_runner", test_runner)?;
    image::install(lua, &mare, env.cwd.clone())?;
    mare_binding::clipboard::install(lua, &mare, env.ui.clone())?;
    pty::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    sandbox::install(lua, &mare)?;
    workspace::install(lua, &mare, env.cwd.clone())?;
    target::install(lua, &mare)?;
    exec_ctx::install(lua, &mare)?;

    mare.set("version", env!("CARGO_PKG_VERSION"))?;
    let semver_tbl = lua.create_table()?;
    mare_shared::lua::reg::set_sync_fn(lua, &semver_tbl, "mare.semver", "compare", |_, (a, b): (String, String)| {
        Ok(mare_shared::version::compare(&a, &b).map(|ord| match ord {
            std::cmp::Ordering::Less => -1i8,
            std::cmp::Ordering::Equal => 0i8,
            std::cmp::Ordering::Greater => 1i8,
        }))
    })?;
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &semver_tbl,
        "mare.semver",
        "is_newer",
        |_, (candidate, current): (String, String)| Ok(mare_shared::version::is_newer_semver(&candidate, &current)),
    )?;
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &semver_tbl,
        "mare.semver",
        "is_newer_release",
        |_, (candidate, current): (String, String)| Ok(mare_shared::version::is_newer_release(&candidate, &current)),
    )?;
    mare.set("semver", semver_tbl)?;
    mare.set("api_version", env!("MARE_API_VERSION"))?;
    // development builds (tests, `cargo run`) — e.g. no automatic update check from them
    mare.set("debug_build", cfg!(debug_assertions))?;
    mare.set("cwd", env.cwd.to_string_lossy().into_owned())?;
    mare.set("mode", env.mode.as_str())?;
    mare.set("pid", std::process::id())?;
    mare.set("os", std::env::consts::OS)?;
    mare.set("arch", std::env::consts::ARCH)?;
    let config = match mare_shared::lua::json_to_lua(lua, &env.config)? {
        mlua::Value::Table(t) => t,
        _ => lua.create_table()?,
    };
    mare.set("config", config.clone())?;
    mare.set("args", mare_shared::lua::json_to_lua(lua, &env.args)?)?;
    let paths = lua.create_table()?;
    paths.set("config", mare_shared::paths::config_dir().to_string_lossy().into_owned())?;
    paths.set("state", mare_shared::paths::state_dir().to_string_lossy().into_owned())?;
    paths.set("data", mare_shared::paths::data_dir().to_string_lossy().into_owned())?;
    paths.set("auth", mare_shared::paths::auth_file().to_string_lossy().into_owned())?;
    paths.set("sessions", mare_shared::paths::sessions_dir().to_string_lossy().into_owned())?;
    paths.set("packages", mare_shared::paths::packages_dir().to_string_lossy().into_owned())?;
    paths.set("runtime", runtime::dir().to_string_lossy().into_owned())?;
    paths.set("log", mare_shared::paths::log_dir().to_string_lossy().into_owned())?;
    paths.set("crashes", mare_shared::paths::crash_dir().to_string_lossy().into_owned())?;
    mare.set("paths", paths)?;
    let install_tbl = lua.create_table()?;
    install_tbl.set(
        "channel",
        mare_shared::lua::reg::sync_fn(lua, "mare.install.channel", |_, ()| {
            Ok(crate::install::InstallInfo::detect_current().channel.as_str())
        })?,
    )?;
    install_tbl.set(
        "info",
        mare_shared::lua::reg::sync_fn(lua, "mare.install.info", |lua, method: Option<String>| {
            let info = match method.as_deref().and_then(crate::install::InstallChannel::parse_method) {
                Some(ch) => crate::install::InstallInfo::for_channel(ch),
                None => crate::install::InstallInfo::detect_current(),
            };
            mare_shared::lua::json_to_lua(lua, &serde_json::to_value(&info).map_err(mare_shared::lua::rt_err)?)
        })?,
    )?;
    install_tbl.set(
        "update_command",
        mare_shared::lua::reg::sync_fn(lua, "mare.install.update_command", |_, ()| {
            Ok(crate::install::InstallInfo::detect_current().command)
        })?,
    )?;
    install_tbl.set(
        "is_managed",
        mare_shared::lua::reg::sync_fn(lua, "mare.install.is_managed", |_, ()| {
            Ok(crate::install::InstallInfo::detect_current().managed)
        })?,
    )?;
    install_tbl.set(
        "update_check_disabled",
        mare_shared::lua::reg::sync_fn(lua, "mare.install.update_check_disabled", |_, ()| {
            Ok(mare_shared::env::is_update_check_disabled_env())
        })?,
    )?;
    install_tbl.set(
        "policy",
        mare_shared::lua::reg::sync_fn(
            lua,
            "mare.install.policy",
            |lua, (config_update_check, plugin_enabled): (mlua::Value, Option<bool>)| {
                let cfg_val = match config_update_check {
                    mlua::Value::Nil => None,
                    v => Some(mare_shared::lua::lua_to_json(lua, v)?),
                };
                Ok(crate::install::UpdatePolicy::resolve(
                    cfg_val.as_ref(),
                    plugin_enabled,
                    mare_shared::env::is_update_check_disabled_env(),
                )
                .as_str())
            },
        )?,
    )?;
    install_tbl.set(
        "stage_update",
        mare_shared::lua::reg::async_fn(lua, "mare.install.stage_update", |lua, api_url: Option<String>| async move {
            let info = crate::install::InstallInfo::detect_current();
            if info.managed {
                return mare_shared::lua::json_to_lua(
                    &lua,
                    &serde_json::json!({ "ok": false, "error": "managed install channel cannot self-stage" }),
                );
            }
            let url = crate::update::resolve_api_url(api_url.as_deref());
            let exe = std::env::current_exe().map_err(mare_shared::lua::rt_err)?;
            let out = match crate::update::check_latest_release(&url, env!("CARGO_PKG_VERSION")).await {
                Ok(rel) if !rel.newer => serde_json::json!({ "ok": true, "up_to_date": true }),
                Ok(rel) => {
                    match crate::update::stage_release(
                        &rel,
                        &url,
                        &crate::update::staging_dir_for(&exe),
                        &exe,
                        info.channel,
                    )
                    .await
                    {
                        Ok(staged) => serde_json::json!({ "ok": true, "staged": staged }),
                        Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
                    }
                }
                Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
            };
            mare_shared::lua::json_to_lua(&lua, &out)
        })?,
    )?;
    mare.set("install", install_tbl)?;
    let rr = mare_shared::project::resource_root(&env.cwd);
    let project = lua.create_table()?;
    project.set("root", rr.root.as_ref().map(|p| p.to_string_lossy().into_owned()))?;
    project.set("start", rr.start.to_string_lossy().into_owned())?;
    project.set("ignored", rr.ignored.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())?;
    project.set("rejected", rr.rejected.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())?;
    mare.set("project", project)?;
    // mare.env: callable (`mare.env("HOME")`) plus helpers (`mare.env.hostname()`, ...)
    let envt = lua.create_table()?;
    mare_shared::lua::reg::set_sync_fn(lua, &envt, "mare.env", "get", |_, k: String| {
        Ok(mare_shared::term_env::var(&k))
    })?;
    mare_shared::lua::reg::set_sync_fn(lua, &envt, "mare.env", "hostname", |_, ()| {
        os_hostname().map_err(|e| mlua::Error::external(format!("mare.env.hostname failed: {e}")))
    })?;
    mare_shared::lua::reg::set_sync_fn(lua, &envt, "mare.env", "languages", |lua, ()| {
        lua.create_sequence_from(os_languages::os_languages().iter().map(String::as_str))
    })?;
    envt.set("os", std::env::consts::OS)?;
    envt.set("arch", std::env::consts::ARCH)?;
    envt.set("home", dirs::home_dir().map(|p| p.to_string_lossy().into_owned()))?;
    let envmeta = lua.create_table()?;
    envmeta.set(
        "__call",
        mare_shared::lua::reg::sync_fn(lua, "mare.env.__call", |_, (_, k): (mlua::Value, String)| {
            Ok(mare_shared::term_env::var(&k))
        })?,
    )?;
    envt.set_metatable(Some(envmeta))?;
    mare.set("env", envt)?;
    mare_shared::lua::reg::set_sync_fn(lua, &mare, "mare", "log", |_, (level, msg): (String, String)| {
        match level.as_str() {
            "error" => tracing::error!(target: "lua", "{msg}"),
            "warn" => tracing::warn!(target: "lua", "{msg}"),
            "debug" => tracing::debug!(target: "lua", "{msg}"),
            _ => tracing::info!(target: "lua", "{msg}"),
        }
        Ok(())
    })?;
    // date(fmt?) -> local time string (strftime), e.g. "%Y-%m-%d"
    mare_shared::lua::reg::set_sync_fn(lua, &mare, "mare", "date", |_, (fmt, ms): (Option<String>, Option<f64>)| {
        let ts = match ms {
            Some(ms) => jiff::Timestamp::from_millisecond(ms as i64).map_err(mare_shared::lua::rt_err)?,
            None => jiff::Timestamp::now(),
        };
        let z = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
        Ok(z.strftime(fmt.as_deref().unwrap_or("%Y-%m-%d %H:%M:%S")).to_string())
    })?;
    config_origin::install(lua, &mare)?;
    // small std additions used by plugins (documented in types/mare/std.lua)
    lua.load(include_str!("../preset/core_table.lua")).set_name("@core/table").exec()?;
    // mare.caller_site(): "file:line" of the nearest caller outside the core prelude (for `/config`
    // sources, Neovim `:verbose set` style). The debug library isn't loaded, so ask mlua.
    // `mare.caller_site(skip)` skips that many more frames first: a plugin's `config_api` function
    // names its caller's line, not its own.
    mare_shared::lua::reg::set_sync_fn(lua, &mare, "mare", "caller_site", |lua, skip: Option<usize>| {
        let mut to_skip = skip.unwrap_or(0).min(16);
        for level in 1..32 {
            let entry = lua.inspect_stack(level, |d| {
                let src = d.source();
                let s = src.source.as_deref().unwrap_or("").to_owned();
                let line = d.current_line().unwrap_or(0);
                (s, line)
            });
            let Some((s, line)) = entry else { break };
            if s == "@core/reg_clean" {
                continue;
            }
            if to_skip > 0 {
                to_skip -= 1;
                continue;
            }
            if s.starts_with('@') && !s.starts_with("@core/") && !s.starts_with("@preset/") {
                return Ok(Some(format!("{}:{}", &s[1..], line)));
            }
        }
        Ok(None)
    })?;
    engines::config::install(lua, &mare, &config)?;
    lua.globals().set("mare", mare.clone())?;
    lua.globals().set("ui", mare.get::<Table>("ui")?)?;
    text_only_loaders(lua)?;
    if matches!(env.mode, Mode::Json | Mode::Rpc | Mode::Acp) {
        redirect_lua_stdout(lua)?;
    }
    freeze_stdlib(lua)?;
    Ok(mare)
}
