//! `mare.proc.start`: long-running processes whose output lands in a bounded ring buffer in Rust
//! (SPEC §5.7, after dsh `jobs`). Output never streams into Lua chunk by chunk: Lua reads it with
//! a consuming cursor (`read`, for the model) or by absolute offset (`read_at` / `tail`, for the UI).
//! Every chunk records its absolute byte offset; bytes pushed out of the ring are reported as
//! `dropped` by the next read that wanted them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use mlua::{Lua, Table, UserData, UserDataMethods};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::platform::{self, ProcessBackend, Signal};
use super::proc::{build, kill_group, parse_opts, signal_num};
use super::task::opt_token;
use mare_shared::lua::rt_err;

const DEFAULT_CAP: usize = 1024 * 1024;
const DEFAULT_READ: usize = 50 * 1024;
/// Small writes are merged into the previous chunk of the same stream up to this size.
const MERGE: usize = 8 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Out,
    Err,
}

struct Chunk {
    stream: Stream,
    /// absolute offset of `data[0]` in the job's combined output
    off: u64,
    data: Vec<u8>,
}

/// Bounded output of a job: the first half of the cap is a frozen head (the beginning of the
/// output is kept — first errors survive), the rest is a ring holding the newest bytes; the middle
/// is dropped (Codex `head_tail_buffer.rs`). Every chunk keeps its absolute offset.
struct Ring {
    head: Vec<Chunk>,
    head_cap: usize,
    head_size: usize,
    chunks: VecDeque<Chunk>,
    cap: usize,
    size: usize,
    /// total bytes ever written (= offset one past the last byte)
    total: u64,
}

fn push_merged(chunks: &mut VecDeque<Chunk>, stream: Stream, off: u64, data: &[u8]) {
    match chunks.back_mut() {
        Some(last) if last.stream == stream && last.data.len() + data.len() <= MERGE => {
            last.data.extend_from_slice(data)
        }
        _ => chunks.push_back(Chunk { stream, off, data: data.to_vec() }),
    }
}

impl Ring {
    fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        let head_cap = cap / 2;
        Self {
            head: Vec::new(),
            head_cap,
            head_size: 0,
            chunks: VecDeque::new(),
            cap: cap - head_cap,
            size: 0,
            total: 0,
        }
    }

    fn push(&mut self, stream: Stream, mut data: &[u8]) {
        let room = self.head_cap - self.head_size;
        if room > 0 {
            let n = room.min(data.len());
            match self.head.last_mut() {
                Some(last) if last.stream == stream => last.data.extend_from_slice(&data[..n]),
                _ => self.head.push(Chunk { stream, off: self.total, data: data[..n].to_vec() }),
            }
            self.head_size += n;
            self.total += n as u64;
            data = &data[n..];
            if data.is_empty() {
                return;
            }
        }
        push_merged(&mut self.chunks, stream, self.total, data);
        self.total += data.len() as u64;
        self.size += data.len();
        while self.size > self.cap {
            let over = self.size - self.cap;
            let front = self.chunks.front_mut().expect("size > 0");
            if front.data.len() <= over {
                self.size -= front.data.len();
                self.chunks.pop_front();
            } else {
                front.data.drain(..over);
                front.off += over as u64;
                self.size -= over;
            }
        }
    }

    /// Bytes from `offset`, at most `max`, optionally one stream only.
    /// -> (bytes, next offset, bytes lost). Bytes lost before the first returned byte are only
    /// counted; a gap crossed after some data (head → tail) is also marked inline.
    fn read(&self, offset: u64, max: usize, only: Option<Stream>) -> (Vec<u8>, u64, u64) {
        let mut out = Vec::new();
        let mut from = offset;
        let mut dropped = 0u64;
        for c in self.head.iter().chain(self.chunks.iter()) {
            let end = c.off + c.data.len() as u64;
            if end <= from {
                continue;
            }
            if out.len() >= max {
                break;
            }
            if c.off > from {
                let gap = c.off - from;
                dropped += gap;
                if !out.is_empty() {
                    out.extend_from_slice(super::headtail::marker(gap as usize).as_bytes());
                }
                from = c.off;
            }
            let skip = (from - c.off) as usize;
            let take = (c.data.len() - skip).min(max.saturating_sub(out.len()));
            if only.is_none_or(|s| s == c.stream) {
                out.extend_from_slice(&c.data[skip..skip + take]);
            }
            from = c.off + (skip + take) as u64;
        }
        (out, from, dropped)
    }
}

#[derive(Clone, Default)]
struct Exit {
    code: Option<i32>,
    signal: Option<i32>,
}

struct State {
    ring: Ring,
    cursor: u64,
    exit: Option<Exit>,
    ended: Option<Instant>,
    /// a hard stop couldn't confirm the tree ended (SPEC §3.6 part five): never reuse
    stop_unconfirmed: bool,
}

enum Input {
    Pipe(AsyncMutex<Option<ChildStdin>>),
    Pty(Arc<super::pty::Pty>),
}

pub struct Job {
    pid: Option<u32>,
    started: Instant,
    state: Arc<Mutex<State>>,
    exited: watch::Receiver<bool>,
    input: Input,
    /// sandbox + network proxy: must live as long as the job (the proxy is the only reachable
    /// endpoint for filtered network; dropping it fails closed and loses denial records)
    sandbox: Option<super::ossandbox::Prepared>,
}

impl Drop for Job {
    fn drop(&mut self) {
        // a job nobody holds any more can't be read or stopped: end it
        if self.state.lock().unwrap().exit.is_none() {
            if let Input::Pty(pty) = &self.input {
                let _ = pty.kill();
            }
            kill_group(self.pid, Signal::Kill);
        }
    }
}

fn stream_arg(s: Option<String>) -> Option<Stream> {
    match s.as_deref() {
        Some("stdout") => Some(Stream::Out),
        Some("stderr") => Some(Stream::Err),
        _ => None,
    }
}

impl Job {
    fn sandbox_prepared(&self) -> Option<&super::ossandbox::Prepared> {
        match &self.input {
            Input::Pipe(_) => self.sandbox.as_ref(),
            Input::Pty(pty) => pty.sandbox_prepared(),
        }
    }

    fn status(&self, lua: &Lua) -> mlua::Result<Table> {
        let st = self.state.lock().unwrap();
        let t = lua.create_table()?;
        if st.stop_unconfirmed {
            t.set("stop_unconfirmed", true)?;
        }
        match &st.exit {
            None => t.set("state", "running")?,
            Some(e) => {
                t.set("state", "exited")?;
                t.set("code", e.code)?;
                t.set("signal", e.signal)?;
                t.set("success", e.code == Some(0))?;
            }
        }
        let end = st.ended.unwrap_or_else(Instant::now);
        t.set("elapsed_ms", end.duration_since(self.started).as_millis() as u64)?;
        t.set("bytes", st.ring.total)?;
        t.set("unread", st.ring.total - st.cursor.min(st.ring.total))?;
        t.set("pid", self.pid)?;
        Ok(t)
    }
}

impl UserData for Job {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("pid", |_, this, ()| Ok(this.pid));
        m.add_method("status", |lua, this, ()| this.status(lua));
        // sandbox() -> what was actually enforced; sandbox_denied(output?) -> real refusals only
        m.add_method("sandbox", |lua, this, ()| this.sandbox_prepared().map(|p| p.report(lua)).transpose());
        m.add_method("sandbox_denied", |lua, this, output: Option<String>| {
            let Some(p) = this.sandbox_prepared() else { return Ok(None) };
            p.classify(output.as_deref().unwrap_or("")).map(|d| d.to_lua(lua)).transpose()
        });
        // read{max_bytes?, stream?} -> {text, dropped, offset, done}: everything after the cursor
        // (consumed); `done` once the process exited and all output was read
        m.add_method("read", |lua, this, o: Option<Table>| {
            let max =
                o.as_ref().and_then(|o| o.get::<Option<usize>>("max_bytes").ok().flatten()).unwrap_or(DEFAULT_READ);
            let only = stream_arg(o.as_ref().and_then(|o| o.get("stream").ok().flatten()));
            let mut st = this.state.lock().unwrap();
            let (data, next, dropped) = st.ring.read(st.cursor, max, only);
            let offset = st.cursor + dropped;
            st.cursor = next;
            let t = lua.create_table()?;
            t.set("text", lua.create_string(&data)?)?;
            t.set("dropped", dropped)?;
            t.set("offset", offset)?;
            t.set("done", st.exit.is_some() && st.cursor >= st.ring.total)?;
            Ok(t)
        });
        // read_at(offset, {max_bytes?, stream?}) -> {text, next, dropped}: does not move the cursor
        m.add_method("read_at", |lua, this, (offset, o): (u64, Option<Table>)| {
            let max =
                o.as_ref().and_then(|o| o.get::<Option<usize>>("max_bytes").ok().flatten()).unwrap_or(DEFAULT_READ);
            let only = stream_arg(o.as_ref().and_then(|o| o.get("stream").ok().flatten()));
            let st = this.state.lock().unwrap();
            let (data, next, dropped) = st.ring.read(offset, max, only);
            let t = lua.create_table()?;
            t.set("text", lua.create_string(&data)?)?;
            t.set("next", next)?;
            t.set("dropped", dropped)?;
            Ok(t)
        });
        // tail(n) -> last n bytes (live view)
        m.add_method("tail", |lua, this, n: Option<usize>| {
            let n = n.unwrap_or(4096);
            let st = this.state.lock().unwrap();
            let from = st.ring.total.saturating_sub(n as u64);
            let (data, _, _) = st.ring.read(from, n, None);
            lua.create_string(&data)
        });
        // wait{timeout_ms?, cancel?} -> status table + timed_out / cancelled
        m.add_async_method("wait", |lua, this, o: Option<Table>| async move {
            let timeout = o
                .as_ref()
                .and_then(|o| o.get::<Option<f64>>("timeout_ms").ok().flatten())
                .map(|ms| Duration::from_millis(ms.max(0.0) as u64));
            let token = opt_token(&o);
            let mut rx = this.exited.clone();
            let done = async {
                let _ = rx.wait_for(|v| *v).await;
            };
            let mut timed_out = false;
            let mut cancelled = false;
            tokio::select! {
                _ = done => {}
                _ = async {
                    match timeout {
                        Some(d) => tokio::time::sleep(d).await,
                        None => std::future::pending().await,
                    }
                } => timed_out = true,
                _ = async {
                    match &token {
                        Some(t) => t.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => cancelled = true,
            }
            let t = this.status(&lua)?;
            t.set("timed_out", timed_out)?;
            t.set("cancelled", cancelled)?;
            Ok(t)
        });
        // stop{grace_ms?, interrupt?} -> {stopped, stop_unconfirmed} — hard stop (SPEC §3.6 part
        // five): SIGTERM the group, wait grace_ms (default 3000) for the exit, SIGKILL / end the
        // job, then wait (bounded) for the reap and for the rest of the group. Unconfirmed →
        // stop_unconfirmed. `interrupt`: a user's interrupt (SPEC §6.8.1 row 4), SIGINT to the
        // group and a moment to stop first, like `run`'s cancellation.
        m.add_async_method("stop", |lua, this, opts: Option<Table>| async move {
            let grace = opts
                .as_ref()
                .and_then(|o| o.get::<Option<f64>>("grace_ms").ok().flatten())
                .map(|ms| Duration::from_millis(ms.max(0.0) as u64))
                .unwrap_or(super::proc::STOP_GRACE);
            let interrupt =
                opts.as_ref().and_then(|o| o.get::<Option<bool>>("interrupt").ok().flatten()).unwrap_or(false);
            let rx = this.exited.clone();
            let wait_exit = |d: Duration| {
                let mut rx = rx.clone();
                async move { tokio::time::timeout(d, rx.wait_for(|v| *v)).await.is_ok() }
            };
            // registered while it lasts: a second Ctrl+C SIGKILLs the tree at once (§6.8.1)
            let _stopping = super::stopping::Guard::new(this.pid);
            if interrupt {
                if let Input::Pty(pty) = &this.input {
                    let _ = pty.write(b"\x03");
                }
                kill_group(this.pid, Signal::Int);
                if wait_exit(super::proc::INTERRUPT_WAIT).await && !crate::platform::tree_alive(this.pid) {
                    let t = lua.create_table()?;
                    t.set("stopped", true)?;
                    t.set("stop_unconfirmed", false)?;
                    return Ok(t);
                }
            }
            kill_group(this.pid, Signal::Term);
            let mut exited = wait_exit(grace).await;
            if !exited || crate::platform::tree_alive(this.pid) {
                if let Input::Pty(pty) = &this.input {
                    let _ = pty.kill();
                }
                kill_group(this.pid, Signal::Kill);
            }
            if !exited {
                exited = wait_exit(super::proc::REAP_TIMEOUT).await;
            }
            let deadline = tokio::time::Instant::now() + super::proc::REAP_TIMEOUT;
            while crate::platform::tree_alive(this.pid) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let confirmed = exited && !crate::platform::tree_alive(this.pid);
            if !confirmed {
                this.state.lock().unwrap().stop_unconfirmed = true;
            }
            let t = lua.create_table()?;
            t.set("stopped", confirmed)?;
            t.set("stop_unconfirmed", !confirmed)?;
            Ok(t)
        });
        // kill(signal?) — the whole process group; status turns "exited" once it really stopped
        m.add_method("kill", |_, this, sig: Option<String>| {
            if let Input::Pty(pty) = &this.input
                && matches!(sig.as_deref(), Some("KILL"))
            {
                let _ = pty.kill();
            }
            kill_group(this.pid, signal_num(sig.as_deref().unwrap_or("TERM")));
            Ok(())
        });
        m.add_async_method("write", |_, this, (data, opts): (mlua::LuaString, Option<Table>)| async move {
            let close_stdin =
                opts.as_ref().and_then(|o| o.get::<Option<bool>>("close_stdin").ok().flatten()).unwrap_or(false);
            if this.state.lock().unwrap().exit.is_some() {
                return Err(rt_err("process has exited"));
            }
            match &this.input {
                Input::Pipe(stdin) => {
                    let mut g = stdin.lock().await;
                    let bytes = data.as_bytes();
                    if !bytes.is_empty() || !close_stdin {
                        let w = g.as_mut().ok_or_else(|| rt_err("stdin is closed"))?;
                        if !bytes.is_empty() {
                            w.write_all(&bytes).await.map_err(rt_err)?;
                            w.flush().await.map_err(rt_err)?;
                        }
                    }
                    if close_stdin {
                        g.take();
                    }
                    Ok(())
                }
                Input::Pty(pty) => {
                    if close_stdin {
                        return Err(rt_err("cannot close stdin on a PTY job"));
                    }
                    let bytes = data.as_bytes();
                    if !bytes.is_empty() {
                        pty.write(&bytes)?;
                    }
                    Ok(())
                }
            }
        });
        m.add_async_method("close_stdin", |_, this, ()| async move {
            match &this.input {
                Input::Pipe(stdin) => {
                    stdin.lock().await.take();
                    Ok(())
                }
                Input::Pty(_) => Err(rt_err("cannot close stdin on a PTY job")),
            }
        });
    }
}

/// start{cmd, args, cwd, env, clear_env, stdin, input, tty, cols, rows, sandbox, buffer_bytes, spill} -> Job
/// `spill`: a file that receives the complete output (both streams) while the ring keeps the tail.
/// `input`: written to stdin, which is then closed (e.g. the command for a shell that reads its
/// script from stdin, like the legacy WSL launcher).
fn start(lua: &Lua, opts: &Table, cwd: &str) -> mlua::Result<Job> {
    let mut o = parse_opts(opts)?;
    let input: Option<mlua::LuaString> = opts.get("input")?;
    if input.is_some() {
        o.stdin = true;
    }
    let tty = opts.get::<Option<bool>>("tty")?.unwrap_or(false);
    let cols = opts.get::<Option<u16>>("cols")?.unwrap_or(80);
    let rows = opts.get::<Option<u16>>("rows")?.unwrap_or(24);
    let cap = opts.get::<Option<usize>>("buffer_bytes")?.unwrap_or(DEFAULT_CAP);
    let spill: Option<String> = opts.get("spill")?;
    let spill_prefix: Option<String> = opts.get("spill_prefix")?;
    if tty {
        return start_pty(lua, &o, cwd, input, cap, spill.as_deref(), spill_prefix.as_deref(), cols, rows);
    }
    let mut cmd = build(lua, &o, cwd)?;
    let sandbox = o.prepared.take();
    let spill = open_spill(lua, spill.as_deref(), spill_prefix.as_deref(), sandbox.as_ref())?;
    let monitor = sandbox.as_ref().map(|sb| sb.start_monitor()).transpose()?.flatten();
    let mut child = match super::platform::spawn(&mut cmd) {
        Ok(child) => child,
        Err(e) => {
            if let Some(monitor) = &monitor {
                monitor.after_kill();
            }
            return Err(rt_err(format!("spawn: {e}")));
        }
    };
    let pid = child.id();
    // registered from the start: ends with the host, the runtime (this task) or mare
    let tree = super::trees::Tree::new(pid, Some(super::trees::Owner::of(lua)));
    let _ = super::proc::attach_monitor(monitor, &mut child)?;
    let state = Arc::new(Mutex::new(State {
        ring: Ring::new(cap),
        cursor: 0,
        exit: None,
        ended: None,
        stop_unconfirmed: false,
    }));
    let (tx, rx) = watch::channel(false);
    let mut stdin = child.stdin.take();
    // only with `input` is stdin written and closed; otherwise it stays open for job:write
    // (the tuple form took stdin unconditionally, closing it for every job)
    if let Some(inp) = input
        && let Some(mut w) = stdin.take()
    {
        let data = inp.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = w.write_all(&data).await;
            // dropping `w` closes stdin: the shell sees EOF after the script
        });
    }
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let st = state.clone();
    tokio::spawn(async move {
        // held until the tree is gone: dropped earlier, the task went with the runtime and the
        // tree goes with it (`kill_on_drop` alone would end only the root)
        let tree = tree;
        let mut spill = spill.map(tokio::fs::File::from_std);
        let (mut ob, mut eb) = (vec![0u8; 16384], vec![0u8; 16384]);
        let mut status = None;
        // after the process exits, children it left behind may keep the pipes open: drain what
        // is buffered for a moment, then call the job finished
        let mut grace: Option<tokio::time::Instant> = None;
        // decoded per stream (pi-rust output_decode, see proc.rs)
        let (mut od, mut ed) = (super::outdecode::StreamDecoder::new(), super::outdecode::StreamDecoder::new());
        loop {
            if out.is_none() && err.is_none() && status.is_some() {
                break;
            }
            tokio::select! {
                r = async { out.as_mut().unwrap().read(&mut ob).await }, if out.is_some() => {
                    let text = match r {
                        Ok(n) if n > 0 => od.push(&ob[..n]),
                        _ => {
                            out = None;
                            od.finish()
                        }
                    };
                    if !text.is_empty() {
                        st.lock().unwrap().ring.push(Stream::Out, text.as_bytes());
                        if let Some(f) = spill.as_mut() {
                            let _ = f.write_all(text.as_bytes()).await;
                        }
                    }
                },
                r = async { err.as_mut().unwrap().read(&mut eb).await }, if err.is_some() => {
                    let text = match r {
                        Ok(n) if n > 0 => ed.push(&eb[..n]),
                        _ => {
                            err = None;
                            ed.finish()
                        }
                    };
                    if !text.is_empty() {
                        st.lock().unwrap().ring.push(Stream::Err, text.as_bytes());
                        if let Some(f) = spill.as_mut() {
                            let _ = f.write_all(text.as_bytes()).await;
                        }
                    }
                },
                s = child.wait(), if status.is_none() => {
                    status = Some(s);
                    grace = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                }
                _ = async { tokio::time::sleep_until(grace.unwrap()).await }, if grace.is_some() => break,
            }
        }
        if let Some(f) = spill.as_mut() {
            let _ = f.flush().await;
        }
        let status = match status {
            Some(s) => s,
            None => child.wait().await,
        };
        let exit = match status {
            Ok(s) => {
                let signal = <platform::Process as ProcessBackend>::exit_signal(&s);
                Exit { code: s.code(), signal }
            }
            Err(_) => Exit::default(),
        };
        {
            let mut g = st.lock().unwrap();
            g.exit = Some(exit);
            g.ended = Some(Instant::now());
        }
        let _ = tx.send(true);
        // the leader is gone, but what it started in the background may still be running in its
        // group: keep the group registered (ended with the host / mare) until the tree is empty
        // (pi bash.ts keeps the detached group too)
        while crate::platform::tree_alive(tree.pid()) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        drop(tree);
    });
    Ok(Job { pid, started: Instant::now(), state, exited: rx, input: Input::Pipe(AsyncMutex::new(stdin)), sandbox })
}

/// Open (truncate) the spill file only after the command's own sandbox was prepared: a refused
/// sandbox must leave the named file untouched, and its deny_read covers the spill too.
fn open_spill(
    lua: &Lua,
    path: Option<&str>,
    prefix: Option<&str>,
    sandbox: Option<&super::ossandbox::Prepared>,
) -> mlua::Result<Option<std::fs::File>> {
    let Some(p) = path else { return Ok(None) };
    let p = super::proc::checked_spill_path(lua, p, prefix, sandbox.map(|sb| &sb.policy))?;
    if let Some(d) = p.parent() {
        mare_shared::private::create_dir_all(d).map_err(rt_err)?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).truncate(true);
    mare_shared::private::open(&mut o, &p).map_err(rt_err).map(Some)
}

#[allow(clippy::too_many_arguments)]
fn start_pty(
    lua: &Lua,
    o: &super::proc::SpawnOpts,
    default_cwd: &str,
    input: Option<mlua::LuaString>,
    cap: usize,
    spill: Option<&str>,
    spill_prefix: Option<&str>,
    cols: u16,
    rows: u16,
) -> mlua::Result<Job> {
    let cwd_str = o.cwd.clone().unwrap_or_else(|| default_cwd.to_string());
    let prepared = super::ossandbox::Prepared::new(lua, &o.sandbox, std::path::Path::new(&cwd_str))?;
    let spill = open_spill(lua, spill, spill_prefix, prepared.as_ref())?;
    let pty = Arc::new(super::pty::Pty::spawn_for_job(
        &o.cmd,
        &o.args,
        &cwd_str,
        &o.env,
        o.env_policy.clone(),
        o.clear_env,
        cols,
        rows,
        prepared,
        Some(super::trees::Owner::of(lua)),
    )?);
    if let Some(inp) = input {
        pty.write(&inp.as_bytes())?;
    }
    let pid = pty.pid();
    let state = Arc::new(Mutex::new(State {
        ring: Ring::new(cap),
        cursor: 0,
        exit: None,
        ended: None,
        stop_unconfirmed: false,
    }));
    let (tx, rx) = watch::channel(false);
    let st = state.clone();
    let pty_task = pty.clone();
    tokio::spawn(async move {
        let mut spill = spill.map(tokio::fs::File::from_std);
        let mut od = super::outdecode::StreamDecoder::new();
        while let Some(chunk) = pty_task.read_chunk().await {
            let text = od.push(&chunk);
            if !text.is_empty() {
                st.lock().unwrap().ring.push(Stream::Out, text.as_bytes());
                if let Some(f) = spill.as_mut() {
                    let _ = f.write_all(text.as_bytes()).await;
                }
            }
        }
        let tail = od.finish();
        if !tail.is_empty() {
            st.lock().unwrap().ring.push(Stream::Out, tail.as_bytes());
            if let Some(f) = spill.as_mut() {
                let _ = f.write_all(tail.as_bytes()).await;
            }
        }
        if let Some(f) = spill.as_mut() {
            let _ = f.flush().await;
        }
        let mut exit_code = pty_task.try_wait().ok().flatten().map(|c| c as i32);
        if exit_code.is_none() {
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_millis(5)).await;
                if let Some(code) = pty_task.try_wait().ok().flatten() {
                    exit_code = Some(code as i32);
                    break;
                }
            }
        }
        {
            let mut g = st.lock().unwrap();
            g.exit = Some(Exit { code: exit_code, signal: None });
            g.ended = Some(Instant::now());
        }
        let _ = tx.send(true);
    });
    Ok(Job { pid, started: Instant::now(), state, exited: rx, input: Input::Pty(pty), sandbox: None })
}

pub fn install(lua: &Lua, mare: &Table, cwd: String) -> mlua::Result<()> {
    // groups a killed predecessor left running (macOS; once per process, off the startup path)
    static SWEEP: Once = Once::new();
    SWEEP.call_once(|| {
        let _ = std::thread::Builder::new().name("mare-pgroup-sweep".into()).spawn(|| {
            let ended = super::pgroups::sweep_stale();
            if !ended.is_empty() {
                tracing::info!("ended {} process group(s) left by a mare that was killed: {ended:?}", ended.len());
            }
        });
    });
    let proc: Table = mare.get("proc")?;
    proc.set("start", lua.create_function(move |lua, opts: Table| start(lua, &opts, &cwd))?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_head_and_tail() {
        let mut r = Ring::new(10); // 5 head + 5 tail
        r.push(Stream::Out, b"hello ");
        r.push(Stream::Err, b"world!!");
        assert_eq!(r.total, 13);
        // head, then the gap marked inline, then the newest bytes
        let (d, next, dropped) = r.read(0, 100, None);
        let d = String::from_utf8(d).unwrap();
        assert!(d.starts_with("hello") && d.ends_with("rld!!") && d.contains("3 bytes omitted"), "{d}");
        assert_eq!((next, dropped), (13, 3));
        // a cursor inside the dropped middle: counted, not marked
        let (d, next, dropped) = r.read(6, 100, None);
        assert_eq!((d.as_slice(), next, dropped), (&b"rld!!"[..], 13, 2));
        let (d, _, _) = r.read(8, 100, Some(Stream::Err));
        assert_eq!(d, b"rld!!");
    }

    #[cfg(unix)]
    fn gone(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        // killed but not yet reaped by its new parent: gone all the same
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')))
    }

    /// The runtime going away while a job runs (mare exiting, a test's runtime dropped) ends the
    /// job's whole tree, not only its root — even while the job itself is still held (Lua keeps
    /// it until garbage collection). On Windows a survivor holding the output pipes left the
    /// pipe reader's blocking read pending, and the runtime's shutdown waited for it forever.
    #[test]
    fn dropping_the_runtime_ends_the_whole_tree() {
        let lua = Lua::new();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let opts = lua.create_table().unwrap();
        // the root starts a grandchild that inherits the output pipes
        #[cfg(unix)]
        let (cmd, args) = ("sh", vec!["-c", "sleep 120 & echo $!; wait"]);
        #[cfg(windows)]
        let (cmd, args) = ("cmd", vec!["/c", "ping -n 120 127.0.0.1 >NUL"]);
        opts.set("cmd", cmd).unwrap();
        opts.set("args", args).unwrap();
        let job = {
            let _rt = rt.enter();
            start(&lua, &opts, &cwd).unwrap()
        };
        let pid = job.pid.unwrap();
        #[cfg(unix)]
        let grandchild: i32 = rt.block_on(async {
            for _ in 0..500 {
                let text = {
                    let st = job.state.lock().unwrap();
                    String::from_utf8_lossy(&st.ring.read(0, 64, None).0).into_owned()
                };
                if let Some(line) = text.lines().next().filter(|_| text.contains('\n')) {
                    return line.trim().parse().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the job never printed its grandchild's pid");
        });
        #[cfg(windows)]
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(500)).await });
        // dropped on another thread: a shutdown that hangs fails the test instead of hanging it
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(rt);
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(30)).is_ok(), "the runtime's shutdown hung");
        let deadline = Instant::now() + Duration::from_secs(10);
        #[cfg(unix)]
        let ended = || gone(grandchild);
        #[cfg(windows)]
        let ended = || !crate::platform::tree_alive(Some(pid));
        while !ended() {
            assert!(Instant::now() < deadline, "the job's tree outlived the runtime (root {pid})");
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(job);
    }
}
