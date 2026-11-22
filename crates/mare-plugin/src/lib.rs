//! Lua runtime setup (Yazi `yazi-plugin` style): builds a VM with every `mare.*` primitive from
//! mare-binding, the UI prelude/components and config API from the preset, then freezes the
//! standard library. `preset/` holds the built-in Lua plugins, UI components and `types/`.

pub mod config_load;
mod config_origin;
pub mod flags;
pub mod loader;
mod lua_cov;
pub mod pkg_binding;
pub mod runtime;

use std::path::PathBuf;
use std::sync::Arc;

use mlua::{Lua, Table};

pub use mare_shared::ui::Mode;

/// Built-in subagent global table and service namespace (`mare.subagent` / `contracts/subagent.lua`).
pub const SUBAGENT_GLOBAL_NAME: &str = "subagent";
/// Built-in webserver global table and service namespace (`mare.webserver` / `contracts/webserver.lua`).
pub const WEBSERVER_GLOBAL_NAME: &str = "webserver";

pub fn ui_prelude() -> std::borrow::Cow<'static, str> {
    mare_macro::preset_text!("ui_prelude.lua")
}
pub fn ui_components() -> std::borrow::Cow<'static, str> {
    mare_macro::preset_text!("ui_components.lua")
}
pub fn ui_shell() -> std::borrow::Cow<'static, str> {
    mare_macro::preset_text!("ui_shell.lua")
}
pub fn keymap_lua() -> std::borrow::Cow<'static, str> {
    mare_macro::preset_text!("keymap.lua")
}
pub fn test_lua() -> std::borrow::Cow<'static, str> {
    mare_macro::preset_text!("test.lua")
}
pub fn news_text() -> std::borrow::Cow<'static, str> {
    mare_macro::preset_text!("NEWS.md")
}
/// LuaLS definitions, `(path under types/, text)`: the entry `mare.lua` (`---@class mare` and
/// its scalar fields) and one `mare/<namespace>.lua` per namespace. A test keeps the list
/// equal to `preset/types/` (`tests::types_list_matches_the_directory`).
pub fn types_texts() -> Vec<(&'static str, std::borrow::Cow<'static, str>)> {
    vec![
        ("mare.lua", mare_macro::preset_text!("types/mare.lua")),
        ("cordis.lua", mare_macro::preset_text!("types/cordis.lua")),
        ("mare_lib.lua", mare_macro::preset_text!("types/mare_lib.lua")),
        ("mare_lib/baseline_page.lua", mare_macro::preset_text!("types/mare_lib/baseline_page.lua")),
        ("mare_lib/schema_sanitize.lua", mare_macro::preset_text!("types/mare_lib/schema_sanitize.lua")),
        ("mare_lib/table_revision.lua", mare_macro::preset_text!("types/mare_lib/table_revision.lua")),
        ("mare/subagent.lua", mare_macro::preset_text!("types/mare/subagent.lua")),
        ("mare/config.lua", mare_macro::preset_text!("types/mare/config.lua")),
        ("mare/events.lua", mare_macro::preset_text!("types/mare/events.lua")),
        ("mare/events.gen.lua", mare_macro::preset_text!("types/mare/events.gen.lua")),
        ("mare/flags.lua", mare_macro::preset_text!("types/mare/flags.lua")),
        ("mare/fs.lua", mare_macro::preset_text!("types/mare/fs.lua")),
        ("mare/host/prims.lua", mare_macro::preset_text!("types/mare/host/prims.lua")),
        ("mare/keymap.lua", mare_macro::preset_text!("types/mare/keymap.lua")),
        ("mare/loader.lua", mare_macro::preset_text!("types/mare/loader.lua")),
        ("mare/host/loader.lua", mare_macro::preset_text!("types/mare/host/loader.lua")),
        ("mare/host/kernel.lua", mare_macro::preset_text!("types/mare/host/kernel.lua")),
        ("mare/mcp.lua", mare_macro::preset_text!("types/mare/mcp.lua")),
        ("mare/net.lua", mare_macro::preset_text!("types/mare/net.lua")),
        ("mare/pkg.lua", mare_macro::preset_text!("types/mare/pkg.lua")),
        ("mare/plugins.lua", mare_macro::preset_text!("types/mare/plugins.lua")),
        ("mare/presentations.lua", mare_macro::preset_text!("types/mare/presentations.lua")),
        ("mare/proc.lua", mare_macro::preset_text!("types/mare/proc.lua")),
        ("mare/profile.lua", mare_macro::preset_text!("types/mare/profile.lua")),
        ("mare/content.lua", mare_macro::preset_text!("types/mare/content.lua")),
        ("mare/sandbox.lua", mare_macro::preset_text!("types/mare/sandbox.lua")),
        ("mare/schema.lua", mare_macro::preset_text!("types/mare/schema.lua")),
        ("mare/services/approvals.lua", mare_macro::preset_text!("types/mare/services/approvals.lua")),
        ("mare/services/agent.lua", mare_macro::preset_text!("types/mare/services/agent.lua")),
        ("mare/services/agent.gen.lua", mare_macro::preset_text!("types/mare/services/agent.gen.lua")),
        ("mare/services/compact.gen.lua", mare_macro::preset_text!("types/mare/services/compact.gen.lua")),
        ("mare/services/context.gen.lua", mare_macro::preset_text!("types/mare/services/context.gen.lua")),
        ("mare/services/commands.gen.lua", mare_macro::preset_text!("types/mare/services/commands.gen.lua")),
        ("mare/services/baseline.gen.lua", mare_macro::preset_text!("types/mare/services/baseline.gen.lua")),
        ("mare/services/conversations.lua", mare_macro::preset_text!("types/mare/services/conversations.lua")),
        ("mare/services/conversations.gen.lua", mare_macro::preset_text!("types/mare/services/conversations.gen.lua")),
        ("mare/services/ctx.lua", mare_macro::preset_text!("types/mare/services/ctx.lua")),
        (
            "mare/services/contracts/baseline.lua",
            mare_macro::preset_text!("types/mare/services/contracts/baseline.lua"),
        ),
        ("mare/services/contracts/schema.lua", mare_macro::preset_text!("types/mare/services/contracts/schema.lua")),
        ("mare/services/contracts/events.lua", mare_macro::preset_text!("types/mare/services/contracts/events.lua")),
        ("mare/services/contracts/agent.lua", mare_macro::preset_text!("types/mare/services/contracts/agent.lua")),
        ("mare/services/contracts/compact.lua", mare_macro::preset_text!("types/mare/services/contracts/compact.lua")),
        ("mare/services/contracts/context.lua", mare_macro::preset_text!("types/mare/services/contracts/context.lua")),
        (
            "mare/services/contracts/commands.lua",
            mare_macro::preset_text!("types/mare/services/contracts/commands.lua"),
        ),
        ("mare/services/contracts/fs.lua", mare_macro::preset_text!("types/mare/services/contracts/fs.lua")),
        ("mare/services/contracts/hooks.lua", mare_macro::preset_text!("types/mare/services/contracts/hooks.lua")),
        (
            "mare/services/contracts/conversations.lua",
            mare_macro::preset_text!("types/mare/services/contracts/conversations.lua"),
        ),
        ("mare/services/contracts/jobs.lua", mare_macro::preset_text!("types/mare/services/contracts/jobs.lua")),
        ("mare/services/contracts/cells.lua", mare_macro::preset_text!("types/mare/services/contracts/cells.lua")),
        ("mare/services/contracts/llm.lua", mare_macro::preset_text!("types/mare/services/contracts/llm.lua")),
        ("mare/services/contracts/mcp.lua", mare_macro::preset_text!("types/mare/services/contracts/mcp.lua")),
        ("mare/services/contracts/message.lua", mare_macro::preset_text!("types/mare/services/contracts/message.lua")),
        ("mare/services/contracts/names.lua", mare_macro::preset_text!("types/mare/services/contracts/names.lua")),
        ("mare/services/contracts/tools.lua", mare_macro::preset_text!("types/mare/services/contracts/tools.lua")),
        ("mare/services/contracts/status.lua", mare_macro::preset_text!("types/mare/services/contracts/status.lua")),
        ("mare/services/contracts/query.lua", mare_macro::preset_text!("types/mare/services/contracts/query.lua")),
        ("mare/services/contracts/session.lua", mare_macro::preset_text!("types/mare/services/contracts/session.lua")),
        (
            "mare/services/contracts/subagent.lua",
            mare_macro::preset_text!("types/mare/services/contracts/subagent.lua"),
        ),
        (
            "mare/services/contracts/terminal.lua",
            mare_macro::preset_text!("types/mare/services/contracts/terminal.lua"),
        ),
        ("mare/services/contracts/pkg.lua", mare_macro::preset_text!("types/mare/services/contracts/pkg.lua")),
        ("mare/services/contracts/spill.lua", mare_macro::preset_text!("types/mare/services/contracts/spill.lua")),
        ("mare/services/contracts/proc.lua", mare_macro::preset_text!("types/mare/services/contracts/proc.lua")),
        ("mare/services/contracts/theme.lua", mare_macro::preset_text!("types/mare/services/contracts/theme.lua")),
        ("mare/services/contracts/ui.lua", mare_macro::preset_text!("types/mare/services/contracts/ui.lua")),
        ("mare/services/contracts/usage.lua", mare_macro::preset_text!("types/mare/services/contracts/usage.lua")),
        ("mare/services/contracts/web.lua", mare_macro::preset_text!("types/mare/services/contracts/web.lua")),
        (
            "mare/services/contracts/webserver.lua",
            mare_macro::preset_text!("types/mare/services/contracts/webserver.lua"),
        ),
        ("mare/services/extras.lua", mare_macro::preset_text!("types/mare/services/extras.lua")),
        ("mare/services/fs.gen.lua", mare_macro::preset_text!("types/mare/services/fs.gen.lua")),
        ("mare/services/hooks.gen.lua", mare_macro::preset_text!("types/mare/services/hooks.gen.lua")),
        ("mare/services/jobs.gen.lua", mare_macro::preset_text!("types/mare/services/jobs.gen.lua")),
        ("mare/services/llm.lua", mare_macro::preset_text!("types/mare/services/llm.lua")),
        ("mare/services/mcp.gen.lua", mare_macro::preset_text!("types/mare/services/mcp.gen.lua")),
        ("mare/host/contracts.lua", mare_macro::preset_text!("types/mare/host/contracts.lua")),
        ("mare/host/bus.lua", mare_macro::preset_text!("types/mare/host/bus.lua")),
        ("mare/host/policy.lua", mare_macro::preset_text!("types/mare/host/policy.lua")),
        ("mare/host/service.lua", mare_macro::preset_text!("types/mare/host/service.lua")),
        ("mare/services/llm.gen.lua", mare_macro::preset_text!("types/mare/services/llm.gen.lua")),
        ("mare/services/query.gen.lua", mare_macro::preset_text!("types/mare/services/query.gen.lua")),
        ("mare/services/pkg.lua", mare_macro::preset_text!("types/mare/services/pkg.lua")),
        ("mare/services/pkg.gen.lua", mare_macro::preset_text!("types/mare/services/pkg.gen.lua")),
        ("mare/services/spill.lua", mare_macro::preset_text!("types/mare/services/spill.lua")),
        ("mare/services/spill.gen.lua", mare_macro::preset_text!("types/mare/services/spill.gen.lua")),
        ("mare/services/proc.gen.lua", mare_macro::preset_text!("types/mare/services/proc.gen.lua")),
        ("mare/services/message.lua", mare_macro::preset_text!("types/mare/services/message.lua")),
        ("mare/services/message.gen.lua", mare_macro::preset_text!("types/mare/services/message.gen.lua")),
        ("mare/services/cells.lua", mare_macro::preset_text!("types/mare/services/cells.lua")),
        ("mare/services/cells.gen.lua", mare_macro::preset_text!("types/mare/services/cells.gen.lua")),
        ("mare/services/session.lua", mare_macro::preset_text!("types/mare/services/session.lua")),
        ("mare/services/session.gen.lua", mare_macro::preset_text!("types/mare/services/session.gen.lua")),
        ("mare/services/status.gen.lua", mare_macro::preset_text!("types/mare/services/status.gen.lua")),
        ("mare/services/subagent.gen.lua", mare_macro::preset_text!("types/mare/services/subagent.gen.lua")),
        ("mare/services/terminal.lua", mare_macro::preset_text!("types/mare/services/terminal.lua")),
        ("mare/services/terminal.gen.lua", mare_macro::preset_text!("types/mare/services/terminal.gen.lua")),
        ("mare/services/theme.lua", mare_macro::preset_text!("types/mare/services/theme.lua")),
        ("mare/services/theme.gen.lua", mare_macro::preset_text!("types/mare/services/theme.gen.lua")),
        ("mare/services/tools.gen.lua", mare_macro::preset_text!("types/mare/services/tools.gen.lua")),
        ("mare/services/ui.gen.lua", mare_macro::preset_text!("types/mare/services/ui.gen.lua")),
        ("mare/services/usage.gen.lua", mare_macro::preset_text!("types/mare/services/usage.gen.lua")),
        ("mare/services/web.gen.lua", mare_macro::preset_text!("types/mare/services/web.gen.lua")),
        ("mare/services/web.lua", mare_macro::preset_text!("types/mare/services/web.lua")),
        ("mare/services/webserver.gen.lua", mare_macro::preset_text!("types/mare/services/webserver.gen.lua")),
        ("mare/webserver.lua", mare_macro::preset_text!("types/mare/webserver.lua")),
        ("mare/stream.lua", mare_macro::preset_text!("types/mare/stream.lua")),
        ("mare/std.lua", mare_macro::preset_text!("types/mare/std.lua")),
        ("mare/store.lua", mare_macro::preset_text!("types/mare/store.lua")),
        ("mare/spill.lua", mare_macro::preset_text!("types/mare/spill.lua")),
        ("mare/state.lua", mare_macro::preset_text!("types/mare/state.lua")),
        ("mare/task.lua", mare_macro::preset_text!("types/mare/task.lua")),
        ("mare/test.lua", mare_macro::preset_text!("types/mare/test.lua")),
        ("mare/time.lua", mare_macro::preset_text!("types/mare/time.lua")),
        ("mare/text.lua", mare_macro::preset_text!("types/mare/text.lua")),
        ("mare/ui.lua", mare_macro::preset_text!("types/mare/ui.lua")),
        ("mare/workspace.lua", mare_macro::preset_text!("types/mare/workspace.lua")),
    ]
}

/// Built-in service method and event contracts, loaded by the host before plugin activation.
pub fn service_contracts_lua() -> std::borrow::Cow<'static, str> {
    use std::fmt::Write as _;
    // one manifest from the per-service files: schema.lua's helpers and expanded protocol
    // components (no $ref, SPEC §5.8.3) are passed to each contract file as `(S, C)`
    let schema = mare_macro::preset_text!("types/mare/services/contracts/schema.lua");
    let components = mare_kernel::contracts::protocol_components_lua();
    let parts = [
        mare_macro::preset_text!("types/mare/services/contracts/baseline.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/events.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/names.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/tools.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/agent.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/compact.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/context.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/commands.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/fs.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/hooks.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/conversations.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/status.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/jobs.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/query.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/spill.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/cells.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/proc.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/theme.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/llm.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/mcp.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/message.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/ui.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/terminal.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/pkg.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/usage.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/subagent.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/web.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/session.lua"),
        mare_macro::preset_text!("types/mare/services/contracts/webserver.lua"),
    ];
    let mut chunk =
        format!("local S = (function(...)\n{schema}\nend)()\nlocal C = {components}\nlocal contracts = {{}}\n");
    for part in parts {
        let _ = writeln!(
            chunk,
            "for name, contract in pairs((function(...)\n{part}\nend)(S, C)) do\n  assert(contracts[name] == nil, 'contract ' .. name .. ' is declared twice')\n  contracts[name] = contract\nend"
        );
    }
    chunk.push_str("return contracts\n");
    std::borrow::Cow::Owned(chunk)
}

pub struct Env {
    pub cwd: PathBuf,
    pub mode: Mode,
    pub ui: Arc<mare_shared::ui::UiShared>,
    pub config: serde_json::Value,
    pub args: serde_json::Value,
}

/// Default Lua VM memory limit in MiB (0 disables the limit).
pub const DEFAULT_LUA_MEMORY_MB: usize = 512;

/// Configure the Lua VM memory limit in MiB (0 disables the limit).
pub fn set_memory_limit_mb(lua: &Lua, mb: usize) -> mlua::Result<usize> {
    lua.set_memory_limit(mb.saturating_mul(1024 * 1024))
}

/// The generational GC's minor multiplier (`collectgarbage("param", "minormul")`, Lua default 20):
/// a minor collection runs once the heap has grown this many percent since the last major one.
/// A full `/reload` restarts every plugin, building fibers that survive the young generation, and
/// at 20 it spent ~10% of its time in minor steps. Measured A/B on one binary (RELOAD-TIME,
/// 2026-11-18, debug, load 25-30): reload ~300 -> ~270 ms with peak heap 19.6 -> 29.6 MB; a long
/// streaming turn, the first frame and `-p` to its first request unchanged; no visible pause; a
/// 20-reload session flat. 200 made reload faster still but streaming turns 3-13% slower. The
/// root fix is fewer allocations per plugin fiber; this only stops collecting too eagerly.
pub const GC_MINOR_MULTIPLIER: i32 = 100;

pub fn new_lua() -> mlua::Result<Lua> {
    let lua = Lua::new();
    // Lua 5.5 generational GC: short-lived tables (events, stream chunks) die young (SPEC §6.7)
    lua.gc_set_mode(mlua::state::GcMode::Generational(
        mlua::state::GcGenParams::default().minor_multiplier(GC_MINOR_MULTIPLIER),
    ));
    set_memory_limit_mb(&lua, DEFAULT_LUA_MEMORY_MB)?;
    lua_cov::maybe_attach(&lua)?;
    Ok(lua)
}

/// Flush any recorded Lua line coverage for `lua` to `MARE_LUA_COV_DIR`.
pub fn flush_lua_cov(lua: &Lua) {
    lua_cov::flush(lua);
}

pub use mare_shared::lua::isolated_env;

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
    use mare_binding::*;
    task::install(lua, &mare)?;
    mare_binding::time::install(lua, &mare)?;
    proc::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    job::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    fs::install(lua, &mare, env.cwd.clone())?;
    http::install(lua, &mare)?;
    mare_binding::crashguard::install(lua, &mare)?;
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
    let ui_table: Table = lua.load(&*ui_prelude()).set_name("@preset/ui_prelude.lua").eval()?;
    ui::install(lua, &mare, ui_table, env.ui.clone())?;
    lua.load(&*ui_components()).set_name("@preset/ui_components.lua").call::<()>(mare.clone())?;
    lua.load(&*ui_shell()).set_name("@preset/ui_shell.lua").call::<()>(mare.clone())?;
    lua.load(&*keymap_lua()).set_name("@preset/keymap.lua").call::<()>(mare.clone())?;
    let snapshot_io = build_snapshot_io(lua)?;
    let (test_table, test_runner): (Table, mlua::Function) =
        lua.load(&*test_lua()).set_name("@preset/test.lua").call(snapshot_io)?;
    mare.set("test", test_table.clone())?;
    lua.globals().get::<Table>("package")?.get::<Table>("loaded")?.set("mare.test", test_table)?;
    lua.set_named_registry_value("mare_test_runner", test_runner)?;
    image::install(lua, &mare, env.cwd.clone())?;
    mare_binding::clipboard::install(lua, &mare, env.ui.clone())?;
    pty::install(lua, &mare, env.cwd.to_string_lossy().into_owned())?;
    sandbox::install(lua, &mare)?;
    workspace::install(lua, &mare, env.cwd.clone())?;
    exec_ctx::install(lua, &mare)?;

    mare.set("version", env!("CARGO_PKG_VERSION"))?;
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
    let rr = mare_shared::project::resource_root(&env.cwd);
    let project = lua.create_table()?;
    project.set("root", rr.root.as_ref().map(|p| p.to_string_lossy().into_owned()))?;
    project.set("start", rr.start.to_string_lossy().into_owned())?;
    project.set("ignored", rr.ignored.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())?;
    project.set("rejected", rr.rejected.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())?;
    mare.set("project", project)?;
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
                Some(ms) => jiff::Timestamp::from_millisecond(ms as i64).map_err(mare_shared::lua::rt_err)?,
                None => jiff::Timestamp::now(),
            };
            let z = ts.to_zoned(jiff::tz::TimeZone::system());
            Ok(z.strftime(fmt.as_deref().unwrap_or("%Y-%m-%d %H:%M:%S")).to_string())
        })?,
    )?;
    config_origin::install(lua, &mare)?;
    // small std additions used by plugins (documented in types/mare/std.lua)
    lua.load(
        "function table.copy(t) local o = {} for k, v in pairs(t) do o[k] = v end return o end\n\
         function table.find(t, x) for i, v in ipairs(t) do if v == x then return i end end return nil end",
    )
    .set_name("@core/table")
    .exec()?;
    // mare.caller_site(): "file:line" of the nearest caller outside the core prelude (for `/config`
    // sources, Neovim `:verbose set` style). The debug library isn't loaded, so ask mlua.
    // `mare.caller_site(skip)` skips that many more frames first: a plugin's `config_api` function
    // names its caller's line, not its own.
    mare.set(
        "caller_site",
        lua.create_function(|lua, skip: Option<usize>| {
            for level in 1 + skip.unwrap_or(0).min(16)..32 {
                let found = lua.inspect_stack(level, |d| {
                    let src = d.source();
                    let s = src.source.as_deref().unwrap_or("");
                    if s.starts_with('@') && !s.starts_with("@core/") && !s.starts_with("@preset/") {
                        Some(format!("{}:{}", &s[1..], d.current_line().unwrap_or(0)))
                    } else {
                        None
                    }
                });
                match found {
                    Some(Some(w)) => return Ok(Some(w)),
                    Some(None) => continue,
                    None => break,
                }
            }
            Ok(None)
        })?,
    )?;
    load_config_api(lua, &mare, &config)?;
    lua.load(mare_config::CONFIG_PACKAGES).set_name("@core/config_packages").call::<()>((mare.clone(), config))?;
    lua.load(mare_config::CONFIG_INTROSPECT).set_name("@core/config_introspect").call::<()>(mare.clone())?;
    lua.globals().set("mare", mare.clone())?;
    lua.globals().set("ui", mare.get::<Table>("ui")?)?;
    text_only_loaders(lua)?;
    freeze_stdlib(lua)?;
    Ok(mare)
}

/// Preload [`mare_config::CONFIG_API_MODULES`] into `package.preload` and evaluate [`mare_config::CONFIG_API`].
pub fn load_config_api(lua: &Lua, mare: &Table, config: &Table) -> mlua::Result<()> {
    let preload: Table = lua.globals().get::<Table>("package")?.get("preload")?;
    for &(name, src, chunk_name) in mare_config::CONFIG_API_MODULES {
        if preload.raw_get::<mlua::Value>(name)?.is_nil() {
            let loader = lua.load(src).set_name(chunk_name).into_function()?;
            preload.raw_set(name, loader)?;
        }
    }
    lua.load(mare_config::CONFIG_API).set_name("@core/config_api").call::<()>((mare.clone(), config.clone()))
}

/// `load`, `loadfile` and `dofile` take source text only, whatever mode the caller names: a
/// binary chunk from a string or a file never loads from Lua code. Binary chunks load only on
/// host paths that hold bytecode this process compiled itself (built-in plugins, the module
/// cache's compiled sources, functions carried to a sub-agent: `mare_shared::carry`). The raw
/// loaders live in Rust closures, out of reach of `debug.getupvalue`.
fn text_only_loaders(lua: &Lua) -> mlua::Result<()> {
    let g = lua.globals();
    // the mode is argument 3 of `load`, 2 of `loadfile`; arguments after it (env) pass unchanged
    for (name, mode_at) in [("load", 3usize), ("loadfile", 2)] {
        let raw: mlua::Function = g.get(name)?;
        g.set(
            name,
            lua.create_function(move |lua, args: mlua::MultiValue| {
                let mut a = args.into_vec();
                if name == "load"
                    && let Some(mlua::Value::String(chunk_name)) = a.get(1)
                    && mare_binding::approval::is_reserved_chunk_name(lua, &chunk_name.to_str()?)
                {
                    return Err(mlua::Error::runtime("cannot load chunk with reserved builtin name"));
                }
                if name == "loadfile"
                    && let Some(arg) = a.first().filter(|v| !matches!(v, mlua::Value::Nil))
                    && let Some(path) = lua.coerce_string(arg.clone())?
                {
                    let path_str = path.to_str()?;
                    if mare_binding::approval::is_reserved_chunk_name(lua, &format!("@{path_str}")) {
                        return Err(mlua::Error::runtime("cannot load reserved builtin file"));
                    }
                    mare_binding::exec_ctx::check_process_path(lua, "read", &path_str)?;
                }
                if a.len() < mode_at {
                    a.resize(mode_at, mlua::Value::Nil);
                }
                a[mode_at - 1] = mlua::Value::String(lua.create_string("t")?);
                raw.call::<mlua::MultiValue>(mlua::MultiValue::from_vec(a))
            })?,
        )?;
    }
    // in Lua so a yielding file still yields; it reaches `loadfile` through the globals
    lua.load(
        "dofile = function(f) local chunk, err = loadfile(f) if not chunk then error(err, 2) end return chunk() end",
    )
    .set_name("@core/dofile")
    .exec()
}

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

fn build_snapshot_io(lua: &Lua) -> mlua::Result<Table> {
    let io_tbl = lua.create_table()?;
    io_tbl.set("read_file", lua.create_function(|_, path: String| Ok(std::fs::read_to_string(&path).ok()))?)?;
    io_tbl.set(
        "write_file",
        lua.create_function(|_, (path, content): (String, String)| {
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
    io_tbl.set("remove_file", lua.create_function(|_, path: String| Ok(std::fs::remove_file(&path).is_ok()))?)?;
    io_tbl.set(
        "update_mode",
        lua.create_function(|_, override_update: bool| Ok(resolve_snapshot_update_mode(override_update)))?,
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

#[cfg(test)]
mod tool_constraints_tests;

#[cfg(test)]
mod tests {
    /// A slot's `enabled` (SPEC §5.8.2 第 3 条): an explicit value wins either way; otherwise
    /// `plugins.preset = "minimal"` turns off a built-in tagged neither `minimal` nor `provider`
    /// (by tag, never by name) and never a slot whose effective definition is not a built-in.
    #[test]
    fn a_slot_is_on_unless_set_off_or_left_out_by_the_minimal_preset() {
        use crate::loader::slot_enabled;
        let minimal = serde_json::json!({ "plugins": { "preset": "minimal" } });
        let (provider, core) = (["provider".to_string()], ["minimal".to_string()]);
        assert!(slot_enabled("bedrock", true, &provider, &minimal), "tagged provider, any name");
        assert!(slot_enabled("llm", true, &core, &minimal), "tagged minimal");
        assert!(!slot_enabled("provider-x", true, &[], &minimal), "the name alone doesn't count");
        assert!(slot_enabled("review", false, &[], &minimal), "a replacement is not a built-in");
        assert!(slot_enabled("review", true, &[], &serde_json::json!({})), "no preset: every slot");
        let unknown = serde_json::json!({ "plugins": { "preset": "tiny" } });
        assert!(slot_enabled("review", true, &[], &unknown), "an unknown preset applies nothing");
        let on = serde_json::json!({ "plugins": { "preset": "minimal", "review": { "enabled": true } } });
        assert!(slot_enabled("review", true, &[], &on), "explicit true beats the preset");
        let off = serde_json::json!({ "plugins": { "preset": "minimal", "bedrock": { "enabled": false } } });
        assert!(!slot_enabled("bedrock", true, &provider, &off), "explicit false beats the tag");
    }

    /// `types_texts()` ships exactly the files in `preset/types/` (a new namespace file must be
    /// listed, a removed one dropped), and each listed text is that file.
    #[test]
    fn types_list_matches_the_directory() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/types");
        let mut on_disk = vec![];
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "lua") {
                    on_disk.push(p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        on_disk.sort();
        let listed = super::types_texts();
        let mut names: Vec<String> = listed.iter().map(|(n, _)| n.to_string()).collect();
        names.sort();
        assert_eq!(names, on_disk);
        for (rel, text) in &listed {
            assert_eq!(text.as_ref(), std::fs::read_to_string(root.join(rel)).unwrap(), "{rel}");
        }
    }

    #[test]
    fn new_lua_runs_the_generational_gc_with_its_minor_multiplier() {
        let lua = super::new_lua().unwrap();
        // `param` returns the previous value: read it, then put it back
        let (minor, mode): (i64, String) = lua
            .load("local v = collectgarbage('param', 'minormul', 0) collectgarbage('param', 'minormul', v) return v, collectgarbage('generational')")
            .eval()
            .unwrap();
        assert_eq!(minor, i64::from(super::GC_MINOR_MULTIPLIER));
        assert_eq!(mode, "generational", "the VM runs the generational collector (SPEC §6.7)");
    }

    #[test]
    fn new_lua_sets_default_memory_limit_and_enforces_configured_limit() {
        let lua = super::new_lua().unwrap();
        let prev = super::set_memory_limit_mb(&lua, 1).unwrap();
        assert_eq!(prev, super::DEFAULT_LUA_MEMORY_MB * 1024 * 1024);

        let err = lua
            .load(
                r#"
                local t = {}
                for i = 1, 200000 do
                    t[i] = string.rep("x", 64)
                end
                "#,
            )
            .exec()
            .unwrap_err();
        assert!(
            matches!(err, mlua::Error::MemoryError(_)),
            "expected MemoryError when exceeding lua_memory_mb, got: {err:?}"
        );
    }

    #[test]
    fn generated_config_artifacts_match_registry() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        let cfg = lua.create_table().unwrap();
        super::load_config_api(&lua, &mare, &cfg).unwrap();

        let options: mlua::Table = mare.get("options").unwrap();
        let mut rows: Vec<(String, String, bool, String)> = vec![];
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
            let dep = o.get::<Option<bool>>("deprecated").unwrap().unwrap_or(false);
            let raw_desc = o.get::<Option<String>>("desc").unwrap().unwrap_or_default();
            let desc = raw_desc.split(['\t', '\r', '\n']).collect::<Vec<_>>().join(" ");
            let desc = desc.trim().to_string();
            rows.push((name, luals, dep, desc));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));

        // 1. CORE_OPTIONS / DEPRECATED_OPTIONS match registry
        let expected_core: Vec<&str> = rows.iter().map(|(n, _, _, _)| n.as_str()).collect();
        assert_eq!(mare_config::CORE_OPTIONS, expected_core.as_slice(), "CORE_OPTIONS drifted from config_api.lua");
        let expected_dep: Vec<&str> = rows.iter().filter(|(_, _, d, _)| *d).map(|(n, _, _, _)| n.as_str()).collect();
        assert_eq!(
            mare_config::DEPRECATED_OPTIONS,
            expected_dep.as_slice(),
            "DEPRECATED_OPTIONS drifted from config_api.lua"
        );

        // 2. Checked-in SetupOpts in preset/types/mare/config.lua matches registry
        use std::fmt::Write as _;
        let mut expected_block =
            String::from("-- BEGIN GENERATED SetupOpts (scripts/gen_options.py)\n---@class mare.SetupOpts\n");
        for (name, luals, _, desc) in &rows {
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

    #[test]
    fn profile_plugin_renders_callback_timing_table_sorted_and_capped() {
        let lua = super::new_lua().unwrap();
        let profile_src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/profile.lua"),
        )
        .unwrap();
        let rendered: String = lua
            .load(format!(
                r#"
                mare = {{
                    o = {{ slow_callback_ms = 5, slow_callback_record_ms = 500, slow_callback_table_rows = 2 }},
                    task = {{ now = function() return 0 end }},
                    date = function(fmt) return fmt end,
                    -- the native plugin reads the profile through mare.profile (3c2d3be7)
                    profile = {{
                        report = function()
                            return {{ {{ at = 1.0, took = 2.0, label = "plugin profile" }} }}
                        end,
                        slow_callbacks = function() return {{}} end,
                        callback_timings = function(limit)
                            assert(limit == 2, "expected table_rows limit 2, got " .. tostring(limit))
                            return {{
                                {{ plugin = "p_fast_many", event = "ev/a", count = 5, total_ms = 120.5, max_ms = 30.0 }},
                                {{ plugin = "p_slow_one", event = "ev/b", count = 1, total_ms = 80.0, max_ms = 80.0 }},
                            }}
                        end,
                    }},
                    crypto = {{ sha256 = function(s) return s end }},
                    json = {{ encode = function() return "{{}}" end }},
                }}
                local overlay_title, overlay_lines
                local function make_obj(text)
                    local o = {{ text = text or "" }}
                    function o:hl() return self end
                    return o
                end
                ui = {{
                    Span = function(s) return make_obj(s) end,
                    Line = function(spans)
                        local parts = {{}}
                        for _, sp in ipairs(spans) do parts[#parts + 1] = sp.text end
                        return table.concat(parts)
                    end,
                    Gap = function() return "" end,
                    Lines = function(lines) return lines end,
                    overlay = function(title, lines)
                        overlay_title = title
                        overlay_lines = lines
                    end,
                }}
                local registered_run
                -- the native plugin's ctx: bus injected, commands followed (`ctx:inject({{ "commands" }}, fn)`)
                local ctx = {{
                    bus = {{ emit = function() end }},
                    on = function() end,
                    inject = function(_, names, fn)
                        assert(names[1] == "commands" and #names == 1, "only commands is followed")
                        fn({{
                            commands = {{
                                register = function(_, name, def)
                                    if name == "profile" then registered_run = def.run end
                                end,
                            }},
                        }})
                    end,
                }}
                local mod = (function() {profile_src} end)()
                mod.apply(ctx)
                registered_run()
                assert(overlay_title == "Profile")
                return table.concat(overlay_lines, "\n")
                "#
            ))
            .eval()
            .unwrap();

        assert!(rendered.contains("callback timing (> 5ms): 2"), "{rendered}");
        assert!(rendered.contains("count") && rendered.contains("total") && rendered.contains("max"), "{rendered}");
        assert!(rendered.contains("5    120.5ms     30.0ms  [p_fast_many] ev/a"), "{rendered}");
        assert!(rendered.contains("1     80.0ms     80.0ms  [p_slow_one] ev/b"), "{rendered}");
        let pos_a = rendered.find("[p_fast_many] ev/a").unwrap();
        let pos_b = rendered.find("[p_slow_one] ev/b").unwrap();
        assert!(pos_a < pos_b, "expected higher total_ms row first:\n{rendered}");
    }

    #[test]
    fn events_lua_contracts_match_emitted_payloads() {
        let (_, events_lua) =
            super::types_texts().into_iter().find(|(name, _)| *name == "mare/events.lua").expect("mare/events.lua");
        assert!(events_lua.contains("model/changed {ref, provider, id}"), "model/changed must omit model object");
        assert!(
            !events_lua.contains("model/changed {model,"),
            "DF8: model/changed must not document executable model field"
        );
        assert!(events_lua.contains("turn/started {turn_id, trigger, input_item_ids?, text?, source?}"));
        assert!(events_lua.contains("step/completed {turn_id, step_id, status, stop_reason?, usage?, error?, kind?, will_retry?, attempt?, delay_ms?, reset?}"));
        assert!(events_lua.contains(
            "turn/completed {turn_id, status = \"completed\"|\"cancelled\"|\"failed\", termination_reason?, text?, structured?, usage?, error?, error_kind?, not_sent?}"
        ));
        assert!(events_lua.contains("agent/settled {turn_id, busy}"));
        assert!(events_lua.contains("permission/changed {preset?, label?, partial?}"));
        // session/changed reasons: what the session store emits (791eba2f dropped "start": nothing emitted it)
        let session = events_lua.split("session/changed {").nth(1).unwrap().split('}').next().unwrap();
        let reasons: std::collections::BTreeSet<_> =
            session.split("reason").nth(1).unwrap().split('"').skip(1).step_by(2).collect();
        assert_eq!(reasons, std::collections::BTreeSet::from(["resume", "new", "fork"]));
        assert!(events_lua.contains("item/started {turn_id?, item_id, step_id?, item}"));
        assert!(events_lua.contains("item/delta {turn_id, item_id, kind, delta, offset, call_id?, partial?, event?}"));
        assert!(events_lua.contains("item/completed {turn_id?, item_id, status, item?, item_omitted?}"));
    }

    #[test]
    fn compact_contract_has_one_run_entry() {
        let lua = super::new_lua().unwrap();
        let contracts: mlua::Table = lua.load(super::service_contracts_lua().as_ref()).eval().unwrap();
        let compact: mlua::Table = contracts.get("compact").unwrap();
        let methods: mlua::Table = compact.get("methods").unwrap();
        assert!(methods.get::<Option<mlua::Table>>("run").unwrap().is_some());
        assert!(methods.get::<Option<mlua::Table>>("run_internal").unwrap().is_none());
    }

    #[test]
    fn proc_contract_and_plugin_are_registered() {
        let lua = super::new_lua().unwrap();
        let contracts: mlua::Table = lua.load(super::service_contracts_lua().as_ref()).eval().unwrap();
        let proc_contract: mlua::Table =
            contracts.get("proc").expect("`proc` contract missing from service_contracts_lua");
        let methods: mlua::Table = proc_contract.get("methods").unwrap();
        let mut names = std::collections::BTreeSet::new();
        for pair in methods.pairs::<String, mlua::Table>() {
            let (name, spec) = pair.unwrap();
            let expose: Option<String> = spec.get("expose").unwrap();
            assert!(expose.as_deref().is_none_or(|e| e == "lua"), "proc.{name} must be expose = 'lua', got {expose:?}");
            names.insert(name);
        }
        assert_eq!(
            names,
            ["kill", "resize", "spawn", "write"]
                .into_iter()
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>()
        );

        let texts: std::collections::BTreeMap<&str, std::borrow::Cow<'_, str>> =
            super::types_texts().into_iter().collect();
        assert!(texts.contains_key("mare/services/contracts/proc.lua"), "contracts/proc.lua missing from types_texts");
        assert!(texts.contains_key("mare/services/proc.gen.lua"), "proc.gen.lua missing from types_texts");
        assert!(crate::loader::BUILTIN_NAMES.contains(&"proc"), "`proc` plugin missing from BUILTIN_NAMES");
    }
}
