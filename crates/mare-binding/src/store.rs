//! `mare.store`: session JSONL append/read.

use std::path::{Path, PathBuf};

use mlua::{Lua, Table, UserData, UserDataMethods, Value};

use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};
use mare_store::{SessionFile, list_sessions, read_entries};

pub struct LuaSessionFile(std::sync::Mutex<SessionFile>);

impl UserData for LuaSessionFile {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("append", |lua, this, v: Value| {
            let j = lua_to_json(lua, v)?;
            this.0.lock().unwrap().append(&j).map_err(rt_err)
        });
        m.add_method("path", |_, this, ()| Ok(this.0.lock().unwrap().path().to_string_lossy().into_owned()));
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "open",
        lua.create_function(|_, p: String| {
            Ok(LuaSessionFile(std::sync::Mutex::new(SessionFile::open(Path::new(&p)).map_err(rt_err)?)))
        })?,
    )?;
    // read(path) -> entries (async: parsing runs on the blocking pool)
    t.set(
        "read",
        lua.create_async_function(|lua, p: String| async move {
            let entries = tokio::task::spawn_blocking(move || read_entries(Path::new(&p)))
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::Value::Array(entries))
        })?,
    )?;
    // list(dir) -> { {path, header, mtime, size} } newest first
    t.set(
        "list",
        lua.create_function(|lua, p: String| {
            let out = lua.create_table()?;
            for (i, s) in list_sessions(Path::new(&p)).into_iter().enumerate() {
                let e = lua.create_table()?;
                e.set("path", s.path.to_string_lossy().into_owned())?;
                if let Some(h) = &s.header {
                    e.set("header", json_to_lua(lua, h)?)?;
                }
                let ms = s.modified.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0);
                e.set("mtime", ms)?;
                e.set("size", s.size)?;
                out.set(i + 1, e)?;
            }
            Ok(out)
        })?,
    )?;
    // dir(cwd) -> sessions directory for a working directory
    t.set(
        "dir",
        lua.create_function(|_, cwd: String| {
            let d: PathBuf = mare_shared::paths::sessions_dir().join(mare_store::cwd_slug(Path::new(&cwd)));
            Ok(d.to_string_lossy().into_owned())
        })?,
    )?;
    t.set("root", mare_shared::paths::sessions_dir().to_string_lossy().into_owned())?;
    mare.set("store", t)?;
    Ok(())
}
