//! `mare.pty`: pseudo-terminal processes (interactive programs; SPEC §5.1, phase two).
//! Reads happen on a blocking thread and arrive through a channel, so Lua awaits them.

use std::io::{Read, Write};
use std::sync::Mutex;

use mlua::{Lua, Table, UserData, UserDataMethods, Value};
use portable_pty::{CommandBuilder, MasterPty, PtySize};

use super::platform::{self, PtyBackend};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use mare_shared::lua::rt_err;

pub struct Pty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn portable_pty::Child + Send + Sync>>,
    rx: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
}

impl UserData for Pty {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("write", |_, this, data: mlua::LuaString| {
            let mut w = this.writer.lock().unwrap();
            w.write_all(&data.as_bytes()).map_err(rt_err)?;
            w.flush().map_err(rt_err)
        });
        // read() -> next output chunk | nil when the process closed the terminal
        // (EOF on a pty master can lag behind the child's exit, so exit + drained buffer also ends)
        m.add_async_method("read", |lua, this, ()| async move {
            let mut rx = this.rx.lock().await;
            loop {
                tokio::select! {
                    chunk = rx.recv() => {
                        return match chunk {
                            Some(b) => Ok(Value::String(lua.create_string(&b)?)),
                            None => Ok(Value::Nil),
                        };
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                        let exited = this.child.lock().unwrap().try_wait().ok().flatten().is_some();
                        if exited {
                            // give the reader thread a moment to deliver the tail
                            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                            return match rx.try_recv() {
                                Ok(b) => Ok(Value::String(lua.create_string(&b)?)),
                                Err(_) => Ok(Value::Nil),
                            };
                        }
                    }
                }
            }
        });
        m.add_method("resize", |_, this, (cols, rows): (u16, u16)| {
            this.master.lock().unwrap().resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }).map_err(rt_err)
        });
        m.add_method("kill", |_, this, ()| this.child.lock().unwrap().kill().map_err(rt_err));
        // try_wait() -> exit code | nil while running
        m.add_method("try_wait", |_, this, ()| {
            Ok(this.child.lock().unwrap().try_wait().map_err(rt_err)?.map(|s| s.exit_code()))
        });
        m.add_method("pid", |_, this, ()| Ok(this.child.lock().unwrap().process_id()));
    }
}

/// spawn{cmd, args, cwd, env, cols=80, rows=24} -> Pty
fn spawn(opts: Table, default_cwd: &str) -> mlua::Result<Pty> {
    let cmd: String = opts.get("cmd")?;
    let args: Vec<String> = opts.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
    let cols = opts.get::<Option<u16>>("cols")?.unwrap_or(80);
    let rows = opts.get::<Option<u16>>("rows")?.unwrap_or(24);
    let pair = <platform::Pty as PtyBackend>::system()
        .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
        .map_err(rt_err)?;
    let mut cb = CommandBuilder::new(&cmd);
    cb.args(&args);
    cb.cwd(opts.get::<Option<String>>("cwd")?.unwrap_or_else(|| default_cwd.to_string()));
    if let Some(env) = opts.get::<Option<Table>>("env")? {
        for p in env.pairs::<String, String>() {
            let (k, v) = p?;
            cb.env(k, v);
        }
    }
    let child = pair.slave.spawn_command(cb).map_err(rt_err)?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(rt_err)?;
    let writer = pair.master.take_writer().map_err(rt_err)?;
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("mare-pty".into())
        .spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(rt_err)?;
    Ok(Pty {
        master: Mutex::new(pair.master),
        writer: Mutex::new(writer),
        child: Mutex::new(child),
        rx: AsyncMutex::new(rx),
    })
}

pub fn install(lua: &Lua, mare: &Table, cwd: String) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "spawn",
        lua.create_function(move |lua, opts: Table| {
            // a PTY can't be wrapped in the OS sandbox yet: refused inside a confined tool call
            crate::exec_ctx::refuse_unconfinable(lua, "a terminal (pty)")?;
            spawn(opts, &cwd)
        })?,
    )?;
    mare.set("pty", t)?;
    Ok(())
}
