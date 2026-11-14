//! RPC `terminal.*` endpoints bound to each connection's owner context (`conn.ctx`).

use super::*;

async fn owned_call(conn: &Rc<Conn>, method: &str, opts: Option<Table>) -> Result<Table> {
    let proxy = conn.host.kernel.service_proxy("terminal", Value::UserData(conn.ctx.clone()))?;
    let Value::Table(proxy) = proxy else {
        anyhow::bail!("terminal service is unavailable");
    };
    let function: Function = proxy.get(method)?;
    let mut args = MultiValue::new();
    args.push_back(Value::Table(proxy));
    if let Some(opts) = opts {
        args.push_back(Value::Table(opts));
    }
    let res = function.call_async::<MultiValue>(args).await?;
    match res.into_iter().next() {
        Some(Value::Table(t)) => Ok(t),
        _ => anyhow::bail!("terminal.{method} returned unexpected value"),
    }
}

fn snapshot_from_table(t: &Table) -> Result<proto::TerminalSessionSnapshot> {
    let status = match t.get::<String>("status")?.as_str() {
        "exited" => proto::TerminalStatus::Exited,
        _ => proto::TerminalStatus::Running,
    };
    Ok(proto::TerminalSessionSnapshot {
        session_id: t.get("session_id")?,
        name: t.get("name")?,
        pid: t.get("pid")?,
        cols: t.get("cols")?,
        rows: t.get("rows")?,
        status,
        exit_code: t.get("exit_code")?,
        exit_signal: t.get("exit_signal")?,
        command_exit_code: t.get("command_exit_code")?,
        cursor: t.get("cursor")?,
        truncated: t.get("truncated")?,
        screen: t.get("screen")?,
        view_truncated: t.get("view_truncated")?,
        alternate_screen: t.get("alternate_screen")?,
        prompt_generation: t.get("prompt_generation")?,
    })
}

pub(super) async fn open(conn: &Rc<Conn>, params: proto::TerminalOpenParams) -> Result<J> {
    let lua = conn.host.lua();
    let opts = lua.create_table()?;
    opts.set("name", params.name)?;
    opts.set("cmd", params.cmd)?;
    if let Some(args) = params.args {
        opts.set("args", args)?;
    }
    opts.set("cwd", params.cwd)?;
    if let Some(env) = params.env {
        let env_tbl = lua.create_table()?;
        for (k, v) in env {
            env_tbl.set(k, v)?;
        }
        opts.set("env", env_tbl)?;
    }
    opts.set("cols", params.cols)?;
    opts.set("rows", params.rows)?;
    opts.set("buffer_bytes", params.buffer_bytes)?;
    opts.set("scrollback_lines", params.scrollback_lines)?;
    opts.set("emulate", params.emulate)?;
    let t = owned_call(conn, "open", Some(opts)).await?;
    Ok(serde_json::to_value(snapshot_from_table(&t)?)?)
}

pub(super) async fn send(conn: &Rc<Conn>, params: proto::TerminalSendParams) -> Result<J> {
    let lua = conn.host.lua();
    let opts = lua.create_table()?;
    opts.set("session_id", params.session_id)?;
    opts.set("text", params.text)?;
    opts.set("submit", params.submit)?;
    opts.set("wait_ms", params.wait_ms)?;
    opts.set("max_bytes", params.max_bytes)?;
    opts.set("screen", params.screen)?;
    let t = owned_call(conn, "send", Some(opts)).await?;
    let res = proto::TerminalSendResult {
        snapshot: snapshot_from_table(&t)?,
        output: t.get("output")?,
        next_cursor: t.get("next_cursor")?,
        timed_out: t.get("timed_out")?,
    };
    Ok(serde_json::to_value(res)?)
}

pub(super) async fn read(conn: &Rc<Conn>, params: proto::TerminalReadParams) -> Result<J> {
    let lua = conn.host.lua();
    let opts = lua.create_table()?;
    opts.set("session_id", params.session_id)?;
    opts.set("offset", params.offset)?;
    opts.set("count", params.count)?;
    opts.set("cursor", params.cursor)?;
    opts.set("max_bytes", params.max_bytes)?;
    opts.set("screen", params.screen)?;
    opts.set("wait_ms", params.wait_ms)?;
    let t = owned_call(conn, "read", Some(opts)).await?;
    let res = proto::TerminalReadResult {
        snapshot: snapshot_from_table(&t)?,
        text: t.get("text")?,
        total_lines: t.get("total_lines")?,
        line_begin: t.get("line_begin")?,
        line_end: t.get("line_end")?,
        next_cursor: t.get("next_cursor")?,
    };
    Ok(serde_json::to_value(res)?)
}

pub(super) async fn signal(conn: &Rc<Conn>, params: proto::TerminalSignalParams) -> Result<J> {
    let lua = conn.host.lua();
    let opts = lua.create_table()?;
    opts.set("session_id", params.session_id)?;
    opts.set("signal", params.signal.as_str())?;
    let t = owned_call(conn, "signal", Some(opts)).await?;
    let res = proto::TerminalSignalResult {
        session_id: t.get("session_id")?,
        signal: params.signal,
        target_pgid: t.get("target_pgid")?,
        delivered: t.get("delivered")?,
    };
    Ok(serde_json::to_value(res)?)
}

pub(super) async fn resize(conn: &Rc<Conn>, params: proto::TerminalResizeParams) -> Result<J> {
    let lua = conn.host.lua();
    let opts = lua.create_table()?;
    opts.set("session_id", params.session_id)?;
    opts.set("cols", params.cols)?;
    opts.set("rows", params.rows)?;
    let t = owned_call(conn, "resize", Some(opts)).await?;
    let res = proto::TerminalResizeResult {
        session_id: t.get("session_id")?,
        cols: t.get("cols")?,
        rows: t.get("rows")?,
        ok: t.get("ok")?,
    };
    Ok(serde_json::to_value(res)?)
}

pub(super) async fn close(conn: &Rc<Conn>, params: proto::TerminalCloseParams) -> Result<J> {
    let lua = conn.host.lua();
    let opts = lua.create_table()?;
    opts.set("session_id", params.session_id)?;
    opts.set("grace_ms", params.grace_ms)?;
    let t = owned_call(conn, "close", Some(opts)).await?;
    let res = proto::TerminalCloseResult {
        session_id: t.get("session_id")?,
        stopped: t.get("stopped")?,
        stop_unconfirmed: t.get("stop_unconfirmed")?,
        exit_code: t.get("exit_code")?,
        exit_signal: t.get("exit_signal")?,
    };
    Ok(serde_json::to_value(res)?)
}

pub(super) async fn list(conn: &Rc<Conn>) -> Result<J> {
    let t = owned_call(conn, "list", None).await?;
    let mut sessions = Vec::new();
    for entry in t.sequence_values::<Table>() {
        sessions.push(snapshot_from_table(&entry?)?);
    }
    Ok(serde_json::to_value(proto::TerminalListResult { sessions })?)
}
