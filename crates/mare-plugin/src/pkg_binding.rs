//! `mare.pkg`: the package manager for the `/pkg` panel (SPEC §3.3). The same operations as
//! `mare pkg …`; git and the network run on the blocking pool, and each returns its log lines.
//!
//! - `status()` -> `{ {name, url, dir, local, installed, commit, dirty, problem, constraint} }`
//! - `run(action, name?)` -> `{ok, log, error?}` — action = sync | upgrade | restore | clean
//! - `extras()` -> the catalog with `enabled` / `recommended` for this project
//! - `set_extra(name, on)` -> true | nil, err (conflicts are refused)
//! - `fetch_catalog()` -> `{ok, log, error?}` (clone the extras repo without enabling anything)

use mlua::{Lua, Table, Value};
use serde_json::{Value as J, json};

use mare_shared::lua::{config_to_json, json_to_lua, rt_err};

fn current_config(lua: &Lua) -> mlua::Result<J> {
    let mare: Table = lua.globals().get("mare")?;
    config_to_json(lua, mare.get::<Value>("config")?)
}

fn outcome(lua: &Lua, r: anyhow::Result<()>, log: Vec<String>) -> mlua::Result<Value> {
    let v = match r {
        Ok(()) => json!({ "ok": true, "log": log }),
        Err(e) => json!({ "ok": false, "log": log, "error": format!("{e:#}") }),
    };
    json_to_lua(lua, &v)
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "status",
        lua.create_async_function(|lua, ()| async move {
            let cfg = current_config(&lua)?;
            let rows = tokio::task::spawn_blocking(move || mare_pkg::status(&cfg)).await.map_err(rt_err)?;
            match rows {
                Ok(r) => json_to_lua(&lua, &serde_json::to_value(r).map_err(rt_err)?),
                Err(e) => Err(mlua::Error::runtime(format!("{e:#}"))),
            }
        })?,
    )?;
    t.set(
        "run",
        lua.create_async_function(|lua, (action, name): (String, Option<String>)| async move {
            let cfg = current_config(&lua)?;
            let (r, log) = tokio::task::spawn_blocking(move || {
                let mut log = vec![];
                let mut sink = |l: String| log.push(l);
                let r = match action.as_str() {
                    "sync" => mare_pkg::sync(&cfg, &mut sink),
                    "upgrade" => mare_pkg::upgrade(&cfg, name.as_deref(), &mut sink),
                    "restore" => mare_pkg::restore(&cfg, &mut sink),
                    "clean" => mare_pkg::remove_unused(&cfg, &mut sink),
                    other => Err(anyhow::anyhow!("unknown action {other} (sync | upgrade | restore | clean)")),
                };
                (r, log)
            })
            .await
            .map_err(rt_err)?;
            outcome(&lua, r, log)
        })?,
    )?;
    t.set(
        "extras",
        lua.create_async_function(|lua, ()| async move {
            let cwd: String = lua.globals().get::<Table>("mare")?.get("cwd")?;
            let r = tokio::task::spawn_blocking(move || mare_pkg::extras(std::path::Path::new(&cwd)))
                .await
                .map_err(rt_err)?;
            match r {
                Ok(list) => json_to_lua(&lua, &serde_json::to_value(list).map_err(rt_err)?),
                Err(e) => Err(mlua::Error::runtime(format!("{e:#}"))),
            }
        })?,
    )?;
    t.set(
        "set_extra",
        lua.create_async_function(|lua, (name, on): (String, bool)| async move {
            let r = tokio::task::spawn_blocking(move || mare_pkg::set_extra(&name, on)).await.map_err(rt_err)?;
            let v = match r {
                Ok(()) => vec![Value::Boolean(true)],
                Err(e) => vec![Value::Nil, Value::String(lua.create_string(format!("{e:#}"))?)],
            };
            Ok(mlua::MultiValue::from_vec(v))
        })?,
    )?;
    t.set(
        "fetch_catalog",
        lua.create_async_function(|lua, ()| async move {
            let (r, log) = tokio::task::spawn_blocking(|| {
                let mut log = vec![];
                let r = mare_pkg::fetch_catalog(&mut |l| log.push(l));
                (r, log)
            })
            .await
            .map_err(rt_err)?;
            outcome(&lua, r, log)
        })?,
    )?;
    t.set("extras_repo", mare_pkg::EXTRAS_REPO)?;
    // mare's own NEWS.md (the copy in the runtime directory is the same text)
    t.set("mare_news", lua.create_function(|_, ()| Ok(crate::news_text().into_owned()))?)?;
    mare.set("pkg", t)
}
