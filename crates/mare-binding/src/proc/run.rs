//! `mare.proc.run`: run a process to completion with streaming output, spill file, timeout,
//! cancellation, and sandbox diagnostics.

use std::process::ExitStatus;
use std::time::Duration;

use mlua::{Function, Lua, Table};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdout};
use tokio_util::sync::CancellationToken;

use super::super::headtail::HeadTail;
use super::super::ossandbox::Prepared;
use super::super::outdecode::StreamDecoder;
use super::super::platform::Signal;
use super::super::task::opt_token;
use super::build::{PROTECTION_CLEANUP_GRACE, SpawnOpts, build, parse_opts, spawn_monitored};
use super::{INTERRUPT_WAIT, STOP_GRACE, attach_monitor, open_spill, status_table};
use mare_shared::lua::{reg, rt_err};

struct RunOpts {
    spawn: SpawnOpts,
    input: Option<mlua::LuaString>,
    timeout: Option<Duration>,
    grace: Duration,
    on_output: Option<Function>,
    max_output: usize,
    spill: Option<String>,
    spill_prefix: Option<String>,
    merge_stderr: bool,
    token: Option<CancellationToken>,
}

struct StreamState {
    out: ChildStdout,
    err: ChildStderr,
    ob: HeadTail,
    eb: HeadTail,
    obuf: Vec<u8>,
    ebuf: Vec<u8>,
    o_done: bool,
    e_done: bool,
    od: StreamDecoder,
    ed: StreamDecoder,
    spill: Option<crate::projection::SpillWriter>,
    merge: bool,
}

struct RunOutcome {
    exited: Option<ExitStatus>,
    timed_out: bool,
    cancelled: bool,
    background_left: bool,
}

struct ResultMeta<'a> {
    sandbox: Option<&'a Prepared>,
    timed_out: bool,
    cancelled: bool,
    stop_unconfirmed: bool,
    background_left: bool,
}

fn parse_run_opts(opts: &Table) -> mlua::Result<RunOpts> {
    let o = parse_opts(opts)?;
    let input: Option<mlua::LuaString> = opts.get("input")?;
    let timeout = opts.get::<Option<f64>>("timeout_ms")?.map(|ms| Duration::from_millis(ms as u64));
    // stop: SIGTERM, then SIGKILL after `kill_grace_ms`
    let grace = opts
        .get::<Option<f64>>("kill_grace_ms")?
        .map(|ms| Duration::from_millis(ms.max(0.0) as u64))
        .unwrap_or(STOP_GRACE);
    let on_output: Option<Function> = opts.get("on_output")?;
    let max_output = opts.get::<Option<usize>>("max_output")?.unwrap_or(4 * 1024 * 1024);
    let token = opt_token(&Some(opts.clone()));
    let spill = opts.get::<Option<String>>("spill")?;
    let spill_prefix = opts.get::<Option<String>>("spill_prefix")?;
    let merge_stderr = opts.get::<Option<String>>("stderr")?.as_deref() == Some("merge");
    let spawn = SpawnOpts { stdin: input.is_some(), ..o };
    Ok(RunOpts { spawn, input, timeout, grace, on_output, max_output, spill, spill_prefix, merge_stderr, token })
}

async fn emit_stdout_chunk(
    lua: &Lua,
    ectx: &Option<Table>,
    ob: &mut HeadTail,
    spill: &mut Option<crate::projection::SpillWriter>,
    on_output: Option<&Function>,
    text: &str,
) -> mlua::Result<()> {
    ob.push(text.as_bytes());
    if let Some(s) = spill.as_mut() {
        s.write(text.as_bytes()).await;
    }
    if let Some(f) = on_output {
        let _ = mare_shared::exec_ctx::call_in::<()>(lua, ectx.clone(), f.clone(), lua.create_string(text)?).await;
    }
    Ok(())
}

async fn stream_output_loop(
    lua: &Lua,
    ectx: &Option<Table>,
    child: &mut Child,
    st: &mut StreamState,
    on_output: Option<&Function>,
    deadline: Option<tokio::time::Instant>,
    cancel: Option<&CancellationToken>,
) -> mlua::Result<RunOutcome> {
    let mut timed_out = false;
    let mut cancelled = false;
    // the shell itself may exit while a background child keeps the pipes open: don't
    // wait for EOF — after a short grace, stop reading and say so
    let mut exited: Option<ExitStatus> = None;
    let mut drain_until: Option<tokio::time::Instant> = None;
    let mut background_left = false;
    let mut prefer_err = false;
    while !(st.o_done && st.e_done) {
        enum PipeRead {
            Out(std::io::Result<usize>),
            Err(std::io::Result<usize>),
        }
        let read_pipes = async {
            if prefer_err {
                tokio::select! {
                    biased;
                    r = st.err.read(&mut st.ebuf), if !st.e_done => PipeRead::Err(r),
                    r = st.out.read(&mut st.obuf), if !st.o_done => PipeRead::Out(r),
                }
            } else {
                tokio::select! {
                    biased;
                    r = st.out.read(&mut st.obuf), if !st.o_done => PipeRead::Out(r),
                    r = st.err.read(&mut st.ebuf), if !st.e_done => PipeRead::Err(r),
                }
            }
        };
        tokio::select! {
            biased;
            _ = mare_shared::cancel::cancel_or_pending(cancel) => {
                cancelled = true;
                break;
            }
            _ = sleep_until(deadline), if exited.is_none() => {
                // After a stalled event loop the deadline can be seen before an exit that has already
                // happened: that command finished, so keep its status and drain its output.
                exited = child.try_wait().ok().flatten();
                if exited.is_none() {
                    timed_out = true;
                    break;
                }
                drain_until = Some(tokio::time::Instant::now() + Duration::from_millis(250));
            }
            s = child.wait(), if exited.is_none() => {
                exited = s.ok();
                drain_until = Some(tokio::time::Instant::now() + Duration::from_millis(250));
            }
            _ = async { tokio::time::sleep_until(drain_until.unwrap()).await }, if drain_until.is_some() => {
                background_left = !(st.o_done && st.e_done);
                break;
            }
            pipe = read_pipes => {
                prefer_err = !prefer_err;
                match pipe {
                    PipeRead::Out(r) => {
                        let n = r.unwrap_or(0);
                        let text = if n == 0 { st.o_done = true; st.od.finish() } else { st.od.push(&st.obuf[..n]) };
                        if text.is_empty() { continue; }
                        emit_stdout_chunk(lua, ectx, &mut st.ob, &mut st.spill, on_output, &text).await?;
                    }
                    PipeRead::Err(r) => {
                        let n = r.unwrap_or(0);
                        let text = if n == 0 { st.e_done = true; st.ed.finish() } else { st.ed.push(&st.ebuf[..n]) };
                        if text.is_empty() { continue; }
                        if st.merge {
                            emit_stdout_chunk(lua, ectx, &mut st.ob, &mut st.spill, on_output, &text).await?;
                        } else {
                            st.eb.push(text.as_bytes());
                        }
                    }
                }
            }
        }
    }
    // Both streams may close while the process keeps running (e.g. `exec >&-`): the wait
    // for exit must still honour the deadline and the cancellation token.
    if !(timed_out || cancelled) && exited.is_none() {
        tokio::select! {
            biased;
            _ = mare_shared::cancel::cancel_or_pending(cancel) => cancelled = true,
            s = child.wait() => exited = s.ok(),
            _ = sleep_until(deadline) => timed_out = true,
        }
    }
    Ok(RunOutcome { exited, timed_out, cancelled, background_left })
}

async fn stop_or_wait_child(
    child: &mut Child,
    tree_id: Option<&super::super::trees::TreeIdentity>,
    grace: Duration,
    outcome: &RunOutcome,
) -> mlua::Result<(Option<ExitStatus>, bool)> {
    let mut stop_unconfirmed = false;
    // registered while it lasts: a second Ctrl+C SIGKILLs the tree at once
    let _stopping =
        (outcome.timed_out || outcome.cancelled).then(|| super::super::stopping::Guard::new(tree_id.cloned()));
    let st = if outcome.timed_out || outcome.cancelled {
        // an interrupt is an interrupt first (deliver SIGINT before the hard stop):
        // send SIGINT to the group and wait a moment for it to exit
        let mut early = None;
        if outcome.cancelled {
            super::super::trees::signal_tree_identity(tree_id, Signal::Int);
            early = tokio::time::timeout(INTERRUPT_WAIT, child.wait()).await.ok().and_then(|r| r.ok());
        }
        if early.is_some() && !super::super::trees::tree_alive_identity(tree_id) {
            early
        } else {
            let (st, confirmed) = super::stop_tree(child, tree_id, grace).await;
            stop_unconfirmed = !confirmed;
            st
        }
    } else if let Some(s) = outcome.exited {
        Some(s)
    } else {
        Some(child.wait().await.map_err(rt_err)?)
    };
    Ok((st, stop_unconfirmed))
}

async fn drain_after_stop(st: &mut StreamState) {
    // what the command wrote while it was being stopped (an INT handler's last words)
    // is still in the pipes: drain it, bounded
    let until = tokio::time::Instant::now() + Duration::from_millis(300);
    while !(st.o_done && st.e_done) {
        tokio::select! {
            r = st.out.read(&mut st.obuf), if !st.o_done => {
                let n = r.unwrap_or(0);
                let text = if n == 0 { st.o_done = true; st.od.finish() } else { st.od.push(&st.obuf[..n]) };
                st.ob.push(text.as_bytes());
                if let Some(s) = st.spill.as_mut() {
                    s.write(text.as_bytes()).await;
                }
            }
            r = st.err.read(&mut st.ebuf), if !st.e_done => {
                let n = r.unwrap_or(0);
                let text = if n == 0 { st.e_done = true; st.ed.finish() } else { st.ed.push(&st.ebuf[..n]) };
                if st.merge {
                    st.ob.push(text.as_bytes());
                    if let Some(s) = st.spill.as_mut() {
                        s.write(text.as_bytes()).await;
                    }
                } else {
                    st.eb.push(text.as_bytes());
                }
            }
            _ = tokio::time::sleep_until(until) => break,
        }
    }
}

fn build_run_result(
    lua: &Lua,
    st: Option<ExitStatus>,
    ob: HeadTail,
    eb: HeadTail,
    meta: ResultMeta<'_>,
) -> mlua::Result<Table> {
    // not reaped: report honestly instead of blocking forever on wait()
    let Some(st) = st else {
        let t = lua.create_table()?;
        t.set("code", mlua::Value::Nil)?;
        t.set("stdout", lua.create_string(ob.finish())?)?;
        t.set("stderr", lua.create_string(eb.finish())?)?;
        t.set("timed_out", meta.timed_out)?;
        t.set("cancelled", meta.cancelled)?;
        t.set("stop_unconfirmed", true)?;
        return Ok(t);
    };
    let dropped = ob.omitted() + eb.omitted();
    let (ob, eb) = (ob.finish(), eb.finish());
    let t = status_table(lua, st)?;
    t.set("stdout", lua.create_string(&ob)?)?;
    t.set("stderr", lua.create_string(&eb)?)?;
    t.set("timed_out", meta.timed_out)?;
    t.set("cancelled", meta.cancelled)?;
    if meta.stop_unconfirmed {
        t.set("stop_unconfirmed", true)?;
    }
    t.set("dropped", dropped)?;
    if meta.background_left {
        t.set("background_left", true)?;
    }
    if let Some(sb) = meta.sandbox {
        attach_sandbox_diagnostics(lua, &t, sb, st, &ob, &eb)?;
    }
    Ok(t)
}

fn attach_sandbox_diagnostics(
    lua: &Lua,
    t: &Table,
    sb: &Prepared,
    st: ExitStatus,
    ob: &[u8],
    eb: &[u8],
) -> mlua::Result<()> {
    t.set("sandbox", sb.report(lua)?)?;
    let stderr_text = String::from_utf8_lossy(eb);
    if let Some(detail) = sb.start_failure(st.code(), &stderr_text) {
        // the sandbox itself failed to start: not a denial of the command
        t.set("sandbox_failed", detail.clone())?;
        t.set("sandbox_marker", format!("[sandbox: failed to start ({}): {detail}]", sb.backend.name()))?;
    } else if !st.success() || sb.proxy.as_ref().is_some_and(|p| p.has_denied()) {
        let text = format!("{stderr_text}\n{}", String::from_utf8_lossy(ob));
        if let Some(d) = sb.classify(&text) {
            let dt = d.to_lua(lua)?;
            dt.set("marker", sb.policy.denial_marker(&d))?;
            t.set("sandbox_denied", d.kind)?;
            t.set("sandbox_marker", sb.policy.denial_marker(&d))?;
            t.set("denial", dt)?;
        }
    }
    Ok(())
}

fn pre_cancelled_run_result(lua: &Lua) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("code", mlua::Value::Nil)?;
    t.set("stdout", lua.create_string("")?)?;
    t.set("stderr", lua.create_string("")?)?;
    t.set("timed_out", false)?;
    t.set("cancelled", true)?;
    t.set("dropped", 0usize)?;
    Ok(t)
}

async fn execute_run(lua: Lua, opts: Table, cwd: String) -> mlua::Result<Table> {
    let ectx = mare_shared::exec_ctx::current(&lua);
    let ro = parse_run_opts(&opts)?;
    if ro.token.as_ref().is_some_and(CancellationToken::is_cancelled) {
        if let Some(path) = ro.spill.as_deref() {
            super::checked_spill_path(&lua, path, ro.spill_prefix.as_deref(), None)?;
        }
        return pre_cancelled_run_result(&lua);
    }
    let mut cmd = build(&lua, &ro.spawn, &cwd)?;
    let sandbox = ro.spawn.prepared.take();
    let spill = open_spill(&lua, ro.spill.as_deref(), ro.spill_prefix.as_deref(), sandbox.as_ref())?
        .map(|f| crate::projection::SpillWriter::new(&lua, f));
    let (mut child, monitor) = spawn_monitored(&mut cmd, sandbox.as_ref(), "spawn")?;
    let pid = child.id();
    // registered until the tree is gone: a run abandoned midway (its task aborted,
    // the runtime shutting down) ends the whole tree, not only the root
    let tree = super::super::trees::Tree::new(pid, Some(super::super::trees::Owner::of(&lua)));
    let monitor = attach_monitor(monitor, &mut child, tree.identity())?;
    if let (Some(inp), Some(mut w)) = (ro.input, child.stdin.take()) {
        let data = inp.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = w.write_all(&data).await;
        });
    }
    // head + tail are kept, the middle is dropped (first errors survive long output)
    // bytes → text per stream, characters split across reads kept whole; non-UTF-8
    // output decoded (Windows console code page / encoding detection) via output_decode
    let mut streams = StreamState {
        out: child.stdout.take().unwrap(),
        err: child.stderr.take().unwrap(),
        ob: HeadTail::new(ro.max_output),
        eb: HeadTail::new(ro.max_output),
        obuf: vec![0u8; 16384],
        ebuf: vec![0u8; 16384],
        o_done: false,
        e_done: false,
        od: StreamDecoder::new(),
        ed: StreamDecoder::new(),
        spill,
        merge: ro.merge_stderr,
    };
    let deadline = ro.timeout.map(|d| tokio::time::Instant::now() + d);
    let cancel = ro.token;
    let outcome =
        stream_output_loop(&lua, &ectx, &mut child, &mut streams, ro.on_output.as_ref(), deadline, cancel.as_ref())
            .await?;
    // hard stop: SIGTERM → grace → SIGKILL → bounded reap
    let tree_id = tree.identity().cloned();
    let (st, stop_unconfirmed) = stop_or_wait_child(&mut child, tree_id.as_ref(), ro.grace, &outcome).await?;
    if outcome.timed_out || outcome.cancelled {
        drain_after_stop(&mut streams).await;
    }
    if !outcome.background_left
        && let Some(s) = streams.spill.as_mut()
    {
        s.finish().await;
    }
    let spill_incomplete = streams.spill.as_ref().is_some_and(crate::projection::SpillWriter::had_error);
    let spill_unfinished = outcome.background_left && streams.spill.is_some();
    // Prefer completing ordinary cleanup before returning, but never tie a finished
    // command to procfs availability. On timeout the independent monitor still owns
    // the lease and will remove the target only after it can verify the group is gone.
    if !stop_unconfirmed && let Some(monitor) = monitor {
        let _ = tokio::time::timeout(PROTECTION_CLEANUP_GRACE, monitor.finished()).await;
    }
    // what the command left running in the background still ends with the host
    let meta = ResultMeta {
        sandbox: sandbox.as_ref(),
        timed_out: outcome.timed_out,
        cancelled: outcome.cancelled,
        stop_unconfirmed,
        background_left: outcome.background_left,
    };
    let result = build_run_result(&lua, st, streams.ob, streams.eb, meta)?;
    result.set("spill_incomplete", spill_incomplete)?;
    result.set("spill_unfinished", spill_unfinished)?;
    if outcome.background_left {
        let bg_job = super::super::job::from_lingering(
            pid,
            tree,
            st,
            (!streams.o_done).then_some(streams.out),
            (!streams.e_done).then_some(streams.err),
            streams.od,
            streams.ed,
            streams.spill,
            sandbox,
        );
        result.set("background_job", bg_job)?;
    } else {
        tree.linger();
    }
    Ok(result)
}

pub(super) fn register_run(lua: &Lua, t: &Table, cwd: String) -> mlua::Result<()> {
    // run{cmd, args, cwd, env, input, timeout_ms, kill_grace_ms, cancel, on_output=fn(chunk), max_output}
    //   -> {code, signal, stdout, stderr, timed_out, cancelled, stop_unconfirmed?, dropped}
    reg::set_async_fn(lua, t, "mare.proc", "run", move |lua, opts: Table| {
        let cwd = cwd.clone();
        async move { execute_run(lua, opts, cwd).await }
    })
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::fd::{AsRawFd, RawFd};

    use super::*;

    /// Wait via `poll(2)` until `fd` has buffered bytes ready to read (without consuming them).
    fn wait_pipe_readable(fd: RawFd) {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` points to a single valid `pollfd` for the live child pipe fd.
        let rc = unsafe { libc::poll(&mut pfd, 1, 2000) };
        assert!(rc > 0 && (pfd.revents & libc::POLLIN) != 0, "pipe did not become readable (rc={rc})");
    }

    #[tokio::test]
    async fn stream_output_loop_prefers_cancel_when_deadline_is_already_elapsed() {
        let lua = Lua::new();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let mut st = StreamState {
            out,
            err,
            ob: HeadTail::new(4096),
            eb: HeadTail::new(4096),
            obuf: vec![0u8; 256],
            ebuf: vec![0u8; 256],
            o_done: false,
            e_done: false,
            od: StreamDecoder::new(),
            ed: StreamDecoder::new(),
            spill: None,
            merge: true,
        };
        let past = Some(tokio::time::Instant::now() - Duration::from_secs(1));
        let tok = CancellationToken::new();
        tok.cancel();
        for i in 0..30 {
            let outcome = stream_output_loop(&lua, &None, &mut child, &mut st, None, past, Some(&tok)).await.unwrap();
            assert!(
                outcome.cancelled && !outcome.timed_out,
                "iteration {i}: expected cancelled=true, timed_out=false; got cancelled={}, timed_out={}",
                outcome.cancelled,
                outcome.timed_out
            );
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn stream_output_loop_honours_deadline_and_stderr_under_sustained_stdout() {
        let lua = Lua::new();

        // Part 1: an already-elapsed deadline must take priority over a ready stdout pipe.
        let mut cmd0 = tokio::process::Command::new("sh");
        cmd0.args(["-c", "printf 'should-not-starve-deadline\\n'; sleep 30"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child0 = cmd0.spawn().unwrap();
        let out0 = child0.stdout.take().unwrap();
        let err0 = child0.stderr.take().unwrap();
        let mut st0 = StreamState {
            out: out0,
            err: err0,
            ob: HeadTail::new(4096),
            eb: HeadTail::new(4096),
            obuf: vec![0u8; 64],
            ebuf: vec![0u8; 64],
            o_done: false,
            e_done: false,
            od: StreamDecoder::new(),
            ed: StreamDecoder::new(),
            spill: None,
            merge: false,
        };
        wait_pipe_readable(st0.out.as_raw_fd());
        let past = Some(tokio::time::Instant::now() - Duration::from_secs(1));
        let outcome0 = stream_output_loop(&lua, &None, &mut child0, &mut st0, None, past, None).await.unwrap();
        let _ = child0.kill().await;
        let _ = child0.wait().await;
        assert!(
            outcome0.timed_out && !outcome0.cancelled,
            "expected timed_out=true, got timed_out={}, cancelled={}",
            outcome0.timed_out,
            outcome0.cancelled
        );
        assert!(st0.ob.finish().is_empty(), "ready stdout pipe must not win over an already-elapsed deadline");

        // Part 2: sustained stdout must not starve deadline or concurrent stderr reads.
        let mut cmd2 = tokio::process::Command::new("sh");
        cmd2.args(["-c", "yes ERR-LINE >&2 & p=$!; trap 'kill $p 2>/dev/null' EXIT; yes OUT-FLOOD-LINE"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child2 = cmd2.spawn().unwrap();
        let out2 = child2.stdout.take().unwrap();
        let err2 = child2.stderr.take().unwrap();
        let mut st2 = StreamState {
            out: out2,
            err: err2,
            ob: HeadTail::new(4096),
            eb: HeadTail::new(4096),
            obuf: vec![0u8; 64],
            ebuf: vec![0u8; 64],
            o_done: false,
            e_done: false,
            od: StreamDecoder::new(),
            ed: StreamDecoder::new(),
            spill: None,
            merge: false,
        };
        wait_pipe_readable(st2.out.as_raw_fd());
        wait_pipe_readable(st2.err.as_raw_fd());
        let deadline2 = Some(tokio::time::Instant::now() + Duration::from_millis(120));
        let outcome2 = tokio::time::timeout(
            Duration::from_secs(2),
            stream_output_loop(&lua, &None, &mut child2, &mut st2, None, deadline2, None),
        )
        .await
        .expect("deadline was starved by sustained dual-pipe flood")
        .unwrap();
        let _ = child2.kill().await;
        let _ = child2.wait().await;
        assert!(
            outcome2.timed_out && !outcome2.cancelled,
            "expected timed_out=true, got timed_out={}, cancelled={}",
            outcome2.timed_out,
            outcome2.cancelled
        );
        assert!(!st2.ob.finish().is_empty(), "stdout should have been read");
        assert!(!st2.eb.finish().is_empty(), "stderr was starved by sustained stdout");
    }

    /// A stalled event loop sees the exit and the elapsed deadline together: the command finished.
    #[tokio::test]
    async fn stream_output_loop_keeps_an_exit_when_deadline_is_already_elapsed() {
        let lua = Lua::new();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "printf finished"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let mut st = StreamState {
            out: child.stdout.take().unwrap(),
            err: child.stderr.take().unwrap(),
            ob: HeadTail::new(4096),
            eb: HeadTail::new(4096),
            obuf: vec![0u8; 256],
            ebuf: vec![0u8; 256],
            o_done: false,
            e_done: false,
            od: StreamDecoder::new(),
            ed: StreamDecoder::new(),
            spill: None,
            merge: false,
        };
        // Block this thread until the child has exited, and leave it unreaped (`WNOWAIT`).
        let pid = child.id().unwrap();
        // SAFETY: `info` is a valid, writable `siginfo_t`; `pid` is this process's unreaped child.
        let rc = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT)
        };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        let past = Some(tokio::time::Instant::now() - Duration::from_secs(1));
        let outcome = stream_output_loop(&lua, &None, &mut child, &mut st, None, past, None).await.unwrap();
        assert!(!outcome.timed_out && !outcome.background_left);
        assert!(outcome.exited.is_some_and(|status| status.success()));
        assert_eq!(st.ob.finish(), b"finished");
    }

    #[tokio::test]
    async fn execute_run_precancelled_skips_spawn_and_preserves_existing_spill_file() {
        let dir = tempfile::tempdir().unwrap();
        let spill_path = dir.path().join("existing.log");
        let marker_path = dir.path().join("spawned.marker");
        std::fs::write(&spill_path, b"keep-existing-spill").unwrap();

        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        crate::exec_ctx::install(&lua, &mare).unwrap();
        crate::task::install(&lua, &mare).unwrap();
        super::super::install(&lua, &mare, dir.path().to_string_lossy().into_owned()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.globals().set("SPILL_PATH", spill_path.to_string_lossy().into_owned()).unwrap();
        lua.globals().set("MARKER_PATH", marker_path.to_string_lossy().into_owned()).unwrap();

        let (cancelled, timed_out, code_nil, stdout, stderr, dropped, unconfirmed_nil): (
            bool,
            bool,
            bool,
            String,
            String,
            i64,
            bool,
        ) = lua
            .load(
                r#"
                local tok = mare.task.token()
                tok:cancel()
                local r = mare.proc.run({
                    cmd = "sh",
                    args = { "-c", "touch '" .. MARKER_PATH .. "'" },
                    spill = SPILL_PATH,
                    cancel = tok,
                    timeout_ms = 50,
                })
                return r.cancelled, r.timed_out, r.code == nil, r.stdout, r.stderr, r.dropped, r.stop_unconfirmed == nil
                "#,
            )
            .eval_async()
            .await
            .unwrap();

        assert!(
            cancelled
                && !timed_out
                && code_nil
                && stdout.is_empty()
                && stderr.is_empty()
                && dropped == 0
                && unconfirmed_nil
        );
        assert!(!marker_path.exists(), "pre-cancelled proc.run must not spawn child process");
        assert_eq!(
            std::fs::read(&spill_path).unwrap(),
            b"keep-existing-spill",
            "pre-cancelled proc.run must not truncate spill file"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn execute_run_propagates_spill_incomplete_on_io_error() {
        if !std::path::Path::new("/dev/full").exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ok_spill = dir.path().join("ok.log");

        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        crate::exec_ctx::install(&lua, &mare).unwrap();
        crate::task::install(&lua, &mare).unwrap();
        super::super::install(&lua, &mare, dir.path().to_string_lossy().into_owned()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.globals().set("OK_SPILL", ok_spill.to_string_lossy().into_owned()).unwrap();

        let (ok_incomplete, ok_unfinished, full_incomplete, full_unfinished): (bool, bool, bool, bool) = lua
            .load(
                r#"
                local r_ok = mare.proc.run({
                    cmd = "sh",
                    args = { "-c", "echo fine" },
                    spill = OK_SPILL,
                    timeout_ms = 2000,
                })
                local r_full = mare.proc.run({
                    cmd = "sh",
                    args = { "-c", "echo fail-enospc" },
                    spill = "/dev/full",
                    timeout_ms = 2000,
                })
                return r_ok.spill_incomplete, r_ok.spill_unfinished, r_full.spill_incomplete, r_full.spill_unfinished
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert!(!ok_incomplete, "successful spill must report spill_incomplete=false");
        assert!(!ok_unfinished, "finished spill must report spill_unfinished=false");
        assert!(full_incomplete, "ENOSPC spill write must report spill_incomplete=true");
        assert!(!full_unfinished, "finished ENOSPC spill must report spill_unfinished=false");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_run_marks_spill_unfinished_on_background_left_with_spill() {
        let dir = tempfile::tempdir().unwrap();
        let spill_path = dir.path().join("bg-left.log");

        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        crate::exec_ctx::install(&lua, &mare).unwrap();
        crate::task::install(&lua, &mare).unwrap();
        super::super::install(&lua, &mare, dir.path().to_string_lossy().into_owned()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.globals().set("BG_SPILL", spill_path.to_string_lossy().into_owned()).unwrap();

        let (bg_with_spill, unfinished_with_spill, incomplete_with_spill, bg_no_spill, unfinished_no_spill, incomplete_no_spill): (
            bool,
            bool,
            bool,
            bool,
            bool,
            bool,
        ) = lua
            .load(
                r#"
                local r1 = mare.proc.run({
                    cmd = "sh",
                    args = { "-c", "sleep 30 & echo bg-with-spill" },
                    spill = BG_SPILL,
                    timeout_ms = 2000,
                })
                if r1.background_job then
                    r1.background_job:stop()
                end
                local r2 = mare.proc.run({
                    cmd = "sh",
                    args = { "-c", "sleep 30 & echo bg-no-spill" },
                    timeout_ms = 2000,
                })
                if r2.background_job then
                    r2.background_job:stop()
                end
                return r1.background_left == true, r1.spill_unfinished, r1.spill_incomplete, r2.background_left == true, r2.spill_unfinished, r2.spill_incomplete
                "#,
            )
            .eval_async()
            .await
            .unwrap();

        assert!(bg_with_spill, "expected background_left=true with spill");
        assert!(unfinished_with_spill, "background_left with unfinished spill must report spill_unfinished=true");
        assert!(!incomplete_with_spill, "background_left without write error must report spill_incomplete=false");
        assert!(bg_no_spill, "expected background_left=true without spill");
        assert!(!unfinished_no_spill, "background_left without spill must report spill_unfinished=false");
        assert!(!incomplete_no_spill, "background_left without spill must report spill_incomplete=false");
    }
}
