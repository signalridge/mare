//! Lua VM creation and sandboxing: the generational GC, the memory limit, line coverage, the
//! protocol-stdout guard, the frozen standard library and the text-only chunk loaders.

use mlua::Lua;

use crate::lua_cov;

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
    // Lua 5.5 generational GC: short-lived tables (events, stream chunks) die young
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

/// Redirect Lua `print`, `io.stdout`, `io.output()`, and `io.write` away from protocol stdout
/// to stderr in structured stdio modes (`--json`, `--rpc`, `acp`) before freezing stdlib.
pub(crate) fn redirect_lua_stdout(lua: &Lua) -> mlua::Result<()> {
    let tostring: mlua::Function = lua.globals().get("tostring")?;
    let print_fn = mare_shared::lua::reg::internal_sync_fn(lua, move |_, args: mlua::MultiValue| {
        use std::io::Write;
        let mut out = String::new();
        for (idx, val) in args.into_iter().enumerate() {
            if idx > 0 {
                out.push('\t');
            }
            let s: mlua::LuaString = tostring.call(val)?;
            out.push_str(&s.to_string_lossy());
        }
        let _ = writeln!(std::io::stderr(), "{out}");
        Ok(())
    })?;
    lua.globals().set("print", print_fn)?;
    lua.load("io.output(io.stderr); io.stdout = io.stderr").set_name("@core/stdout_guard").exec()
}

/// Make the standard library tables read-only for new keys and lock their metatables.
pub(crate) fn freeze_stdlib(lua: &Lua) -> mlua::Result<()> {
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

/// `load`, `loadfile` and `dofile` take source text only, whatever mode the caller names: a
/// binary chunk from a string or a file never loads from Lua code. Binary chunks load only on
/// host paths that hold bytecode this process compiled itself (built-in plugins, the module
/// cache's compiled sources, functions carried to a sub-agent: `mare_shared::carry`). The raw
/// loaders live in Rust closures, out of reach of `debug.getupvalue`.
pub(crate) fn text_only_loaders(lua: &Lua) -> mlua::Result<()> {
    let g = lua.globals();
    // the mode is argument 3 of `load`, 2 of `loadfile`; arguments after it (env) pass unchanged
    for (name, mode_at) in [("load", 3usize), ("loadfile", 2)] {
        let raw: mlua::Function = g.get(name)?;
        g.set(
            name,
            mare_shared::lua::reg::internal_sync_fn(lua, move |lua, args: mlua::MultiValue| {
                let mut a = args.into_vec();
                if name == "loadfile"
                    && let Some(arg) = a.first().filter(|v| !matches!(v, mlua::Value::Nil))
                    && let Some(path) = lua.coerce_string(arg.clone())?
                {
                    let path_str = path.to_str()?;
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

#[cfg(test)]
mod tests {
    #[test]
    fn new_lua_runs_the_generational_gc_with_its_minor_multiplier() {
        let lua = super::new_lua().unwrap();
        // `param` returns the previous value: read it, then put it back
        let (minor, mode): (i64, String) = lua
            .load("local v = collectgarbage('param', 'minormul', 0) collectgarbage('param', 'minormul', v) return v, collectgarbage('generational')")
            .eval()
            .unwrap();
        assert_eq!(minor, i64::from(super::GC_MINOR_MULTIPLIER));
        assert_eq!(mode, "generational", "the VM runs the generational collector");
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
    fn lua_stdout_is_redirected_in_protocol_modes() {
        use crate::{Env, Mode, install};
        use mlua::Lua;
        for mode in [Mode::Json, Mode::Rpc, Mode::Acp] {
            let lua = Lua::new();
            let env = Env {
                cwd: std::env::current_dir().unwrap(),
                mode,
                ui: mare_shared::ui::UiShared::new(),
                config: serde_json::json!({}),
                args: serde_json::json!({}),
            };
            install(&lua, &env).unwrap();
            let same: bool = lua.load("return io.stdout == io.stderr and io.output() == io.stderr").eval().unwrap();
            assert!(same, "io.stdout and io.output() must redirect to io.stderr in {mode:?}");
        }
    }
}
