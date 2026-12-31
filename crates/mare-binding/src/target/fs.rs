//! `Target.fs` read subset backed by `mare_exec::client::Connection`.

use std::sync::Arc;

use mare_exec::client::{ExecError, WriteTargetOptions};
use mare_exec::protocol::{ReadWindowParams, Stat};
use mlua::{Lua, MultiValue, Table, Value};

use mare_shared::lua::{reg, rt_err};

use super::{RemoteTarget, check_remote_exec_policy, exec_error_tuple, opt, opt_bool, opt_usize};

/// Strictly require a Lua string for filesystem path arguments.
struct StrictPath(String);

impl mlua::FromLua for StrictPath {
    fn from_lua(value: Value, _lua: &Lua) -> mlua::Result<Self> {
        match value {
            Value::String(s) => Ok(Self(s.to_str()?.to_owned())),
            other => {
                Err(mlua::Error::FromLuaConversionError { from: other.type_name(), to: "string".into(), message: None })
            }
        }
    }
}

fn check_no_nul(path: &str) -> mlua::Result<()> {
    if path.contains('\0') {
        return Err(rt_err("invalid path: contains NUL byte"));
    }
    Ok(())
}

fn stat_to_lua(lua: &Lua, stat: Stat) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("kind", stat.kind)?;
    t.set("size", stat.size)?;
    t.set("mtime", stat.mtime)?;
    t.set("ctime", stat.ctime)?;
    if let Some(mode) = stat.mode {
        t.set("mode", mode)?;
    }
    if let Some(nlink) = stat.nlink {
        t.set("nlink", nlink)?;
    }
    Ok(t)
}

/// Default per-line and total-output caps when Lua omits them on `read_window`.
/// Protocol v1 requires explicit bounds; 32 MiB matches `MAX_WHOLE_FILE_BYTES`.
const DEFAULT_READ_WINDOW_CAP_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn build_remote_fs(lua: &Lua, target: &Arc<RemoteTarget>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    install_resolve(lua, &t, target)?;
    install_stat(lua, &t, target)?;
    install_exists(lua, &t, target)?;
    install_list(lua, &t, target)?;
    install_read(lua, &t, target)?;
    install_read_window(lua, &t, target)?;
    install_sniff(lua, &t, target)?;
    install_realpath(lua, &t, target)?;
    install_identity(lua, &t, target)?;
    install_write(lua, &t, target)?;
    install_mkdir(lua, &t, target)?;
    install_remove(lua, &t, target)?;
    install_rename(lua, &t, target)?;
    Ok(t)
}

fn install_resolve(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_sync_fn(
        lua,
        t,
        "mare.TargetFs",
        "resolve",
        move |_, (StrictPath(p), base): (StrictPath, Option<StrictPath>)| {
            check_no_nul(&p)?;
            if let Some(b) = &base {
                check_no_nul(&b.0)?;
            }
            Ok(tgt.resolve_path(&p, base.as_ref().map(|b| b.0.as_str())))
        },
    )
}

fn install_stat(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "stat",
        move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let tgt = Arc::clone(&tgt);
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&p)?;
                let strict = opt_bool(opts.as_ref(), "strict")?;
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let resolved = tgt.resolve_path_with(conn.info(), &p, None);
                match conn.stat(&resolved).await {
                    Ok(stat) => Ok(MultiValue::from_vec(vec![Value::Table(stat_to_lua(&lua, stat)?)])),
                    Err(ExecError::Fs { .. }) if !strict => Ok(MultiValue::from_vec(vec![Value::Nil])),
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}

fn install_exists(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(lua, t, "mare.TargetFs", "exists", move |lua, StrictPath(p): StrictPath| {
        let tgt = Arc::clone(&tgt);
        async move {
            check_remote_exec_policy(&lua, tgt.handle.id())?;
            check_no_nul(&p)?;
            let conn = match tgt.open_and_remember().await {
                Ok(c) => c,
                Err(e) => return exec_error_tuple(&lua, &e),
            };
            let resolved = tgt.resolve_path_with(conn.info(), &p, None);
            match conn.stat(&resolved).await {
                Ok(_) => Ok(MultiValue::from_vec(vec![Value::Boolean(true)])),
                Err(ExecError::Fs { .. }) => Ok(MultiValue::from_vec(vec![Value::Boolean(false)])),
                Err(e) => exec_error_tuple(&lua, &e),
            }
        }
    })
}

fn install_list(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "list",
        move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let tgt = Arc::clone(&tgt);
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&p)?;
                let strict = opt_bool(opts.as_ref(), "strict")?;
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let resolved = tgt.resolve_path_with(conn.info(), &p, None);
                match conn.list(&resolved, strict).await {
                    Ok(entries) => {
                        let out = lua.create_table()?;
                        for (idx, entry) in entries.into_iter().enumerate() {
                            let row = lua.create_table()?;
                            row.set("name", entry.name)?;
                            row.set("kind", entry.kind)?;
                            out.set(idx + 1, row)?;
                        }
                        Ok(MultiValue::from_vec(vec![Value::Table(out)]))
                    }
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}

fn install_read(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "read",
        move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let tgt = Arc::clone(&tgt);
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&p)?;
                let max_bytes = opt::<u64>(opts.as_ref(), "max_bytes")?;
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let resolved = tgt.resolve_path_with(conn.info(), &p, None);
                match conn.read(&resolved, max_bytes).await {
                    Ok(mut bytes) => {
                        bytes.reserve_exact(1);
                        Ok(MultiValue::from_vec(vec![Value::String(lua.create_external_string(bytes)?)]))
                    }
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}

fn install_read_window(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "read_window",
        move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let tgt = Arc::clone(&tgt);
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&p)?;
                let offset = opt_usize(opts.as_ref(), "offset")?.unwrap_or(1).max(1);
                let limit = opt_usize(opts.as_ref(), "limit")?.unwrap_or(usize::MAX);
                let max_line_bytes =
                    opt_usize(opts.as_ref(), "max_line_bytes")?.unwrap_or(DEFAULT_READ_WINDOW_CAP_BYTES);
                let max_output_bytes =
                    opt_usize(opts.as_ref(), "max_output_bytes")?.unwrap_or(DEFAULT_READ_WINDOW_CAP_BYTES);
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let resolved = tgt.resolve_path_with(conn.info(), &p, None);
                let params = ReadWindowParams { path: resolved, offset, limit, max_line_bytes, max_output_bytes };
                match conn.read_window(params).await {
                    Ok(res) => {
                        let out = lua.create_table()?;
                        out.set("lines", res.lines)?;
                        out.set("total", res.total)?;
                        out.set("size", res.size)?;
                        out.set("hash", res.hash)?;
                        out.set("truncated", res.truncated)?;
                        out.set("truncated_lines", res.truncated_lines)?;
                        out.set("encoding", res.encoding)?;
                        Ok(MultiValue::from_vec(vec![Value::Table(out)]))
                    }
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}

fn install_sniff(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(lua, t, "mare.TargetFs", "sniff", move |lua, StrictPath(p): StrictPath| {
        let tgt = Arc::clone(&tgt);
        async move {
            check_remote_exec_policy(&lua, tgt.handle.id())?;
            check_no_nul(&p)?;
            let conn = match tgt.open_and_remember().await {
                Ok(c) => c,
                Err(e) => return exec_error_tuple(&lua, &e),
            };
            let resolved = tgt.resolve_path_with(conn.info(), &p, None);
            match conn.sniff(&resolved).await {
                Ok(res) => {
                    let out = lua.create_table()?;
                    out.set("binary", res.binary)?;
                    out.set("kind", res.kind)?;
                    out.set("size", res.size)?;
                    if let Some(enc) = res.encoding {
                        out.set("encoding", enc)?;
                    }
                    Ok(MultiValue::from_vec(vec![Value::Table(out)]))
                }
                Err(e) => exec_error_tuple(&lua, &e),
            }
        }
    })
}

fn install_realpath(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(lua, t, "mare.TargetFs", "realpath", move |lua, StrictPath(p): StrictPath| {
        let tgt = Arc::clone(&tgt);
        async move {
            check_remote_exec_policy(&lua, tgt.handle.id())?;
            check_no_nul(&p)?;
            let conn = match tgt.open_and_remember().await {
                Ok(c) => c,
                Err(e) => return exec_error_tuple(&lua, &e),
            };
            let resolved = tgt.resolve_path_with(conn.info(), &p, None);
            match conn.realpath(&resolved).await {
                Ok(real) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(real)?)])),
                Err(e) => exec_error_tuple(&lua, &e),
            }
        }
    })
}

fn install_identity(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(lua, t, "mare.TargetFs", "identity", move |lua, StrictPath(p): StrictPath| {
        let tgt = Arc::clone(&tgt);
        async move {
            check_remote_exec_policy(&lua, tgt.handle.id())?;
            check_no_nul(&p)?;
            let msg = format!(
                "remote environment {} does not support fs.identity (not in exec protocol v1)",
                tgt.handle.id()
            );
            Ok(MultiValue::from_vec(vec![
                Value::Nil,
                Value::String(lua.create_string(msg)?),
                Value::String(lua.create_string("ENV_UNSUPPORTED")?),
            ]))
        }
    })
}

fn install_write(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "write",
        move |lua, (StrictPath(p), data, opts): (StrictPath, mlua::LuaString, Option<Table>)| {
            let tgt = Arc::clone(&tgt);
            let data = data.as_bytes().to_vec();
            let append = opt_bool(opts.as_ref(), "append");
            let atomic = opt_bool(opts.as_ref(), "atomic");
            let create_new = opt_bool(opts.as_ref(), "create_new");
            let mode = opt::<u32>(opts.as_ref(), "mode");
            let expected_hash = opt::<String>(opts.as_ref(), "expected_hash");
            let capture_snapshot = opt_bool(opts.as_ref(), "capture_snapshot");
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&p)?;
                let write_opts = WriteTargetOptions {
                    append: append?,
                    atomic: atomic?,
                    create_new: create_new?,
                    mode: mode?,
                    expected_hash: expected_hash?,
                    no_follow: true,
                    refuse_links: false,
                };
                let fallback = capture_snapshot?.then_some("rpc.fs.write");
                let snap = crate::snapshot::capture_context(&lua, fallback);
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let resolved = tgt.resolve_path_with(conn.info(), &p, None);
                let env_id = tgt.handle.id();
                let generation = tgt.handle.generation();
                if let Some(s) = &snap {
                    s.capture_remote(&conn, env_id, generation, &resolved).await;
                }
                let handle = &tgt.handle;
                let res = conn
                    .write_file(
                        &resolved,
                        &data,
                        &write_opts,
                        |tmp| handle.record_orphan_temp(tmp.to_owned()),
                        |tmp| handle.clear_orphan_temp(tmp),
                    )
                    .await;
                match res {
                    Ok(()) => {
                        if let Some(s) = &snap {
                            let known = (!write_opts.append).then_some(data.as_slice());
                            s.after_remote(&conn, env_id, generation, &resolved, known, false).await;
                        }
                        Ok(MultiValue::from_vec(vec![Value::Boolean(true)]))
                    }
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}

fn install_mkdir(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "mkdir",
        move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let tgt = Arc::clone(&tgt);
            let recursive = opt::<bool>(opts.as_ref(), "recursive").map(|v| v.unwrap_or(true));
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&p)?;
                let recursive = recursive?;
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let resolved = tgt.resolve_path_with(conn.info(), &p, None);
                match conn.mkdir(&resolved, recursive).await {
                    Ok(()) => Ok(MultiValue::from_vec(vec![Value::Boolean(true)])),
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}

fn install_remove(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "remove",
        move |lua, (StrictPath(p), recursive): (StrictPath, Option<bool>)| {
            let tgt = Arc::clone(&tgt);
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&p)?;
                let snap = crate::snapshot::capture_context(&lua, None);
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let resolved = tgt.resolve_path_with(conn.info(), &p, None);
                let env_id = tgt.handle.id();
                let generation = tgt.handle.generation();
                let mut captured = false;
                if let Some(s) = &snap
                    && conn.stat_nofollow(&resolved).await.is_ok_and(|st| st.kind == "file")
                {
                    s.capture_remote(&conn, env_id, generation, &resolved).await;
                    captured = true;
                }
                match conn.remove(&resolved, recursive.unwrap_or(false), false).await {
                    Ok(()) => {
                        if captured && let Some(s) = &snap {
                            s.after_remote(&conn, env_id, generation, &resolved, None, true).await;
                        }
                        Ok(MultiValue::from_vec(vec![Value::Boolean(true)]))
                    }
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}

fn install_rename(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(
        lua,
        t,
        "mare.TargetFs",
        "rename",
        move |lua, (StrictPath(a), StrictPath(b)): (StrictPath, StrictPath)| {
            let tgt = Arc::clone(&tgt);
            async move {
                check_remote_exec_policy(&lua, tgt.handle.id())?;
                check_no_nul(&a)?;
                check_no_nul(&b)?;
                let snap = crate::snapshot::capture_context(&lua, None);
                let conn = match tgt.open_and_remember().await {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                };
                let from = tgt.resolve_path_with(conn.info(), &a, None);
                let to = tgt.resolve_path_with(conn.info(), &b, None);
                let env_id = tgt.handle.id();
                let generation = tgt.handle.generation();
                if let Some(s) = &snap {
                    s.capture_remote(&conn, env_id, generation, &from).await;
                    s.capture_remote(&conn, env_id, generation, &to).await;
                }
                match conn.rename(&from, &to).await {
                    Ok(()) => {
                        if let Some(s) = &snap {
                            s.after_remote(&conn, env_id, generation, &from, None, true).await;
                            s.after_remote(&conn, env_id, generation, &to, None, false).await;
                        }
                        Ok(MultiValue::from_vec(vec![Value::Boolean(true)]))
                    }
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        },
    )
}
