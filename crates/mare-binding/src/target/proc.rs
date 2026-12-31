//! `Target.proc` (`run`, `which`, `shell`) backed by `mare_exec::client::Connection`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use mare_exec::client::{ExecError, ProcessEvent, ProcessSpec};
use mare_exec::protocol::{Signal, Stream};
use mlua::{Function, Lua, MultiValue, Table, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use mare_shared::lua::{reg, rt_err};

use super::{RemoteTarget, check_remote_exec_policy, exec_error_tuple, opt_bool};
use crate::headtail::HeadTail;
use crate::outdecode::StreamDecoder;
use crate::proc::{INTERRUPT_WAIT, POST_EXIT_DRAIN, STOP_GRACE, open_spill};
use crate::task::opt_token;

const DEFAULT_MAX_OUTPUT: usize = 4 * 1024 * 1024;
const CLOSE_DRAIN_WAIT: Duration = Duration::from_secs(5);
const SIGNAL_WAIT: Duration = Duration::from_secs(5);

struct RemoteRunOpts {
    argv: Vec<String>,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    timeout: Option<Duration>,
    grace: Duration,
    on_output: Option<Function>,
    max_output: usize,
    spill: Option<String>,
    spill_prefix: Option<String>,
    merge_stderr: bool,
    token: Option<CancellationToken>,
}

fn parse_run_opts(opts: &Table) -> mlua::Result<RemoteRunOpts> {
    let input: Option<Value> = opts.get("input")?;
    if !matches!(input, None | Some(Value::Nil)) {
        return Err(rt_err("ENV_UNSUPPORTED: stdin is not available on a remote environment yet"));
    }
    let cmd: String = opts.get("cmd")?;
    if cmd.is_empty() {
        return Err(rt_err("cmd must be a non-empty string"));
    }
    let args: Vec<String> = opts.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(cmd);
    argv.extend(args);
    let cwd: Option<String> = opts.get("cwd")?;
    // Explicit overrides only; the controller's own environment is never sent.
    let mut env = BTreeMap::new();
    if let Some(e) = opts.get::<Option<Table>>("env")? {
        for pair in e.pairs::<String, String>() {
            let (k, v) = pair?;
            env.insert(k, v);
        }
    }
    let timeout = opts.get::<Option<f64>>("timeout_ms")?.map(|ms| Duration::from_millis(ms.max(0.0) as u64));
    let grace = opts
        .get::<Option<f64>>("kill_grace_ms")?
        .map(|ms| Duration::from_millis(ms.max(0.0) as u64))
        .unwrap_or(STOP_GRACE);
    let on_output: Option<Function> = opts.get("on_output")?;
    let max_output = opts.get::<Option<usize>>("max_output")?.unwrap_or(DEFAULT_MAX_OUTPUT);
    let token = opt_token(&Some(opts.clone()));
    let spill = opts.get::<Option<String>>("spill")?;
    let spill_prefix = opts.get::<Option<String>>("spill_prefix")?;
    let merge_stderr = opts.get::<Option<String>>("stderr")?.as_deref() == Some("merge");
    Ok(RemoteRunOpts {
        argv,
        cwd,
        env,
        timeout,
        grace,
        on_output,
        max_output,
        spill,
        spill_prefix,
        merge_stderr,
        token,
    })
}

struct StreamBufs {
    ob: HeadTail,
    eb: HeadTail,
    od: StreamDecoder,
    ed: StreamDecoder,
    spill: Option<crate::projection::SpillWriter>,
    merge: bool,
}

impl StreamBufs {
    fn new(max_output: usize, spill: Option<crate::projection::SpillWriter>, merge: bool) -> Self {
        Self {
            ob: HeadTail::new(max_output),
            eb: HeadTail::new(max_output),
            od: StreamDecoder::new(),
            ed: StreamDecoder::new(),
            spill,
            merge,
        }
    }

    async fn push_stdout(
        &mut self,
        lua: &Lua,
        ectx: &Option<Table>,
        on_output: Option<&Function>,
        text: &str,
    ) -> mlua::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.ob.push(text.as_bytes());
        if let Some(s) = self.spill.as_mut() {
            s.write(text.as_bytes()).await;
        }
        if let Some(f) = on_output {
            let _ = mare_shared::exec_ctx::call_in::<()>(lua, ectx.clone(), f.clone(), lua.create_string(text)?).await;
        }
        Ok(())
    }

    async fn push_chunk(
        &mut self,
        lua: &Lua,
        ectx: &Option<Table>,
        on_output: Option<&Function>,
        stream: Stream,
        data: &[u8],
    ) -> mlua::Result<()> {
        match stream {
            Stream::Stdout => {
                let text = self.od.push(data);
                self.push_stdout(lua, ectx, on_output, &text).await?;
            }
            Stream::Stderr => {
                let text = self.ed.push(data);
                if self.merge {
                    self.push_stdout(lua, ectx, on_output, &text).await?;
                } else {
                    self.eb.push(text.as_bytes());
                }
            }
        }
        Ok(())
    }

    async fn finish_decoders(
        &mut self,
        lua: &Lua,
        ectx: &Option<Table>,
        on_output: Option<&Function>,
    ) -> mlua::Result<()> {
        let out_tail = self.od.finish();
        self.push_stdout(lua, ectx, on_output, &out_tail).await?;
        let err_tail = self.ed.finish();
        if !err_tail.is_empty() {
            if self.merge {
                self.push_stdout(lua, ectx, on_output, &err_tail).await?;
            } else {
                self.eb.push(err_tail.as_bytes());
            }
        }
        Ok(())
    }
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

struct ExitInfo {
    code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    stop_unconfirmed: bool,
    background_left: bool,
}

struct StopState {
    exit_code: Option<Option<i32>>,
    exit_signal: Option<i32>,
    lost: Option<ExecError>,
    closed: bool,
}

async fn drain_until(
    rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    lua: &Lua,
    ectx: &Option<Table>,
    on_output: Option<&Function>,
    bufs: &mut StreamBufs,
    state: &mut StopState,
    wait: Duration,
) -> mlua::Result<()> {
    let deadline = tokio::time::Instant::now() + wait;
    while !state.closed && state.lost.is_none() {
        tokio::select! {
            biased;
            ev = rx.recv() => match ev {
                Some(ProcessEvent::Output { stream, data }) => {
                    bufs.push_chunk(lua, ectx, on_output, stream, &data).await?;
                }
                Some(ProcessEvent::Exited { code, signal }) => {
                    state.exit_code = Some(code);
                    state.exit_signal = signal;
                }
                Some(ProcessEvent::Closed) | None => state.closed = true,
                Some(ProcessEvent::Lost(e)) => state.lost = Some(e),
            },
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }
    Ok(())
}

async fn send_signal_bounded(process: &mare_exec::client::RemoteProcess, sig: Signal, state: &mut StopState) {
    match tokio::time::timeout(SIGNAL_WAIT, process.signal(sig)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) if e.code() == Some("ENV_LOST") => state.lost = Some(e),
        Ok(Err(_)) | Err(_) => {}
    }
}

async fn stop_remote(
    process: &mare_exec::client::RemoteProcess,
    rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    lua: &Lua,
    ectx: &Option<Table>,
    on_output: Option<&Function>,
    bufs: &mut StreamBufs,
    (grace, cancelled): (Duration, bool),
) -> mlua::Result<StopState> {
    let mut state = StopState { exit_code: None, exit_signal: None, lost: None, closed: false };

    let first_sig = if cancelled { Signal::Interrupt } else { Signal::Terminate };
    let first_wait = if cancelled { INTERRUPT_WAIT } else { grace };
    send_signal_bounded(process, first_sig, &mut state).await;
    if state.lost.is_none() {
        drain_until(rx, lua, ectx, on_output, bufs, &mut state, first_wait).await?;
    }

    if !state.closed && state.lost.is_none() && cancelled {
        send_signal_bounded(process, Signal::Terminate, &mut state).await;
        if state.lost.is_none() {
            drain_until(rx, lua, ectx, on_output, bufs, &mut state, grace).await?;
        }
    }

    if !state.closed && state.lost.is_none() {
        send_signal_bounded(process, Signal::Kill, &mut state).await;
        if state.lost.is_none() {
            drain_until(rx, lua, ectx, on_output, bufs, &mut state, CLOSE_DRAIN_WAIT).await?;
        }
    }

    Ok(state)
}

fn build_result(lua: &Lua, bufs: StreamBufs, info: ExitInfo) -> mlua::Result<Table> {
    let spill_incomplete = bufs.spill.as_ref().is_some_and(crate::projection::SpillWriter::had_error);
    let dropped = bufs.ob.omitted() + bufs.eb.omitted();
    let ob = bufs.ob.finish();
    let eb = bufs.eb.finish();
    let t = lua.create_table()?;
    t.set("code", info.code)?;
    t.set("signal", info.signal)?;
    t.set("success", info.code == Some(0) && info.signal.is_none())?;
    t.set("stdout", lua.create_string(ob)?)?;
    t.set("stderr", lua.create_string(eb)?)?;
    t.set("timed_out", info.timed_out)?;
    t.set("cancelled", info.cancelled)?;
    if info.stop_unconfirmed {
        t.set("stop_unconfirmed", true)?;
    }
    if info.background_left {
        t.set("background_left", true)?;
    }
    t.set("dropped", dropped)?;
    t.set("spill_incomplete", spill_incomplete)?;
    t.set("spill_unfinished", false)?;
    Ok(t)
}

fn pre_cancelled(lua: &Lua) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("code", Value::Nil)?;
    t.set("signal", Value::Nil)?;
    t.set("success", false)?;
    t.set("stdout", lua.create_string("")?)?;
    t.set("stderr", lua.create_string("")?)?;
    t.set("timed_out", false)?;
    t.set("cancelled", true)?;
    t.set("dropped", 0usize)?;
    t.set("spill_incomplete", false)?;
    t.set("spill_unfinished", false)?;
    Ok(t)
}

pub(super) fn build_remote_proc(lua: &Lua, target: &Arc<RemoteTarget>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    install_run(lua, &t, target)?;
    install_which(lua, &t, target)?;
    install_shell(lua, &t, target)?;
    Ok(t)
}

fn install_which(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(lua, t, "mare.TargetProc", "which", move |lua, name: String| {
        let tgt = Arc::clone(&tgt);
        async move {
            check_remote_exec_policy(&lua, tgt.handle.id())?;
            let conn = match tgt.open_and_remember().await {
                Ok(c) => c,
                Err(e) => return exec_error_tuple(&lua, &e),
            };
            match conn.which(&name).await {
                Ok(Some(path)) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(path)?)])),
                Ok(None) => Ok(MultiValue::from_vec(vec![Value::Nil])),
                Err(e) => exec_error_tuple(&lua, &e),
            }
        }
    })
}

fn install_shell(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(lua, t, "mare.TargetProc", "shell", move |lua, opts: Option<Table>| {
        let tgt = Arc::clone(&tgt);
        async move {
            check_remote_exec_policy(&lua, tgt.handle.id())?;
            let login = match opts.as_ref().map(|o| opt_bool(Some(o), "login")).transpose()? {
                Some(_) => opts.as_ref().and_then(|o| o.get::<Option<bool>>("login").ok().flatten()).unwrap_or(true),
                None => true,
            };
            let conn = match tgt.open_and_remember().await {
                Ok(c) => c,
                Err(e) => return exec_error_tuple(&lua, &e),
            };
            let Some(shell) = conn.info().shell.clone() else {
                let msg = format!("environment {} reported no shell", tgt.handle.id());
                return Ok(MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(msg)?)]));
            };
            let arg = if login && matches!(shell.kind.as_str(), "bash" | "zsh") { "-lc" } else { "-c" };
            let out = lua.create_table()?;
            out.set("path", shell.path)?;
            out.set("args", vec![arg])?;
            out.set("transport", "argv")?;
            out.set("kind", shell.kind)?;
            Ok(MultiValue::from_vec(vec![Value::Table(out)]))
        }
    })
}

fn install_run(lua: &Lua, t: &Table, target: &Arc<RemoteTarget>) -> mlua::Result<()> {
    let tgt = Arc::clone(target);
    reg::set_async_fn(lua, t, "mare.TargetProc", "run", move |lua, opts: Table| {
        let tgt = Arc::clone(&tgt);
        async move {
            check_remote_exec_policy(&lua, tgt.handle.id())?;
            let ectx = mare_shared::exec_ctx::current(&lua);
            let ro = parse_run_opts(&opts)?;
            if ro.token.as_ref().is_some_and(CancellationToken::is_cancelled) {
                if let Some(path) = ro.spill.as_deref() {
                    crate::proc::checked_spill_path(&lua, path, ro.spill_prefix.as_deref(), None)?;
                }
                return Ok(MultiValue::from_vec(vec![Value::Table(pre_cancelled(&lua)?)]));
            }
            if let Some(path) = ro.spill.as_deref() {
                crate::proc::checked_spill_path(&lua, path, ro.spill_prefix.as_deref(), None)?;
            }
            let conn = tokio::select! {
                biased;
                _ = mare_shared::cancel::cancel_or_pending(ro.token.as_ref()) => {
                    return Ok(MultiValue::from_vec(vec![Value::Table(pre_cancelled(&lua)?)]));
                }
                res = tgt.open_and_remember() => match res {
                    Ok(c) => c,
                    Err(e) => return exec_error_tuple(&lua, &e),
                },
            };
            let cwd = tgt.resolve_path_with(conn.info(), ro.cwd.as_deref().unwrap_or("."), None);
            let spill = open_spill(&lua, ro.spill.as_deref(), ro.spill_prefix.as_deref(), None)?
                .map(|f| crate::projection::SpillWriter::new(&lua, f));
            let (tx, mut rx) = mpsc::unbounded_channel();
            let spec = ProcessSpec { argv: ro.argv, cwd, env: ro.env };
            let process = tokio::select! {
                biased;
                _ = mare_shared::cancel::cancel_or_pending(ro.token.as_ref()) => {
                    if let Some(mut s) = spill {
                        s.finish().await;
                    }
                    return Ok(MultiValue::from_vec(vec![Value::Table(pre_cancelled(&lua)?)]));
                }
                res = conn.start(spec, move |ev| {
                    let _ = tx.send(ev);
                }) => match res {
                    Ok(p) => p,
                    Err(e) => {
                        if let Some(mut s) = spill {
                            s.finish().await;
                        }
                        return exec_error_tuple(&lua, &e);
                    }
                },
            };

            let mut bufs = StreamBufs::new(ro.max_output, spill, ro.merge_stderr);
            let deadline = ro.timeout.map(|d| tokio::time::Instant::now() + d);
            let mut exit_code: Option<Option<i32>> = None;
            let mut exit_signal: Option<i32> = None;
            let mut drain_until: Option<tokio::time::Instant> = None;
            let mut background_left = false;
            let mut timed_out = false;
            let mut cancelled = false;
            let mut stop_unconfirmed = false;
            let mut lost: Option<ExecError> = None;

            loop {
                tokio::select! {
                    biased;
                    _ = mare_shared::cancel::cancel_or_pending(ro.token.as_ref()) => {
                        cancelled = true;
                        break;
                    }
                    _ = sleep_until(deadline), if exit_code.is_none() => {
                        timed_out = true;
                        break;
                    }
                    _ = sleep_until(drain_until), if drain_until.is_some() => {
                        background_left = true;
                        break;
                    }
                    ev = rx.recv() => match ev {
                        Some(ProcessEvent::Output { stream, data }) => {
                            bufs.push_chunk(&lua, &ectx, ro.on_output.as_ref(), stream, &data).await?;
                        }
                        Some(ProcessEvent::Exited { code, signal }) => {
                            exit_code = Some(code);
                            exit_signal = signal;
                            drain_until = Some(tokio::time::Instant::now() + POST_EXIT_DRAIN);
                        }
                        Some(ProcessEvent::Closed) | None => break,
                        Some(ProcessEvent::Lost(e)) => {
                            lost = Some(e);
                            break;
                        }
                    },
                }
            }

            if timed_out || cancelled {
                let st = stop_remote(
                    &process,
                    &mut rx,
                    &lua,
                    &ectx,
                    ro.on_output.as_ref(),
                    &mut bufs,
                    (ro.grace, cancelled),
                )
                .await?;
                if st.exit_code.is_some() {
                    exit_code = st.exit_code;
                    exit_signal = st.exit_signal;
                }
                stop_unconfirmed = !st.closed && st.lost.is_none();
                if st.lost.is_some() {
                    lost = st.lost;
                }
            }

            if let Some(err) = lost {
                if let Some(s) = bufs.spill.as_mut() {
                    s.finish().await;
                }
                return exec_error_tuple(&lua, &err);
            }

            bufs.finish_decoders(&lua, &ectx, ro.on_output.as_ref()).await?;
            if let Some(s) = bufs.spill.as_mut() {
                s.finish().await;
            }
            let info = ExitInfo {
                code: exit_code.flatten(),
                signal: exit_signal,
                timed_out,
                cancelled,
                stop_unconfirmed,
                background_left,
            };
            Ok(MultiValue::from_vec(vec![Value::Table(build_result(&lua, bufs, info)?)]))
        }
    })
}
