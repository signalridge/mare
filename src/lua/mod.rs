//! Primitives exposed to Lua as the global `mare` table.

pub mod agent;
pub mod codec;
pub mod fs;
pub mod http;
pub mod image;
pub mod proc;
pub mod pty;
pub mod sandbox;
pub mod store;
pub mod task;
pub mod text;
pub mod ui;
pub mod util;
pub mod workspace;

use std::path::PathBuf;
use std::sync::Arc;

use mlua::{Lua, Table};

/// How mare is running; plugins adapt (e.g. no UI in print mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Tui,
    Print,
    Json,
    Rpc,
    Acp,
    Child,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Tui => "tui",
            Mode::Print => "print",
            Mode::Json => "json",
            Mode::Rpc => "rpc",
            Mode::Acp => "acp",
            Mode::Child => "child",
        }
    }
}

pub struct Env {
    pub cwd: PathBuf,
    pub mode: Mode,
    pub ui: Arc<ui::UiShared>,
    pub config: serde_json::Value,
    pub args: serde_json::Value,
}

pub fn new_lua() -> mlua::Result<Lua> {
    Ok(Lua::new())
}

/// Watchdog for the main VM: a runaway plugin callback (e.g. an infinite loop) would freeze
/// the single-threaded runtime. The runtime stamps `progress` from a tick task (which can only
/// run while Lua is yielded); the instruction hook aborts the running Lua code when the stamp
/// has stayed stale for `limit` while Lua kept executing.
pub fn install_watchdog(lua: &Lua, limit: std::time::Duration) -> mlua::Result<Arc<std::sync::atomic::AtomicU64>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    let start = std::time::Instant::now();
    let progress = Arc::new(AtomicU64::new(0));
    let p2 = progress.clone();
    let stall_since = std::sync::Mutex::new(None::<u64>);
    lua.set_global_hook(mlua::HookTriggers::new().every_nth_instruction(1_000_000), move |_, _| {
        let now = start.elapsed().as_millis() as u64;
        let last = p2.load(Ordering::Relaxed);
        let mut stall = stall_since.lock().unwrap();
        if now.saturating_sub(last) < 1000 {
            *stall = None;
            return Ok(mlua::VmState::Continue);
        }
        let since = *stall.get_or_insert(now);
        if now - since > limit.as_millis() as u64 {
            *stall = None;
            return Err(mlua::Error::runtime(format!(
                "watchdog: Lua code ran for more than {}s without yielding (aborted)",
                limit.as_secs()
            )));
        }
        Ok(mlua::VmState::Continue)
    })?;
    // the tick task (spawned by the host) stores `start.elapsed()` here
    let stamp = progress.clone();
    tokio::task::spawn_local(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_millis(100));
        loop {
            iv.tick().await;
            stamp.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    });
    Ok(progress)
}

/// A fresh environment for a plugin chunk or init.lua: globals written there stay there
/// (`_G` points at the env itself); reads fall back to the shared globals. The standard library
/// tables are frozen (see `freeze_stdlib`), so plugins cannot patch them for everyone.
pub fn isolated_env(lua: &Lua) -> mlua::Result<Table> {
    let env = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", lua.globals())?;
    env.set_metatable(Some(meta))?;
    env.set("_G", env.clone())?;
    Ok(env)
}

/// Make the standard library tables read-only for new keys and lock their metatables.
fn freeze_stdlib(lua: &Lua) -> mlua::Result<()> {
    lua.load(
        r#"
        local function deny(_, k) error("attempt to modify standard library field '" .. tostring(k) .. "'", 2) end
        for _, name in ipairs({ "string", "table", "math", "utf8", "coroutine", "os", "io", "debug", "package" }) do
            local lib = _G[name]
            if type(lib) == "table" and getmetatable(lib) == nil then
                setmetatable(lib, { __newindex = deny, __metatable = false })
            end
        end
        "#,
    )
    .set_name("@core/freeze")
    .exec()
}

/// Install every primitive into `lua` as the global `mare`.
pub fn install(lua: &Lua, env: &Env) -> mlua::Result<Table> {
    let mare = lua.create_table()?;
    task::install(lua, &mare)?;
    proc::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    fs::install(lua, &mare, env.cwd.clone())?;
    http::install(lua, &mare)?;
    codec::install(lua, &mare)?;
    text::install(lua, &mare, env.cwd.clone())?;
    store::install(lua, &mare)?;
    ui::install(lua, &mare, env.ui.clone())?;
    agent::install(lua, &mare)?;
    image::install(lua, &mare, env.cwd.clone())?;
    pty::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    sandbox::install(lua, &mare)?;
    workspace::install(lua, &mare, env.cwd.clone())?;

    mare.set("version", env!("CARGO_PKG_VERSION"))?;
    mare.set("cwd", env.cwd.to_string_lossy().into_owned())?;
    mare.set("mode", env.mode.as_str())?;
    mare.set("os", std::env::consts::OS)?;
    mare.set("arch", std::env::consts::ARCH)?;
    let config = match util::json_to_lua(lua, &env.config)? {
        mlua::Value::Table(t) => t,
        _ => lua.create_table()?,
    };
    mare.set("config", config.clone())?;
    mare.set("args", util::json_to_lua(lua, &env.args)?)?;
    let paths = lua.create_table()?;
    paths.set("config", crate::paths::config_dir().to_string_lossy().into_owned())?;
    paths.set("state", crate::paths::state_dir().to_string_lossy().into_owned())?;
    paths.set("data", crate::paths::data_dir().to_string_lossy().into_owned())?;
    paths.set("auth", crate::paths::auth_file().to_string_lossy().into_owned())?;
    paths.set("sessions", crate::paths::sessions_dir().to_string_lossy().into_owned())?;
    paths.set("packages", crate::paths::packages_dir().to_string_lossy().into_owned())?;
    mare.set("paths", paths)?;
    // mare.env: callable (`mare.env("HOME")`) plus helpers (`mare.env.hostname()`, ...)
    let envt = lua.create_table()?;
    envt.set("get", lua.create_function(|_, k: String| Ok(std::env::var(k).ok()))?)?;
    envt.set(
        "hostname",
        lua.create_async_function(|_, ()| async move {
            let out = tokio::process::Command::new("hostname").output().await.ok();
            Ok(out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default())
        })?,
    )?;
    envt.set("os", std::env::consts::OS)?;
    envt.set("arch", std::env::consts::ARCH)?;
    envt.set("home", dirs::home_dir().map(|p| p.to_string_lossy().into_owned()))?;
    let envmeta = lua.create_table()?;
    envmeta.set("__call", lua.create_function(|_, (_, k): (mlua::Value, String)| Ok(std::env::var(k).ok()))?)?;
    envt.set_metatable(Some(envmeta))?;
    mare.set("env", envt)?;
    mare.set(
        "log",
        lua.create_function(|_, (level, msg): (String, String)| {
            match level.as_str() {
                "error" => tracing::error!(target: "lua", "{msg}"),
                "warn" => tracing::warn!(target: "lua", "{msg}"),
                "debug" => tracing::debug!(target: "lua", "{msg}"),
                _ => tracing::info!(target: "lua", "{msg}"),
            }
            Ok(())
        })?,
    )?;
    // date(fmt?) -> local time string (strftime), e.g. "%Y-%m-%d"
    mare.set(
        "date",
        lua.create_function(|_, (fmt, ms): (Option<String>, Option<f64>)| {
            let ts = match ms {
                Some(ms) => jiff::Timestamp::from_millisecond(ms as i64).map_err(util::rt_err)?,
                None => jiff::Timestamp::now(),
            };
            let z = ts.to_zoned(jiff::tz::TimeZone::system());
            Ok(z.strftime(fmt.as_deref().unwrap_or("%Y-%m-%d %H:%M:%S")).to_string())
        })?,
    )?;
    // small std additions used by plugins (documented in types/mare.lua)
    lua.load(
        "function table.copy(t) local o = {} for k, v in pairs(t) do o[k] = v end return o end\n\
         function table.find(t, x) for i, v in ipairs(t) do if v == x then return i end end return nil end",
    )
    .set_name("@core/table")
    .exec()?;
    lua.load(crate::config::CONFIG_API).set_name("@core/config_api").call::<()>((mare.clone(), config))?;
    lua.globals().set("mare", mare.clone())?;
    lua.globals().set("ui", mare.get::<Table>("ui")?)?;
    freeze_stdlib(lua)?;
    Ok(mare)
}
