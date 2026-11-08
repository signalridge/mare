//! `mare.store`: session JSONL append/read.

use std::path::{Path, PathBuf};

use mlua::{Lua, Table, UserData, UserDataMethods, Value};

use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};
use mare_store::{SessionFile, list_sessions, read_entries};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A session file with group commit: non-sync appends are fsynced by a flusher ~50ms later.
pub struct LuaSessionFile {
    file: Arc<Mutex<SessionFile>>,
    flush_scheduled: Arc<AtomicBool>,
}

impl UserData for LuaSessionFile {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // append(entry, {sync = false}) — sync fsyncs now (messages before a model request /
        // tool run); otherwise the write is flushed by the group-commit timer
        m.add_method("append", |lua, this, (v, opts): (Value, Option<Table>)| {
            let j = lua_to_json(lua, v)?;
            let sync = opts.and_then(|o| o.get::<Option<bool>>("sync").ok().flatten()).unwrap_or(false);
            this.file.lock().unwrap().append(&j, sync).map_err(rt_err)?;
            if !sync && !this.flush_scheduled.swap(true, Ordering::AcqRel) {
                let file = this.file.clone();
                let flag = this.flush_scheduled.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    flag.store(false, Ordering::Release);
                    let _ = tokio::task::spawn_blocking(move || file.lock().unwrap().flush()).await;
                });
            }
            Ok(())
        });
        m.add_method("flush", |_, this, ()| this.file.lock().unwrap().flush().map_err(rt_err));
        m.add_method("path", |_, this, ()| Ok(this.file.lock().unwrap().path().to_string_lossy().into_owned()));
    }
}

impl Drop for LuaSessionFile {
    fn drop(&mut self) {
        if let Ok(mut f) = self.file.lock() {
            let _ = f.flush();
        }
    }
}

fn index_path() -> PathBuf {
    mare_shared::paths::session_index_file()
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "open",
        lua.create_function(|lua, p: String| {
            crate::exec_ctx::check(lua, "write", &p)?;
            Ok(LuaSessionFile {
                file: Arc::new(Mutex::new(SessionFile::open(Path::new(&p)).map_err(rt_err)?)),
                flush_scheduled: Arc::new(AtomicBool::new(false)),
            })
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
    // read_from_compaction(path) -> {entries, partial}: reverse read back to the latest
    // compaction (and the message it keeps from); `partial` = older history not loaded
    t.set(
        "read_from_compaction",
        lua.create_async_function(|lua, p: String| async move {
            let (tail, header) = tokio::task::spawn_blocking(move || {
                mare_store::migrate(Path::new(&p)).map_err(|e| rt_err(format!("migrating session: {e}")))?;
                let tail = mare_store::reverse::read_from_compaction(Path::new(&p))?;
                let header = mare_store::read_header(Path::new(&p));
                anyhow::Ok((tail, header))
            })
            .await
            .map_err(rt_err)?
            .map_err(rt_err)?;
            let t = lua.create_table()?;
            if let Some(h) = header {
                t.set("header", json_to_lua(&lua, &h)?)?;
            }
            t.set("entries", json_to_lua(&lua, &serde_json::Value::Array(tail.entries))?)?;
            t.set("partial", tail.partial)?;
            Ok(t)
        })?,
    )?;
    // read_tail(path, n) -> last n entries
    t.set(
        "read_tail",
        lua.create_async_function(|lua, (p, n): (String, usize)| async move {
            let v = tokio::task::spawn_blocking(move || mare_store::reverse::read_tail(Path::new(&p), n))
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::Value::Array(v))
        })?,
    )?;
    // index_append(entry): one short O_APPEND line in ~/.local/share/mare/sessions/index.jsonl
    t.set(
        "index_append",
        lua.create_async_function(|lua, v: Value| async move {
            let j = lua_to_json(&lua, v)?;
            tokio::task::spawn_blocking(move || {
                let idx = index_path();
                mare_store::index::append(&idx, &j)?;
                if mare_store::index::needs_compaction(&idx) {
                    let _ = mare_store::index::compact(&idx);
                }
                anyhow::Ok(())
            })
            .await
            .map_err(rt_err)?
            .map_err(rt_err)
        })?,
    )?;
    // index_read() -> sessions newest first (rebuilds the index from session files when it is
    // missing); never opens session files otherwise
    t.set(
        "index_read",
        lua.create_async_function(|lua, ()| async move {
            let v = tokio::task::spawn_blocking(|| {
                let idx = index_path();
                if !idx.exists() {
                    let _ = mare_store::index::rebuild(&mare_shared::paths::sessions_dir(), &idx);
                }
                mare_store::index::read(&idx)
            })
            .await
            .map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::Value::Array(v))
        })?,
    )?;
    t.set(
        "index_rebuild",
        lua.create_async_function(|_, ()| async move {
            tokio::task::spawn_blocking(|| {
                mare_store::index::rebuild(&mare_shared::paths::sessions_dir(), &index_path())
            })
            .await
            .map_err(rt_err)?
            .map_err(rt_err)
        })?,
    )?;
    // file_contains(path, query) -> bool (streamed; for cancellable content search)
    t.set(
        "file_contains",
        lua.create_async_function(|_, (p, q): (String, String)| async move {
            tokio::task::spawn_blocking(move || mare_store::index::file_contains(Path::new(&p), &q))
                .await
                .map_err(rt_err)
        })?,
    )?;
    // search(path, query) -> snippet | nil: first match in message text (case-insensitive)
    t.set(
        "search",
        lua.create_async_function(|_, (p, q): (String, String)| async move {
            tokio::task::spawn_blocking(move || mare_store::index::content_snippet(Path::new(&p), &q))
                .await
                .map_err(rt_err)
        })?,
    )?;
    t.set("root", mare_shared::paths::sessions_dir().to_string_lossy().into_owned())?;
    mare.set("store", t)?;
    Ok(())
}
