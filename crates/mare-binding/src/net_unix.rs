//! `mare.net.unix`: a small line-oriented Unix socket client (connect, write a line, read a line,
//! all with timeouts) plus `listen` for the server side. Generic on purpose — integrations such
//! as herdr's pane API or peer sessions build on it.
//! Errors come back as `nil, err` (never raised) so callers can ignore failures cheaply.

use std::sync::Arc;
use std::time::Duration;

use mlua::{Lua, MultiValue, Table, UserData, UserDataMethods, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::sync::Mutex;

use crate::platform::{self, IpcBackend};

/// The local IPC stream of this platform (Unix domain socket; named pipe on Windows).
type Stream = <platform::Ipc as IpcBackend>::Stream;

const DEFAULT_TIMEOUT_MS: u64 = 5000;
/// longest line read_line accepts (protects against a peer that never sends '\n')
const MAX_LINE: usize = 1 << 20;

struct Halves {
    r: BufReader<ReadHalf<Stream>>,
    w: WriteHalf<Stream>,
}

#[derive(Clone)]
pub struct UnixConn(Arc<Mutex<Option<Halves>>>);

fn timeout_of(opts: &Option<Table>, fallback: u64) -> Duration {
    let ms = opts.as_ref().and_then(|t| t.get::<Option<f64>>("timeout_ms").ok().flatten());
    Duration::from_millis(ms.map(|m| m.max(0.0) as u64).unwrap_or(fallback))
}

fn fail(lua: &Lua, msg: impl Into<String>) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(msg.into())?)]))
}

async fn connect(path: &str, d: Duration) -> Result<UnixConn, String> {
    let s = tokio::time::timeout(d, <platform::Ipc as IpcBackend>::connect(path))
        .await
        .map_err(|_| "timeout".to_string())?
        .map_err(|e| e.to_string())?;
    Ok(conn_of(s))
}

impl UnixConn {
    async fn write_line(&self, line: &str, d: Duration) -> Result<(), String> {
        let mut g = self.0.lock().await;
        let h = g.as_mut().ok_or("closed")?;
        let mut buf = line.as_bytes().to_vec();
        if buf.last() != Some(&b'\n') {
            buf.push(b'\n');
        }
        tokio::time::timeout(d, async {
            h.w.write_all(&buf).await?;
            h.w.flush().await
        })
        .await
        .map_err(|_| "timeout".to_string())?
        .map_err(|e| e.to_string())
    }

    async fn read_line(&self, d: Duration) -> Result<String, String> {
        let mut g = self.0.lock().await;
        let h = g.as_mut().ok_or("closed")?;
        let mut buf = Vec::new();
        let n = tokio::time::timeout(d, async {
            let mut total = 0;
            loop {
                let chunk = h.r.fill_buf().await?;
                if chunk.is_empty() {
                    return Ok::<usize, std::io::Error>(total);
                }
                let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
                    Some(i) => (i + 1, true),
                    None => (chunk.len(), false),
                };
                buf.extend_from_slice(&chunk[..take]);
                h.r.consume(take);
                total += take;
                if done || buf.len() > MAX_LINE {
                    return Ok(total);
                }
            }
        })
        .await
        .map_err(|_| "timeout".to_string())?
        .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("eof".into());
        }
        if buf.len() > MAX_LINE {
            return Err("line too long".into());
        }
        while matches!(buf.last(), Some(b'\n' | b'\r')) {
            buf.pop();
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

impl UserData for UnixConn {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // conn:write_line(s [, {timeout_ms}]) -> true | nil, err
        m.add_async_method("write_line", |lua, this, (line, opts): (mlua::LuaString, Option<Table>)| async move {
            let d = timeout_of(&opts, DEFAULT_TIMEOUT_MS);
            match this.write_line(&line.to_str()?, d).await {
                Ok(()) => Ok(MultiValue::from_vec(vec![Value::Boolean(true)])),
                Err(e) => fail(&lua, e),
            }
        });
        // conn:read_line([{timeout_ms}]) -> line | nil, err ("timeout" | "eof" | io error)
        m.add_async_method("read_line", |lua, this, opts: Option<Table>| async move {
            let d = timeout_of(&opts, DEFAULT_TIMEOUT_MS);
            match this.read_line(d).await {
                Ok(s) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(s)?)])),
                Err(e) => fail(&lua, e),
            }
        });
        m.add_async_method("close", |_, this, ()| async move {
            this.0.lock().await.take();
            Ok(())
        });
    }
}

fn conn_of(s: Stream) -> UnixConn {
    let (r, w) = tokio::io::split(s);
    UnixConn(Arc::new(Mutex::new(Some(Halves { r: BufReader::new(r), w }))))
}

/// A listening socket: accepted connections are handed to the Lua handler, each in its own
/// local task. Closing (or dropping) it stops accepting and removes the socket file.
pub struct UnixServer {
    path: std::path::PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl UnixServer {
    fn close(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
            let _ = std::fs::remove_file(&self.path);
            #[cfg(windows)]
            let _ = std::fs::remove_file(platform::pipe::lock_path(&self.path));
        }
    }
}

impl Drop for UnixServer {
    fn drop(&mut self) {
        self.close();
    }
}

impl UserData for UnixServer {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("path", |_, this, ()| Ok(this.path.to_string_lossy().into_owned()));
        m.add_method_mut("close", |_, this, ()| {
            this.close();
            Ok(())
        });
    }
}

fn listen(lua: &Lua, path: &str, handler: mlua::Function, mode: u32) -> Result<UnixServer, String> {
    // connections handled later stay in the context the listener was created in
    let ectx = mare_shared::exec_ctx::current(lua);
    let lua = lua.clone();
    let p = std::path::PathBuf::from(path);
    // a socket file left by a crashed process is replaced only if nobody answers on it
    let l = <platform::Ipc as IpcBackend>::bind(&p, mode).map_err(|e| e.to_string())?;
    let task = tokio::task::spawn_local(async move {
        while let Ok(s) = <platform::Ipc as IpcBackend>::accept(&l).await {
            let (h, lua, ectx) = (handler.clone(), lua.clone(), ectx.clone());
            tokio::task::spawn_local(async move {
                if let Err(e) = mare_shared::exec_ctx::call_in::<()>(&lua, ectx, h, conn_of(s)).await {
                    tracing::warn!("mare.net.unix listener handler: {e}");
                }
            });
        }
    });
    Ok(UnixServer { path: p, task: Some(task) })
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let net: Table = match mare.get::<Value>("net")? {
        Value::Table(t) => t,
        _ => {
            let t = lua.create_table()?;
            mare.set("net", t.clone())?;
            t
        }
    };
    let unix = lua.create_table()?;
    // connect(path [, {timeout_ms}]) -> conn | nil, err
    unix.set(
        "connect",
        lua.create_async_function(|lua, (path, opts): (String, Option<Table>)| {
            let pre = (|| {
                let path = crate::exec_ctx::process_path(&lua, &path)?;
                crate::exec_ctx::check(&lua, "network", &format!("unix:{}", path.display()))?;
                Ok::<_, mlua::Error>(path)
            })();
            async move {
                let path = match pre {
                    Ok(p) => p,
                    Err(e) => return fail(&lua, e.to_string()),
                };
                match connect(&path.to_string_lossy(), timeout_of(&opts, DEFAULT_TIMEOUT_MS)).await {
                    Ok(c) => Ok(MultiValue::from_vec(vec![Value::UserData(lua.create_userdata(c)?)])),
                    Err(e) => fail(&lua, e),
                }
            }
        })?,
    )?;
    // request(path, line [, {timeout_ms}]) -> response line | nil, err
    // one connection, one line out, one line back; timeout_ms bounds the whole exchange
    unix.set(
        "request",
        lua.create_async_function(|lua, (path, line, opts): (String, mlua::LuaString, Option<Table>)| {
            let pre = (|| {
                let path = crate::exec_ctx::process_path(&lua, &path)?;
                crate::exec_ctx::check(&lua, "network", &format!("unix:{}", path.display()))?;
                Ok::<_, mlua::Error>(path)
            })();
            async move {
                let path = match pre {
                    Ok(p) => p,
                    Err(e) => return fail(&lua, e.to_string()),
                };
                let d = timeout_of(&opts, DEFAULT_TIMEOUT_MS);
                let line = line.to_str()?.to_string();
                let r = tokio::time::timeout(d, async {
                    let c = connect(&path.to_string_lossy(), d).await?;
                    c.write_line(&line, d).await?;
                    c.read_line(d).await
                })
                .await
                .unwrap_or_else(|_| Err("timeout".into()));
                match r {
                    Ok(s) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(s)?)])),
                    Err(e) => fail(&lua, e),
                }
            }
        })?,
    )?;
    // listen(path, handler(conn) [, {mode = 0o600}]) -> server | nil, err
    // handler runs (async) once per accepted connection; server:close() stops and unlinks
    unix.set(
        "listen",
        lua.create_function(|lua, (path, handler, opts): (String, mlua::Function, Option<Table>)| {
            // Binding can create parents and replace an existing file. Authorize the exact
            // process-cwd path before the platform layer touches it.
            let path = match crate::exec_ctx::checked_process_path(lua, "write", &path) {
                Ok(p) => p,
                Err(e) => return fail(lua, e.to_string()),
            };
            if let Err(e) = crate::exec_ctx::check(lua, "network", &format!("unix:{}", path.display())) {
                return fail(lua, e.to_string());
            }
            let mode = opts.as_ref().and_then(|t| t.get::<Option<u32>>("mode").ok().flatten()).unwrap_or(0o600);
            match listen(lua, &path.to_string_lossy(), handler, mode) {
                Ok(s) => Ok(MultiValue::from_vec(vec![Value::UserData(lua.create_userdata(s)?)])),
                Err(e) => fail(lua, e),
            }
        })?,
    )?;
    net.set("unix", unix)?;
    Ok(())
}
