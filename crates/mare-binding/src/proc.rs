//! `mare.proc`: spawn processes with async stdio, signals, exit codes, open URLs.
//! Optional macOS seatbelt sandbox via `sandbox = { write = {...}, network = false }`.

use std::process::Stdio;
use std::time::Duration;

use mlua::{Function, Lua, Table, UserData, UserDataMethods, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;

use super::task::opt_token;
use mare_shared::lua::rt_err;

struct SpawnOpts {
    cmd: String,
    args: Vec<String>,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    clear_env: bool,
    stdin: bool,
    sandbox: Option<Table>,
}

fn parse_opts(t: &Table) -> mlua::Result<SpawnOpts> {
    let cmd: String = t.get("cmd")?;
    let args: Vec<String> = t.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
    let cwd: Option<String> = t.get("cwd")?;
    let mut env = vec![];
    if let Some(e) = t.get::<Option<Table>>("env")? {
        for p in e.pairs::<String, String>() {
            env.push(p?);
        }
    }
    Ok(SpawnOpts {
        cmd,
        args,
        cwd,
        env,
        clear_env: t.get::<Option<bool>>("clear_env")?.unwrap_or(false),
        stdin: t.get::<Option<bool>>("stdin")?.unwrap_or(false),
        sandbox: t.get("sandbox")?,
    })
}

/// Build a seatbelt profile: deny writes except listed paths (+ tmp), optionally deny network.
pub fn seatbelt_profile(sb: &Table, cwd: &str) -> mlua::Result<String> {
    if let Some(p) = sb.get::<Option<String>>("profile")? {
        return Ok(p);
    }
    let mut writes: Vec<String> = sb.get::<Option<Vec<String>>>("write")?.unwrap_or_else(|| vec![cwd.to_string()]);
    writes.extend(["/private/tmp".into(), "/private/var/folders".into(), "/dev".into()]);
    let network = sb.get::<Option<bool>>("network")?.unwrap_or(true);
    let mut p = String::from("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*\n");
    for w in writes {
        let w = std::fs::canonicalize(&w).map(|p| p.to_string_lossy().into_owned()).unwrap_or(w);
        let _ = std::fmt::Write::write_fmt(&mut p, format_args!("  (subpath \"{}\")\n", w.replace('"', "\\\"")));
    }
    p.push_str(")\n");
    if !network {
        p.push_str("(deny network*)\n(allow network* (remote unix-socket))\n");
    }
    Ok(p)
}

fn build(o: &SpawnOpts, default_cwd: &str) -> mlua::Result<Command> {
    let cwd = o.cwd.clone().unwrap_or_else(|| default_cwd.to_string());
    let mut c = match &o.sandbox {
        Some(sb) if cfg!(target_os = "macos") => {
            let profile = seatbelt_profile(sb, &cwd)?;
            let mut c = Command::new("/usr/bin/sandbox-exec");
            c.arg("-p").arg(profile).arg(&o.cmd).args(&o.args);
            c
        }
        Some(_) => {
            return Err(rt_err("process sandbox (seatbelt) is only available on macOS"));
        }
        None => {
            let mut c = Command::new(&o.cmd);
            c.args(&o.args);
            c
        }
    };
    c.current_dir(&cwd);
    if o.clear_env {
        c.env_clear();
    }
    for (k, v) in &o.env {
        c.env(k, v);
    }
    c.stdin(if o.stdin { Stdio::piped() } else { Stdio::null() });
    c.stdout(Stdio::piped());
    c.stderr(Stdio::piped());
    c.kill_on_drop(true);
    #[cfg(unix)]
    c.process_group(0);
    Ok(c)
}

fn signal_num(s: &str) -> i32 {
    match s.trim_start_matches("SIG").to_ascii_uppercase().as_str() {
        "KILL" => libc::SIGKILL,
        "INT" => libc::SIGINT,
        "HUP" => libc::SIGHUP,
        "QUIT" => libc::SIGQUIT,
        _ => libc::SIGTERM,
    }
}

/// Signal the whole process group (bash children included).
fn kill_group(pid: Option<u32>, sig: i32) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), sig);
        }
    }
}

pub struct Process {
    pid: Option<u32>,
    child: AsyncMutex<Child>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    stdout: AsyncMutex<Option<BufReader<ChildStdout>>>,
    stderr: AsyncMutex<Option<BufReader<ChildStderr>>>,
}

fn status_table(lua: &Lua, st: std::process::ExitStatus) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("code", st.code())?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        t.set("signal", st.signal())?;
    }
    t.set("success", st.success())?;
    Ok(t)
}

impl UserData for Process {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("pid", |_, this, ()| Ok(this.pid));
        m.add_async_method("write", |_, this, data: mlua::LuaString| async move {
            let mut g = this.stdin.lock().await;
            let w = g.as_mut().ok_or_else(|| rt_err("stdin is closed"))?;
            w.write_all(&data.as_bytes()).await.map_err(rt_err)?;
            w.flush().await.map_err(rt_err)?;
            Ok(())
        });
        m.add_async_method("close_stdin", |_, this, ()| async move {
            this.stdin.lock().await.take();
            Ok(())
        });
        // read_line() -> string (without newline) | nil at EOF
        m.add_async_method("read_line", |_, this, ()| async move {
            let mut g = this.stdout.lock().await;
            let Some(r) = g.as_mut() else { return Ok(None) };
            let mut buf = String::new();
            let n = r.read_line(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(None);
            }
            if buf.ends_with('\n') {
                buf.pop();
                if buf.ends_with('\r') {
                    buf.pop();
                }
            }
            Ok(Some(buf))
        });
        // read() -> next chunk | nil at EOF
        m.add_async_method("read", |lua, this, ()| async move {
            let mut g = this.stdout.lock().await;
            let Some(r) = g.as_mut() else { return Ok(Value::Nil) };
            let mut buf = vec![0u8; 16384];
            let n = r.read(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(Value::Nil);
            }
            Ok(Value::String(lua.create_string(&buf[..n])?))
        });
        m.add_async_method("read_stderr_line", |_, this, ()| async move {
            let mut g = this.stderr.lock().await;
            let Some(r) = g.as_mut() else { return Ok(None) };
            let mut buf = String::new();
            let n = r.read_line(&mut buf).await.map_err(rt_err)?;
            if n == 0 {
                return Ok(None);
            }
            Ok(Some(buf.trim_end_matches(['\n', '\r']).to_string()))
        });
        m.add_async_method("wait", |lua, this, ()| async move {
            let st = this.child.lock().await.wait().await.map_err(rt_err)?;
            status_table(&lua, st)
        });
        m.add_method("kill", |_, this, sig: Option<String>| {
            kill_group(this.pid, signal_num(sig.as_deref().unwrap_or("TERM")));
            Ok(())
        });
    }
}

/// Keep the tail of output within `max` bytes (on a char boundary).
fn push_capped(buf: &mut Vec<u8>, data: &[u8], max: usize, dropped: &mut usize) {
    buf.extend_from_slice(data);
    if buf.len() > max {
        let cut = buf.len() - max;
        buf.drain(..cut);
        *dropped += cut;
    }
}

pub fn install(lua: &Lua, mare: &Table, cwd: String) -> mlua::Result<()> {
    let t = lua.create_table()?;
    let cwd2 = cwd.clone();
    t.set(
        "spawn",
        lua.create_function(move |_, opts: Table| {
            let o = parse_opts(&opts)?;
            let mut child = build(&o, &cwd2)?.spawn().map_err(|e| rt_err(format!("spawn {}: {e}", o.cmd)))?;
            Ok(Process {
                pid: child.id(),
                stdin: AsyncMutex::new(child.stdin.take()),
                stdout: AsyncMutex::new(child.stdout.take().map(BufReader::new)),
                stderr: AsyncMutex::new(child.stderr.take().map(BufReader::new)),
                child: AsyncMutex::new(child),
            })
        })?,
    )?;

    // run{cmd, args, cwd, env, input, timeout_ms, cancel, on_output=fn(chunk), max_output}
    //   -> {code, signal, stdout, stderr, timed_out, cancelled, dropped}
    let cwd3 = cwd.clone();
    t.set(
        "run",
        lua.create_async_function(move |lua, opts: Table| {
            let cwd = cwd3.clone();
            async move {
                let o = parse_opts(&opts)?;
                let input: Option<mlua::LuaString> = opts.get("input")?;
                let timeout = opts.get::<Option<f64>>("timeout_ms")?.map(|ms| Duration::from_millis(ms as u64));
                let on_output: Option<Function> = opts.get("on_output")?;
                let max = opts.get::<Option<usize>>("max_output")?.unwrap_or(4 * 1024 * 1024);
                let token = opt_token(&Some(opts.clone()));
                let mut cmd = build(&SpawnOpts { stdin: input.is_some(), ..o }, &cwd)?;
                let mut child = cmd.spawn().map_err(|e| rt_err(format!("spawn: {e}")))?;
                let pid = child.id();
                if let (Some(inp), Some(mut w)) = (input, child.stdin.take()) {
                    let data = inp.as_bytes().to_vec();
                    tokio::spawn(async move {
                        let _ = w.write_all(&data).await;
                    });
                }
                let merge = opts.get::<Option<String>>("stderr")?.as_deref() == Some("merge");
                let mut out = child.stdout.take().unwrap();
                let mut err = child.stderr.take().unwrap();
                let (mut ob, mut eb) = (Vec::new(), Vec::new());
                let mut dropped = 0usize;
                let (mut obuf, mut ebuf) = (vec![0u8; 16384], vec![0u8; 16384]);
                let (mut o_done, mut e_done) = (false, false);
                let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
                let mut timed_out = false;
                let mut cancelled = false;
                let never = CancellationTokenOpt(token);
                while !(o_done && e_done) {
                    tokio::select! {
                        r = out.read(&mut obuf), if !o_done => {
                            let n = r.unwrap_or(0);
                            if n == 0 { o_done = true; continue; }
                            push_capped(&mut ob, &obuf[..n], max, &mut dropped);
                            if let Some(f) = &on_output {
                                let _ = f.call_async::<()>(lua.create_string(&obuf[..n])?).await;
                            }
                        }
                        r = err.read(&mut ebuf), if !e_done => {
                            let n = r.unwrap_or(0);
                            if n == 0 { e_done = true; continue; }
                            if merge {
                                push_capped(&mut ob, &ebuf[..n], max, &mut dropped);
                                if let Some(f) = &on_output {
                                    let _ = f.call_async::<()>(lua.create_string(&ebuf[..n])?).await;
                                }
                            } else {
                                push_capped(&mut eb, &ebuf[..n], max, &mut dropped);
                            }
                        }
                        _ = sleep_until(deadline) => {
                            timed_out = true;
                            kill_group(pid, libc::SIGTERM);
                            break;
                        }
                        _ = never.cancelled() => {
                            cancelled = true;
                            kill_group(pid, libc::SIGTERM);
                            break;
                        }
                    }
                }
                if timed_out || cancelled {
                    // give it a moment, then SIGKILL the group
                    if tokio::time::timeout(Duration::from_millis(1500), child.wait()).await.is_err() {
                        kill_group(pid, libc::SIGKILL);
                    }
                }
                let st = child.wait().await.map_err(rt_err)?;
                let t = status_table(&lua, st)?;
                t.set("stdout", lua.create_string(&ob)?)?;
                t.set("stderr", lua.create_string(&eb)?)?;
                t.set("timed_out", timed_out)?;
                t.set("cancelled", cancelled)?;
                t.set("dropped", dropped)?;
                Ok(t)
            }
        })?,
    )?;

    t.set(
        "open",
        lua.create_function(|_, url: String| {
            open::that_detached(&url).map_err(rt_err)?;
            Ok(())
        })?,
    )?;
    t.set(
        "which",
        lua.create_function(|_, name: String| Ok(which::which(name).ok().map(|p| p.to_string_lossy().into_owned())))?,
    )?;
    mare.set("proc", t)?;
    Ok(())
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

struct CancellationTokenOpt(Option<tokio_util::sync::CancellationToken>);
impl CancellationTokenOpt {
    async fn cancelled(&self) {
        match &self.0 {
            Some(t) => t.cancelled().await,
            None => std::future::pending().await,
        }
    }
}
