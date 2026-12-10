//! Rust backing for `mare.test.host(opts?)`: creates an isolated [`mare_kernel::Kernel`]
//! sharing the Lua VM and built-in service contracts, without touching outer-host state.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use mare_kernel::{Kernel, KernelInner};
use mlua::{Function, Lua, Table};

fn register_test_workspace_host_methods(lua: &Lua, test_kernel: &Kernel) -> mlua::Result<()> {
    let cwd = lua
        .globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<String>("cwd"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| ".".into())
        });
    let trusted = Arc::new(AtomicBool::new(false));
    let get_trusted = trusted.clone();
    let get_cwd = cwd.clone();
    test_kernel.register_host_method(
        mare_shared::WORKSPACE_SERVICE_NAME,
        "get",
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, ()| {
            let t = lua.create_table()?;
            t.set("root", get_cwd.as_str())?;
            t.set("trusted", get_trusted.load(Ordering::Relaxed))?;
            t.set("dirs", lua.create_sequence_from([get_cwd.as_str()])?)?;
            Ok(t)
        })?,
    )?;
    test_kernel.register_host_method_async(
        mare_shared::WORKSPACE_SERVICE_NAME,
        "set_trust",
        mare_shared::lua::reg::internal_async_fn(lua, move |lua, (next_trusted, _save): (bool, Option<bool>)| {
            let trusted = trusted.clone();
            async move {
                trusted.store(next_trusted, Ordering::Relaxed);
                lua.create_table()
            }
        })?,
    )?;
    Ok(())
}

/// Build the async Lua function passed into `preset/test.lua` for `mare.test.host(opts?)`.
pub(crate) fn build_factory(lua: &Lua) -> mlua::Result<Function> {
    mare_shared::lua::reg::async_fn(lua, "mare.test.host", |lua, opts: Option<Table>| async move {
        let outer = lua
            .app_data_ref::<Weak<KernelInner>>()
            .and_then(|weak| Kernel::from_weak(&weak))
            .ok_or_else(|| mlua::Error::runtime("mare.test.host(): kernel is not booted in this Lua VM"))?;

        let test_kernel = outer.new_isolated_from()?;
        register_test_workspace_host_methods(&lua, &test_kernel)?;
        let tk_weak = test_kernel.weak();
        let load_builtin = mare_shared::lua::reg::internal_sync_fn(&lua, move |_, name: String| {
            let k = Kernel::from_weak(&tk_weak).ok_or_else(|| mlua::Error::runtime("test host is disposed"))?;
            let src = crate::loader::builtin_sources()
                .into_iter()
                .find(|s| s.name_hint == name)
                .ok_or_else(|| mlua::Error::runtime(format!("unknown built-in plugin `{name}`")))?;
            let def = k.load_def(&src).map_err(|e| mlua::Error::runtime(e.to_string()))?;
            let table = def.table.clone();
            k.upsert_test_def(def);
            Ok(table)
        })?;

        outer.boot_isolated_test_host(&test_kernel, load_builtin, opts).await
    })
}
