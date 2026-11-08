//! `mare.store`: session JSONL append/read.

use std::path::{Path, PathBuf};

use mlua::{Lua, Table, UserData, UserDataMethods, Value};

use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};
use mare_store::{SessionFile, list_sessions};

use std::sync::{Arc, Mutex};

/// A session file. Appends are plain O_APPEND writes; fsync happens only at the semantic
/// boundaries the session plugin marks with `sync = true` (before a model call, before a
/// side-effecting tool, at each step start — SPEC §3.6, dsh session-checkpoint-policy), at an
/// explicit `flush()`, and on close. No timer-based group commit.
pub struct LuaSessionFile {
    /// `None` once closed (`close()`): the session's lock and in-process registry entry are
    /// released at once, not whenever Lua collects the handle
    file: Arc<Mutex<Option<SessionFile>>>,
}

fn closed() -> mlua::Error {
    mlua::Error::runtime("session file is closed")
}

impl UserData for LuaSessionFile {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // append(entry, {sync = false}) — sync fsyncs now (the semantic boundaries of SPEC §3.6:
        // before a model call, before a side-effecting tool, at each step start); otherwise a
        // plain write, made durable by the next sync / flush
        m.add_method("append", |lua, this, (v, opts): (Value, Option<Table>)| {
            let j = lua_to_json(lua, v)?;
            this.write(vec![j], opts)
        });
        // append_batch({entry, ...}, {sync}) — several entries as one write (one fsync with
        // sync); a failed write or fsync truncates the file back to before the batch
        m.add_method("append_batch", |lua, this, (list, opts): (Table, Option<Table>)| {
            let entries = list
                .sequence_values::<Value>()
                .map(|v| v.and_then(|v| lua_to_json(lua, v)))
                .collect::<mlua::Result<Vec<_>>>()?;
            this.write(entries, opts)
        });
        m.add_method("flush", |_, this, ()| {
            this.file.lock().unwrap().as_mut().ok_or_else(closed)?.flush().map_err(rt_err)
        });
        // checkpoint(): fsync and record a resume checkpoint (length + mtime) in the session index
        // (SPEC §3.6) — after a compaction; a clean close records one automatically
        m.add_async_method("checkpoint", |_, this, ()| {
            let file = this.file.clone();
            async move {
                tokio::task::spawn_blocking(move || match file.lock().unwrap().as_mut() {
                    Some(f) => record_checkpoint(f),
                    None => Ok(false),
                })
                .await
                .map_err(rt_err)?
                .map_err(rt_err)
            }
        });
        // close(): flush, record a checkpoint and release the session (lock + in-process registry)
        // now; idempotent. A second open of a session in this process is refused until then.
        m.add_method("close", |_, this, ()| {
            if let Some(mut f) = this.file.lock().unwrap().take()
                && record_checkpoint(&mut f).is_err()
            {
                let _ = f.flush();
            }
            Ok(())
        });
        // stats() -> {scanned_from, checkpoint_mismatch, torn_bytes}: how open validated the file
        m.add_method("stats", |lua, this, ()| {
            let st = this.file.lock().unwrap().as_ref().ok_or_else(closed)?.stats();
            let t = lua.create_table()?;
            t.set("scanned_from", st.scanned_from)?;
            t.set("checkpoint_mismatch", st.checkpoint_mismatch)?;
            t.set("torn_bytes", st.torn_bytes)?;
            Ok(t)
        });
        m.add_method("path", |_, this, ()| {
            Ok(this.file.lock().unwrap().as_ref().ok_or_else(closed)?.path().to_string_lossy().into_owned())
        });
    }
}

impl LuaSessionFile {
    fn write(&self, entries: Vec<serde_json::Value>, opts: Option<Table>) -> mlua::Result<()> {
        let sync = opts.and_then(|o| o.get::<Option<bool>>("sync").ok().flatten()).unwrap_or(false);
        self.file.lock().unwrap().as_mut().ok_or_else(closed)?.append_batch(&entries, sync).map_err(rt_err)
    }
}

/// fsync, then record the file's resume checkpoint in the session index.
fn record_checkpoint(f: &mut SessionFile) -> anyhow::Result<bool> {
    match f.checkpoint()? {
        Some(c) => {
            mare_store::index::append_checkpoint(&index_path(), f.path(), &c)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

impl Drop for LuaSessionFile {
    // a clean close: flush and record a checkpoint (a crash records none, so the next open
    // validates everything after the previous checkpoint)
    fn drop(&mut self) {
        if let Ok(mut g) = self.file.lock()
            && let Some(f) = g.as_mut()
            && record_checkpoint(f).is_err()
        {
            let _ = f.flush();
        }
    }
}

fn index_path() -> PathBuf {
    mare_shared::paths::session_index_file()
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // open(path) -> handle: lock (`<path>.lock`, inode re-checked) → validate (from the last
    // checkpoint when it matches) → migrate (keeping `<path>.v<N>.bak`) → append (a torn tail is
    // cut first). Errors carry mare_store::LOCKED / OPEN_HERE (already open in this process) /
    // CORRUPT; the file is untouched on any of them.
    t.set(
        "open",
        // open(path, {existing = true}): resuming — a missing file is an error carrying
        // mare_store::NOT_FOUND instead of a new, headerless session (nothing is created)
        lua.create_function(|lua, (p, opts): (String, Option<Table>)| {
            crate::exec_ctx::check(lua, "write", &p)?;
            let existing = opts.and_then(|o| o.get::<Option<bool>>("existing").ok().flatten()).unwrap_or(false);
            // a matching checkpoint lets open validate only what was appended after it
            let cp = mare_store::index::read_checkpoint(&index_path(), Path::new(&p));
            let f = if existing {
                SessionFile::open_existing(Path::new(&p), cp.as_ref())
            } else {
                SessionFile::open_with(Path::new(&p), cp.as_ref())
            };
            Ok(LuaSessionFile { file: Arc::new(Mutex::new(Some(f.map_err(rt_err)?))) })
        })?,
    )?;
    // read(path, {lenient?}) -> entries, skipped, intact, stable (async: parsing runs on the
    // blocking pool). `stable = false`: the file still changed on the stat-checked re-read (a
    // writer appending or rolling back) — mark the read-only view "unstable", never fork from it.
    // `intact`: entries before the first bad line (what a fork of a damaged file may copy).
    // Lock-free with a frozen end; an unterminated final entry never counts. Strict by default: a damaged file (a bad line that isn't a torn tail) is an error carrying
    // mare_store::CORRUPT. `lenient = true` (read-only views of a damaged file) skips bad lines
    // and also returns how many. Never migrates or rewrites the file.
    t.set(
        "read",
        lua.create_async_function(|lua, (p, opts): (String, Option<Table>)| async move {
            let lenient = opts.and_then(|o| o.get::<Option<bool>>("lenient").ok().flatten()).unwrap_or(false);
            let (entries, skipped, intact, stable) = tokio::task::spawn_blocking(move || {
                if lenient {
                    mare_store::read_entries_lenient_stable(Path::new(&p))
                } else {
                    mare_store::read_entries_stable(Path::new(&p)).map(|(e, stable)| {
                        let n = e.len();
                        (e, 0, n, stable)
                    })
                }
            })
            .await
            .map_err(rt_err)?
            .map_err(rt_err)?;
            Ok((json_to_lua(&lua, &serde_json::Value::Array(entries))?, skipped, intact, stable))
        })?,
    )?;
    // list(dir) -> { {path, header, mtime, size} } newest first
    // files(path) -> every file of a session (session, lock, migration backup) — for delete
    t.set(
        "files",
        lua.create_function(|_, p: String| {
            Ok(mare_store::session_files(Path::new(&p))
                .into_iter()
                .map(|f| f.to_string_lossy().into_owned())
                .collect::<Vec<_>>())
        })?,
    )?;
    // delete(path) -> true | nil, err: the session and everything that belongs to it (lock,
    // backup, attachments, snapshots, sub-agent sessions), under its lock — refused (LOCKED /
    // OPEN_HERE) while open. The index is the caller's: append a tombstone {id, deleted = true}.
    t.set(
        "delete",
        lua.create_async_function(|_, p: String| async move {
            let r =
                tokio::task::spawn_blocking(move || mare_store::delete_session(Path::new(&p))).await.map_err(rt_err)?;
            Ok(match r {
                Ok(()) => (true, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            })
        })?,
    )?;
    t.set(
        "list",
        // async: reads the header of every session file in the dir (SPEC §3.6 part five)
        lua.create_async_function(|lua, p: String| async move {
            let sessions = tokio::task::spawn_blocking(move || list_sessions(Path::new(&p))).await.map_err(rt_err)?;
            let out = lua.create_table()?;
            for (i, s) in sessions.into_iter().enumerate() {
                let e = lua.create_table()?;
                e.set("path", s.path.to_string_lossy().into_owned())?;
                if let Some(h) = &s.header {
                    e.set("header", json_to_lua(&lua, h)?)?;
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
    // compaction (and the message it keeps from); `partial` = older history not loaded.
    // Strict (CORRUPT on a bad line in the region read), lock-free, frozen end, read-only.
    t.set(
        "read_from_compaction",
        lua.create_async_function(|lua, p: String| async move {
            // read-only: no migration here (writers migrate under the lock in `open`)
            let (tail, header) = tokio::task::spawn_blocking(move || {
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
            t.set("stable", tail.stable)?;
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
