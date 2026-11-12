//! `mare.store`: session JSONL append/read.

use std::path::{Path, PathBuf};

use mlua::{Lua, Table, UserData, UserDataMethods, Value};

use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};
use mare_store::index::{Kinds, Query};
use mare_store::{SessionFile, list_sessions_with_unsupported};

use std::sync::{Arc, Mutex};

/// A session file. Appends are plain O_APPEND writes; fsync happens only at the semantic
/// boundaries the session plugin marks with `sync = true` (before a model call, before a
/// side-effecting tool, at each step start — SPEC §3.6, dsh session-checkpoint-policy), at an
/// explicit `flush()`, and on close. No timer-based group commit.
pub struct LuaSessionFile {
    /// `None` once closed (`close()`): the session's lock and in-process registry entry are
    /// released at once, not whenever Lua collects the handle
    file: Arc<Mutex<Option<SessionFile>>>,
    /// an open journal arms the durable-start gate for tool calls in this VM (SPEC §3.6)
    journal: crate::exec_gate::JournalHold,
}

fn closed() -> mlua::Error {
    mlua::Error::runtime("session file is closed")
}

/// Session management touches locks, indexes and related files, so it is a host operation.
fn host_only(lua: &Lua, operation: &str) -> mlua::Result<()> {
    if mare_shared::exec_ctx::current(lua).is_some() {
        return Err(rt_err(format!("store: {operation} is unavailable inside a tool call")));
    }
    Ok(())
}

fn check_handle_read(lua: &Lua, file: &LuaSessionFile) -> mlua::Result<()> {
    let path = file.file.lock().unwrap().as_ref().ok_or_else(closed)?.path().to_string_lossy().into_owned();
    crate::exec_ctx::check(lua, "read", &path)
}

impl UserData for LuaSessionFile {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // append(entry, {sync = false, ack}) — sync fsyncs now (the semantic boundaries of SPEC
        // §3.6: before a model call, before a side-effecting tool, at each step start); otherwise
        // a plain write, made durable by the next sync / flush. `ack = call_id` requires a
        // matching tool_state/started entry, implies sync, and admits the call once fsynced.
        m.add_method("append", |lua, this, (v, opts): (Value, Option<Table>)| {
            host_only(lua, "append")?;
            let j = lua_to_json(lua, v)?;
            this.write(vec![j], opts)
        });
        // append_batch({entry, ...}, {sync, ack}) — several entries as one write (one fsync with
        // sync); a failed write or fsync truncates the file back to before the batch
        m.add_method("append_batch", |lua, this, (list, opts): (Table, Option<Table>)| {
            host_only(lua, "append_batch")?;
            let entries = list
                .sequence_values::<Value>()
                .map(|v| v.and_then(|v| lua_to_json(lua, v)))
                .collect::<mlua::Result<Vec<_>>>()?;
            this.write(entries, opts)
        });
        m.add_method("flush", |lua, this, ()| {
            host_only(lua, "flush")?;
            this.file.lock().unwrap().as_mut().ok_or_else(closed)?.flush().map_err(rt_err)
        });
        // Select this writable journal as the session whose tool starts gate execution.
        m.add_method("activate", |lua, this, ()| {
            host_only(lua, "activate")?;
            this.journal.activate()
        });
        // checkpoint(): fsync and record a resume checkpoint (length + mtime) in the session index
        // (SPEC §3.6) — after a compaction; a clean close records one automatically
        m.add_async_method("checkpoint", |lua, this, ()| {
            let allowed = host_only(&lua, "checkpoint");
            let file = this.file.clone();
            async move {
                allowed?;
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
        m.add_method("close", |lua, this, ()| {
            host_only(lua, "close")?;
            this.journal.release();
            if let Some(mut f) = this.file.lock().unwrap().take()
                && record_checkpoint(&mut f).is_err()
            {
                let _ = f.flush();
            }
            Ok(())
        });
        // stats() -> {scanned_from, checkpoint_mismatch, torn_bytes}: how open validated the file
        m.add_method("stats", |lua, this, ()| {
            check_handle_read(lua, this)?;
            let st = this.file.lock().unwrap().as_ref().ok_or_else(closed)?.stats();
            let t = lua.create_table()?;
            t.set("scanned_from", st.scanned_from)?;
            t.set("checkpoint_mismatch", st.checkpoint_mismatch)?;
            t.set("torn_bytes", st.torn_bytes)?;
            Ok(t)
        });
        m.add_method("path", |lua, this, ()| {
            check_handle_read(lua, this)?;
            Ok(this.file.lock().unwrap().as_ref().ok_or_else(closed)?.path().to_string_lossy().into_owned())
        });
        m.add_method("matches_path", |lua, this, path: String| {
            host_only(lua, "matches_path")?;
            Ok(this.file.lock().unwrap().as_ref().ok_or_else(closed)?.matches_path(Path::new(&path)))
        });
    }
}

impl LuaSessionFile {
    fn write(&self, entries: Vec<serde_json::Value>, opts: Option<Table>) -> mlua::Result<()> {
        let opt = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<Value>>(k).ok().flatten());
        let ack = match opt("ack") {
            None => None,
            Some(Value::String(s)) => Some(s.to_string_lossy()),
            Some(v) => return Err(rt_err(format!("append: ack must be a call id string, got {}", v.type_name()))),
        };
        if let Some(id) = ack.as_deref() {
            self.journal.check_ack()?;
            let matching_start = entries.iter().any(|entry| {
                entry.get("type").and_then(serde_json::Value::as_str) == Some("tool_state")
                    && entry.get("state").and_then(serde_json::Value::as_str) == Some("started")
                    && entry.get("call_id").and_then(serde_json::Value::as_str) == Some(id)
            });
            if !matching_start {
                return Err(rt_err("ack requires a tool_state started record with the same call_id"));
            }
        }
        let sync = ack.is_some() || matches!(opt("sync"), Some(Value::Boolean(true)));
        self.file.lock().unwrap().as_mut().ok_or_else(closed)?.append_batch(&entries, sync).map_err(rt_err)?;
        if let Some(id) = ack {
            self.journal.ack(id)?;
        }
        Ok(())
    }
}

/// fsync, then record the file's resume checkpoint in the session index (which also catches
/// the session's row up with what was appended).
fn record_checkpoint(f: &mut SessionFile) -> anyhow::Result<bool> {
    match f.checkpoint()? {
        Some(c) => {
            let ix = mare_store::index::shared(&sessions_root())?;
            ix.lock().unwrap_or_else(|e| e.into_inner()).set_checkpoint(f.path(), &c)?;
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

fn sessions_root() -> PathBuf {
    mare_shared::paths::sessions_dir()
}

/// The session index, built from session files on first use.
fn ready_index() -> anyhow::Result<mare_store::index::Shared> {
    mare_store::index::ready(&sessions_root())
}

/// The resume checkpoint of a session file (none when the index can't be read: a full scan).
fn read_checkpoint(path: &Path) -> Option<mare_store::Checkpoint> {
    let ix = mare_store::index::shared(&sessions_root()).ok()?;
    let ix = ix.lock().unwrap_or_else(|e| e.into_inner());
    ix.checkpoint(path).ok().flatten()
}

/// `index_read` options: scope = "all" | "cwd" | "project" (default "all"; `cwd` defaults to
/// `mare.cwd`), archived = false | true | "any" (default false), kind = "session" | "main" |
/// "fork" | "agent" | "any" (default "session": main sessions and forks), nonempty, id,
/// id_prefix, parent, limit, offset.
fn query_of(lua: &Lua, opts: Option<Table>) -> mlua::Result<Query> {
    let mut q = Query { archived: Some(false), ..Default::default() };
    let Some(o) = opts else { return Ok(q) };
    let s = |k: &str| o.get::<Option<String>>(k);
    let cwd = match s("cwd")? {
        Some(c) => c,
        None => lua.globals().get::<Table>("mare")?.get::<Option<String>>("cwd")?.unwrap_or_default(),
    };
    match s("scope")?.as_deref() {
        None | Some("all") => {}
        Some("cwd") => q.cwd = Some(cwd),
        Some("project") => q.project_root = Some(mare_store::index::project_root(&cwd)),
        Some(other) => return Err(mlua::Error::runtime(format!("index_read: unknown scope {other:?}"))),
    }
    q.archived = match o.get::<Value>("archived")? {
        Value::Nil | Value::Boolean(false) => Some(false),
        Value::Boolean(true) => Some(true),
        Value::String(x) if x.to_str()? == "any" => None,
        other => return Err(mlua::Error::runtime(format!("index_read: archived = {other:?}"))),
    };
    q.kinds = match s("kind")?.as_deref() {
        None | Some("session") => Kinds::Sessions,
        Some("main") => Kinds::Main,
        Some("fork") => Kinds::Fork,
        Some("agent") => Kinds::Agent,
        Some("any") => Kinds::Any,
        Some(other) => return Err(mlua::Error::runtime(format!("index_read: unknown kind {other:?}"))),
    };
    q.nonempty = o.get::<Option<bool>>("nonempty")?.unwrap_or(false);
    (q.id, q.id_prefix, q.parent) = (s("id")?, s("id_prefix")?, s("parent")?);
    q.limit = o.get::<Option<i64>>("limit")?;
    q.offset = o.get::<Option<i64>>("offset")?.unwrap_or(0);
    Ok(q)
}

fn rows_to_lua(lua: &Lua, rows: &[mare_store::index::Row]) -> mlua::Result<Value> {
    json_to_lua(lua, &serde_json::Value::Array(rows.iter().map(|r| r.to_json()).collect()))
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // open(path) -> handle: lock (`<path>.lock`, inode re-checked) → validate (from the last
    // checkpoint when it matches) → append (a torn tail is cut first). Unsupported versions
    // are rejected; the file and existing backups are left untouched.
    t.set(
        "open",
        // open(path, {existing = true}): resuming — a missing file is an error carrying
        // mare_store::NOT_FOUND instead of a new, headerless session (nothing is created)
        lua.create_function(|lua, (p, opts): (String, Option<Table>)| {
            host_only(lua, "open")?;
            let existing =
                opts.as_ref().and_then(|o| o.get::<Option<bool>>("existing").ok().flatten()).unwrap_or(false);
            let auxiliary =
                opts.as_ref().map(|o| o.get::<Option<bool>>("auxiliary")).transpose()?.flatten().unwrap_or(false);
            // a matching checkpoint lets open validate only what was appended after it
            let cp = read_checkpoint(Path::new(&p));
            let create_new =
                opts.as_ref().map(|o| o.get::<Option<bool>>("create_new")).transpose()?.flatten().unwrap_or(false);
            if existing && create_new {
                return Err(rt_err("store.open: existing and create_new are mutually exclusive"));
            }
            let f = if create_new {
                SessionFile::create_new(Path::new(&p))
            } else if existing {
                SessionFile::open_existing(Path::new(&p), cp.as_ref())
            } else {
                SessionFile::open_with(Path::new(&p), cp.as_ref())
            };
            let file = Arc::new(Mutex::new(Some(f.map_err(rt_err)?)));
            let defer_activation = opts
                .as_ref()
                .map(|o| o.get::<Option<bool>>("defer_activation"))
                .transpose()?
                .flatten()
                .unwrap_or(false);
            Ok(LuaSessionFile { file, journal: crate::exec_gate::JournalHold::new(lua, auxiliary, defer_activation)? })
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
        lua.create_async_function(|lua, (p, opts): (String, Option<Table>)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                let lenient = opts.and_then(|o| o.get::<Option<bool>>("lenient").ok().flatten()).unwrap_or(false);
                let (entries, skipped, intact, stable) = tokio::task::spawn_blocking(move || {
                    if lenient {
                        mare_store::read_entries_lenient_stable(&p)
                    } else {
                        mare_store::read_entries_stable(&p).map(|(e, stable)| {
                            let n = e.len();
                            (e, 0, n, stable)
                        })
                    }
                })
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                Ok((json_to_lua(&lua, &serde_json::Value::Array(entries))?, skipped, intact, stable))
            }
        })?,
    )?;
    // list(dir) -> { {path, header, mtime, size} } newest first
    // files(path) -> every file of a session (session, lock, migration backup) — for delete
    t.set(
        "files",
        lua.create_function(|lua, p: String| {
            host_only(lua, "files")?;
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
        lua.create_async_function(|lua, p: String| {
            let allowed = host_only(&lua, "delete");
            async move {
                allowed?;
                let r = tokio::task::spawn_blocking(move || mare_store::delete_session(Path::new(&p)))
                    .await
                    .map_err(rt_err)?;
                Ok(match r {
                    Ok(()) => (true, None),
                    Err(e) => (false, Some(format!("{e:#}"))),
                })
            }
        })?,
    )?;
    t.set(
        "list",
        // async: reads the header of every session file in the dir (SPEC §3.6 part five)
        lua.create_async_function(|lua, p: String| {
            let allowed = host_only(&lua, "list");
            async move {
                allowed?;
                let (sessions, unsupported) =
                    tokio::task::spawn_blocking(move || list_sessions_with_unsupported(Path::new(&p)))
                        .await
                        .map_err(rt_err)?;
                let out = lua.create_table()?;
                for (i, s) in sessions.into_iter().enumerate() {
                    let e = lua.create_table()?;
                    e.set("path", s.path.to_string_lossy().into_owned())?;
                    if let Some(h) = &s.header {
                        e.set("header", json_to_lua(&lua, h)?)?;
                    }
                    let ms =
                        s.modified.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0);
                    e.set("mtime", ms)?;
                    e.set("size", s.size)?;
                    out.set(i + 1, e)?;
                }
                Ok((out, unsupported))
            }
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
        lua.create_async_function(|lua, p: String| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                let (tail, header) = tokio::task::spawn_blocking(move || {
                    let tail = mare_store::reverse::read_from_compaction(&p)?;
                    let header = mare_store::read_header(&p);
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
            }
        })?,
    )?;
    // read_tail(path, n) -> last n entries
    t.set(
        "read_tail",
        lua.create_async_function(|lua, (p, n): (String, usize)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                let v = tokio::task::spawn_blocking(move || mare_store::reverse::read_tail(&p, n))
                    .await
                    .map_err(rt_err)?
                    .map_err(rt_err)?;
                json_to_lua(&lua, &serde_json::Value::Array(v))
            }
        })?,
    )?;
    // index_append(entry) -> row | nil: after appending to a session file, bring its index row
    // up to date with the file ({path, cwd?}: every field comes from the file; `cwd` is the
    // directory a live writer runs in). {id, path, deleted = true}: the session's files were
    // deleted, drop its row (and its sub-agents'). Errors are the caller's to log: the session
    // file stays the source of truth and a reconcile repairs the row.
    t.set(
        "index_append",
        lua.create_async_function(|lua, entry: Table| {
            let allowed = host_only(&lua, "index_append");
            async move {
                allowed?;
                let path: Option<String> = entry.get("path")?;
                let id: Option<String> = entry.get("id")?;
                let cwd: Option<String> = entry.get("cwd")?;
                let deleted = entry.get::<Option<bool>>("deleted")?.unwrap_or(false);
                let row = tokio::task::spawn_blocking(move || {
                    let ix = mare_store::index::shared(&sessions_root())?;
                    let mut ix = ix.lock().unwrap_or_else(|e| e.into_inner());
                    if deleted {
                        ix.remove(id.as_deref(), path.as_deref().map(Path::new))?;
                        return anyhow::Ok(None);
                    }
                    let path = path.ok_or_else(|| anyhow::anyhow!("index_append: no path"))?;
                    ix.update(Path::new(&path), cwd.as_deref())
                })
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                match row {
                    Some(r) => json_to_lua(&lua, &r.to_json()),
                    None => Ok(Value::Nil),
                }
            }
        })?,
    )?;
    // index_read(opts?) -> rows, total, unsupported paths. Check changed files on this page so
    // an unsupported session cannot remain selectable through a stale index row.
    t.set(
        "index_read",
        lua.create_async_function(|lua, opts: Option<Table>| {
            let allowed = host_only(&lua, "index_read");
            async move {
                allowed?;
                let q = query_of(&lua, opts)?;
                let (rows, total, unsupported) = tokio::task::spawn_blocking(move || match ready_index() {
                    Ok(ix) => {
                        let mut index = ix.lock().unwrap_or_else(|e| e.into_inner());
                        let (rows, total) = index.list_checked(&q)?;
                        Ok((rows, total, index.unsupported()))
                    }
                    Err(e) => {
                        let detail = format!("{e:#}");
                        if mare_store::index::must_report_error(&e) {
                            anyhow::bail!("{detail}");
                        }
                        tracing::warn!("session index unavailable, scanning session files: {detail}");
                        mare_store::index::scan_list_with_unsupported(&sessions_root(), &q)
                    }
                })
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                Ok((rows_to_lua(&lua, &rows)?, total, unsupported))
            }
        })?,
    )?;
    // index_reconcile() -> {files, updated, removed, failed}: make the index agree with the
    // session files (stat only for unchanged ones); the session plugin runs it in the
    // background at startup
    t.set(
        "index_reconcile",
        lua.create_async_function(|lua, ()| {
            let allowed = host_only(&lua, "index_reconcile");
            async move {
                allowed?;
                let r = tokio::task::spawn_blocking(|| mare_store::index::reconcile(&ready_index()?))
                    .await
                    .map_err(rt_err)?
                    .map_err(rt_err)?;
                let t = lua.create_table()?;
                t.set("files", r.files)?;
                t.set("updated", r.updated)?;
                t.set("removed", r.removed)?;
                t.set("failed", r.failed)?;
                t.set("unsupported", r.unsupported)?;
                Ok(t)
            }
        })?,
    )?;
    // index_notice() -> reason | nil: why the index had to be rebuilt in this process (corrupt,
    // schema version change, file missing), handed out once — the caller shows one notice.
    // Opens the database if needed; reads no session file and builds nothing.
    t.set(
        "index_notice",
        lua.create_function(|lua, ()| {
            host_only(lua, "index_notice")?;
            let ix = mare_store::index::shared(&sessions_root()).map_err(rt_err)?;
            let why = ix.lock().unwrap_or_else(|e| e.into_inner()).take_notice();
            Ok(why)
        })?,
    )?;
    // index_rebuild() -> row count: every row re-derived from the session files (order and
    // checkpoints kept)
    t.set(
        "index_rebuild",
        lua.create_async_function(|lua, ()| {
            let allowed = host_only(&lua, "index_rebuild");
            async move {
                allowed?;
                tokio::task::spawn_blocking(|| ready_index()?.lock().unwrap_or_else(|e| e.into_inner()).rebuild())
                    .await
                    .map_err(rt_err)?
                    .map_err(rt_err)
            }
        })?,
    )?;
    // file_contains(path, query) -> bool (streamed; for cancellable content search)
    t.set(
        "file_contains",
        lua.create_async_function(|lua, (p, q): (String, String)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                tokio::task::spawn_blocking(move || mare_store::index::file_contains(&p, &q)).await.map_err(rt_err)
            }
        })?,
    )?;
    // search(path, query) -> snippet | nil: first match in message text (case-insensitive)
    t.set(
        "search",
        lua.create_async_function(|lua, (p, q): (String, String)| {
            let path = crate::exec_ctx::checked_process_path(&lua, "read", &p);
            async move {
                let p = path?;
                tokio::task::spawn_blocking(move || mare_store::index::content_snippet(&p, &q)).await.map_err(rt_err)
            }
        })?,
    )?;
    t.set("root", mare_shared::paths::sessions_dir().to_string_lossy().into_owned())?;
    mare.set("store", t)?;
    Ok(())
}
