//! The `mare.webserver` Lua primitives installed for the built-in `webserver` service plugin.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Weak;

use mlua::{Function, Lua, Table, Value};

use mare_kernel::{ErrorValue, Kernel, KernelInner, ServiceCallError};
use mare_shared::web_panel::PanelSpecV1;

use super::{RegisterAssetsArgs, RouteCallback, WebRegistry, WebRouteRequest, WebRouteResponse, service_err};

fn normalize_panel_json_arrays(val: &mut serde_json::Value) {
    let Some(obj) = val.as_object_mut() else { return };
    if let Some(reqs) = obj.get_mut("requires_services") {
        if reqs.as_object().is_some_and(|m| m.is_empty()) {
            *reqs = serde_json::Value::Array(Vec::new());
        } else if let Some(arr) = reqs.as_array_mut() {
            for item in arr.iter_mut() {
                if let Some(req_obj) = item.as_object_mut() {
                    for key in ["methods", "optional_methods", "capabilities"] {
                        if let Some(v) = req_obj.get_mut(key)
                            && v.as_object().is_some_and(|m| m.is_empty())
                        {
                            *v = serde_json::Value::Array(Vec::new());
                        }
                    }
                }
            }
        }
    }
}

/// Install `mare.webserver` primitives onto `mare` for the built-in `webserver` service plugin.
pub(crate) fn install_lua(
    lua: &Lua,
    mare: &Table,
    registry: Rc<WebRegistry>,
    kernel: Weak<KernelInner>,
    host_id: u64,
    session_id_cell: Rc<RefCell<Option<String>>>,
    cwd: PathBuf,
) -> anyhow::Result<()> {
    let tbl = lua.create_table()?;

    let reg_get = registry.clone();
    mare_shared::lua::reg::set_sync_fn(lua, &tbl, "mare.webserver", "get", move |lua, ()| {
        let info = reg_get.listener();
        let mut val = serde_json::json!({ "running": info.running });
        if info.running {
            if let Some(u) = &info.url {
                val["url"] = u.clone().into();
            }
            if let Some(u) = &info.ws_url {
                val["ws_url"] = u.clone().into();
            }
            if let Some(h) = &info.host {
                val["host"] = h.clone().into();
            }
            if let Some(p) = info.port {
                val["port"] = p.into();
            }
            val["tls"] = info.tls.into();
            val["trusted_hosts"] = serde_json::json!(info.trusted_hosts);
        }
        mare_shared::lua::json_to_lua(lua, &val)
    })?;

    let reg_routes = registry.clone();
    mare_shared::lua::reg::set_sync_fn(lua, &tbl, "mare.webserver", "list_routes", move |lua, ()| {
        mare_shared::lua::json_to_lua(lua, &serde_json::Value::Array(reg_routes.list_routes()))
    })?;

    let reg_assets = registry.clone();
    mare_shared::lua::reg::set_sync_fn(lua, &tbl, "mare.webserver", "list_assets", move |lua, ()| {
        mare_shared::lua::json_to_lua(lua, &serde_json::Value::Array(reg_assets.list_assets()))
    })?;

    let reg_panels = registry.clone();
    let k_panels = kernel.clone();
    let sid_panels = session_id_cell.clone();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "list_panels",
        move |lua, (session_id, caller): (Option<String>, Value)| {
            if let Some(requested_sid) = session_id {
                let trimmed = requested_sid.trim();
                let current_sid = sid_panels.borrow();
                if trimmed.is_empty() || current_sid.as_deref() != Some(trimmed) {
                    return Err(mlua::Error::external(ServiceCallError::Coded(ErrorValue {
                        code: "unknown_session".to_string(),
                        message: format!("unknown session `{requested_sid}`"),
                        data: None,
                    })));
                }
            }
            let k = Kernel::from_weak(&k_panels);
            let caller_id = k.as_ref().and_then(|kernel| kernel.resolve_lua_caller_id(&caller));
            let panels = reg_panels.list_panels_for_caller(k.as_ref(), caller_id);
            let val = serde_json::to_value(panels)
                .map_err(|e| mlua::Error::external(format!("failed to serialize panels: {e}")))?;
            mare_shared::lua::json_to_lua(lua, &val)
        },
    )?;

    let reg_rp = registry.clone();
    let k_rp = kernel;
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "register_panel",
        move |lua, (owner_name, params): (Option<String>, Value)| {
            let mut val = mare_shared::lua::strict_lua_to_json(lua, params).map_err(|e| {
                mlua::Error::external(service_err("invalid_panel", format!("invalid panel specification: {e}")))
            })?;
            normalize_panel_json_arrays(&mut val);
            let spec: PanelSpecV1 = serde_json::from_value(val).map_err(|e| {
                mlua::Error::external(service_err("invalid_panel", format!("invalid panel specification: {e}")))
            })?;
            let plugin = owner_name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "root".to_string());
            let k = Kernel::from_weak(&k_rp);
            let reg_id = reg_rp.register_panel(host_id, k.as_ref(), plugin, spec).map_err(mlua::Error::external)?;
            let reg_drop = Rc::downgrade(&reg_rp);
            mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
                let removed = reg_drop.upgrade().is_some_and(|r| r.unregister_panel(&reg_id));
                Ok(removed)
            })
        },
    )?;

    let reg_r = registry.clone();
    let sid_r = session_id_cell.clone();
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "register_route",
        move |lua, (owner_name, path, opts): (Option<String>, String, Option<Table>)| {
            let method = opts
                .as_ref()
                .and_then(|o| o.get::<Option<String>>("method").ok().flatten())
                .unwrap_or_else(|| "GET".to_string());
            let handle: Option<Function> = opts.as_ref().and_then(|o| o.get("handle").ok());
            let handle = handle.ok_or_else(|| {
                mlua::Error::external(service_err("invalid_route", "register_route requires a `handle` callback"))
            })?;
            let reg_key = Rc::new(RefCell::new(Some(lua.create_registry_value(handle)?)));
            let reg_key_cb = reg_key.clone();
            let weak_lua = lua.weak();
            let cb: RouteCallback = Rc::new(move |req: WebRouteRequest| {
                let weak_lua = weak_lua.clone();
                let func = weak_lua
                    .try_upgrade()
                    .and_then(|l| reg_key_cb.borrow().as_ref().and_then(|k| l.registry_value::<Function>(k).ok()));
                Box::pin(async move {
                    let Some(func) = func else {
                        return Err("route handler lua VM unavailable".to_string());
                    };
                    let Some(l) = weak_lua.try_upgrade() else {
                        return Err("route handler lua VM gone".to_string());
                    };
                    let req_json = serde_json::to_value(&req).map_err(|e| e.to_string())?;
                    let req_val = mare_shared::lua::json_to_lua(&l, &req_json).map_err(|e| e.to_string())?;
                    let res = func.call_async::<Value>(req_val).await.map_err(|e| e.to_string())?;
                    let res_json = mare_shared::lua::strict_lua_to_json(&l, res).map_err(|e| e.to_string())?;
                    serde_json::from_value::<WebRouteResponse>(res_json)
                        .map_err(|e| format!("route handler response invalid: {e}"))
                })
            });
            let route_id = reg_r
                .register_route(&method, &path, host_id, sid_r.clone(), owner_name, cb)
                .map_err(mlua::Error::external)?;
            let reg_drop = Rc::downgrade(&reg_r);
            let weak_lua_drop = lua.weak();
            mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
                if let Some(key) = reg_key.borrow_mut().take()
                    && let Some(l) = weak_lua_drop.try_upgrade()
                {
                    let _ = l.remove_registry_value(key);
                }
                let removed = reg_drop.upgrade().is_some_and(|r| r.unregister_route(&route_id));
                Ok(removed)
            })
        },
    )?;

    let reg_a = registry;
    let sid_a = session_id_cell;
    mare_shared::lua::reg::set_sync_fn(
        lua,
        &tbl,
        "mare.webserver",
        "register_assets",
        move |lua, (owner_name, dir, opts): (Option<String>, String, Option<Table>)| {
            let prefix = opts
                .as_ref()
                .and_then(|o| o.get::<Option<String>>("prefix").ok().flatten())
                .unwrap_or_else(|| "/".to_string());
            let index = opts.as_ref().and_then(|o| o.get::<Option<String>>("index").ok().flatten());
            let fallback = opts.as_ref().and_then(|o| o.get::<Option<String>>("fallback").ok().flatten());
            let raw_path = Path::new(&dir);
            let resolved_dir = if raw_path.is_absolute() { raw_path.to_path_buf() } else { cwd.join(raw_path) };
            let asset_id = reg_a
                .register_assets_with_logical_root(
                    RegisterAssetsArgs {
                        prefix: &prefix,
                        dir: &resolved_dir,
                        root_guard: None,
                        index: index.as_deref(),
                        fallback: fallback.as_deref(),
                        host_id,
                        owner_session_id: sid_a.clone(),
                        plugin: owner_name,
                        declarative: false,
                    },
                    Some(&cwd),
                )
                .map_err(mlua::Error::external)?;
            let reg_drop = Rc::downgrade(&reg_a);
            mare_shared::lua::reg::internal_sync_fn(lua, move |_, ()| {
                let removed = reg_drop.upgrade().is_some_and(|r| r.unregister_asset(&asset_id));
                Ok(removed)
            })
        },
    )?;

    mare.set(mare_plugin::WEBSERVER_GLOBAL_NAME, tbl)?;
    Ok(())
}
