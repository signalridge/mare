//! sudo password prompts through the TUI (SPEC §6.8, the idea of Cursor's `cursor-askpass`).
//!
//! While the TUI runs, child processes see `SUDO_ASKPASS` pointing at a tiny shim that execs
//! `mare askpass <prompt>`, plus a `sudo` shim (first on `PATH`) that adds `-A` — tool commands
//! have no terminal, so plain `sudo` could never ask. The helper connects back to this process
//! over a private Unix socket (0700 directory) and sends a request carrying a per-session secret
//! and a timestamp; mare checks both, shows a masked input box, and returns the password. The
//! password only ever travels helper ⇄ socket ⇄ input box: it never enters a tool result, the
//! session or the model context. Requests time out.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mare_host::Host;

const ENV_SOCK: &str = "MARE_ASKPASS_SOCK";
const ENV_TOKEN: &str = "MARE_ASKPASS_TOKEN";
/// how long the user has to answer
const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);
/// requests older than this are rejected (replayed / stale)
const MAX_SKEW_SECS: u64 = 30;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn random_hex(n: usize) -> String {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_err() {
        // fall back to time + pid entropy (still unguessable enough for a 0700 socket)
        let seed = format!("{:?}{}", SystemTime::now(), std::process::id());
        buf = seed.bytes().cycle().take(n).collect();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time comparison of the shared secret.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `mare askpass [prompt]` — run by sudo; prints the password on stdout.
pub fn client(prompt: Option<String>) -> i32 {
    let (Ok(sock), Ok(token)) = (std::env::var(ENV_SOCK), std::env::var(ENV_TOKEN)) else {
        eprintln!("mare askpass: not running under mare");
        return 1;
    };
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&sock) else {
        eprintln!("mare askpass: mare is not reachable");
        return 1;
    };
    let _ = stream.set_read_timeout(Some(ANSWER_TIMEOUT + Duration::from_secs(5)));
    let req = serde_json::json!({
        "token": token,
        "ts": now_secs(),
        "prompt": prompt.unwrap_or_else(|| "Password:".into()),
    });
    if writeln!(stream, "{req}").is_err() {
        return 1;
    }
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return 1;
    }
    match serde_json::from_str::<serde_json::Value>(&line).ok().and_then(|v| v["password"].as_str().map(str::to_string))
    {
        Some(pw) => {
            println!("{pw}");
            0
        }
        None => 1,
    }
}

/// Removes the socket directory when the TUI exits.
pub struct Guard {
    dir: PathBuf,
    server: Option<tokio::task::AbortHandle>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(server) = &self.server {
            server.abort();
        }
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("mare: remove askpass directory {}: {error}", self.dir.display());
        }
    }
}

fn write_exec(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

/// Start the askpass server for the TUI and export the environment child processes inherit.
/// Must run before the host spawns tool processes (it sets this process's environment).
pub fn serve(host: Arc<Host>) -> anyhow::Result<Guard> {
    use std::os::unix::fs::PermissionsExt;
    let base = std::env::temp_dir().join(format!("mare-askpass-{}-{}", std::process::id(), random_hex(4)));
    std::fs::create_dir_all(&base)?;
    let mut guard = Guard { dir: base.clone(), server: None };
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))?;
    let sock = base.join("sock");
    let token = random_hex(32);
    let exe = std::env::current_exe()?;
    let q = |p: &std::path::Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));

    let helper = base.join("askpass");
    write_exec(&helper, &format!("#!/bin/sh\nexec {} askpass \"$@\"\n", q(&exe)))?;
    let bin = base.join("bin");
    std::fs::create_dir_all(&bin)?;
    // `sudo` → the real sudo with -A (askpass), found on PATH after this directory
    write_exec(
        &bin.join("sudo"),
        "#!/bin/sh\nself=$(cd \"$(dirname \"$0\")\" && pwd)\nIFS=:\nfor d in $PATH; do\n  [ \"$d\" = \"$self\" ] && continue\n  [ -x \"$d/sudo\" ] && exec \"$d/sudo\" -A \"$@\"\ndone\necho 'sudo: command not found' >&2\nexit 127\n",
    )?;

    let listener = tokio::net::UnixListener::bind(&sock)?;
    // SAFETY: called on the main thread during TUI start-up, before tool processes are spawned
    unsafe {
        std::env::set_var("SUDO_ASKPASS", &helper);
        std::env::set_var(ENV_SOCK, &sock);
        std::env::set_var(ENV_TOKEN, &token);
        let path = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{}:{path}", bin.display()));
    }

    let server = tokio::task::spawn_local(async move {
        let mut requests = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let host = host.clone();
                    let token = token.clone();
                    requests.spawn_local(async move {
                        let _ = handle(stream, &host, &token).await;
                    });
                }
                _ = requests.join_next(), if !requests.is_empty() => {}
            }
        }
        // JoinSet drop aborts pending password requests when the listener is cancelled.
    });
    guard.server = Some(server.abort_handle());
    Ok(guard)
}

async fn handle(stream: tokio::net::UnixStream, host: &Host, token: &str) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (r, mut w) = stream.into_split();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), tokio::io::BufReader::new(r).read_line(&mut line)).await??;
    let req: serde_json::Value = serde_json::from_str(&line)?;
    let fresh = req["ts"].as_u64().is_some_and(|ts| now_secs().abs_diff(ts) <= MAX_SKEW_SECS);
    if !fresh || !same(req["token"].as_str().unwrap_or(""), token) {
        w.write_all(b"{\"error\":\"denied\"}\n").await?;
        return Ok(());
    }
    let prompt = req["prompt"].as_str().unwrap_or("Password:").trim().to_string();
    // the regular input box with secret=true: masked, and covered by ui/wait-start (notify)
    let ask = async {
        let lua = host.lua();
        let f: mlua::Function =
            lua.load("return function(t) return mare.ui.input(t) end").set_name("=askpass").eval()?;
        let t = lua.create_table()?;
        t.set("title", format!("sudo — {prompt}"))?;
        t.set("placeholder", "password (not shown to the model)")?;
        t.set("secret", true)?;
        // ui/wait-start {kind = "sudo"} (status: blocked, notify, terminal multiplexers)
        t.set("wait_kind", "sudo")?;
        f.call_async::<Option<String>>(t).await
    };
    let answer = tokio::time::timeout(ANSWER_TIMEOUT, ask).await.ok().and_then(|r| r.ok()).flatten();
    let reply = match answer {
        Some(pw) => serde_json::json!({ "password": pw }),
        None => serde_json::json!({ "error": "cancelled" }),
    };
    w.write_all(format!("{reply}\n").as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guard_stops_listener_and_releases_its_owner() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let _host_guard = crate::HOST_TEST_LOCK.lock().await;
                let work = tempfile::tempdir().unwrap();
                let host = Host::new(mare_host::HostOptions {
                    cwd: work.path().to_path_buf(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({"no_session":true}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let weak = Arc::downgrade(&host);
                let names = ["SUDO_ASKPASS", ENV_SOCK, ENV_TOKEN, "PATH"];
                let saved = names.map(|name| (name, std::env::var_os(name)));
                let guard = serve(host.clone()).unwrap();
                let dir = guard.dir.clone();
                let sock = dir.join("sock");
                let server = guard.server.clone().unwrap();
                let mut client = tokio::net::UnixStream::connect(&sock).await.unwrap();
                tokio::io::AsyncWriteExt::write_all(&mut client, b"{unfinished").await.unwrap();
                tokio::task::yield_now().await;
                assert!(Arc::strong_count(&host) >= 3, "server and pending request own the Host");
                drop(host);
                assert!(weak.upgrade().is_some());
                drop(guard);
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                assert!(server.is_finished(), "serve listener must be cancelled");
                assert!(weak.upgrade().is_none(), "listener must release its Host owner");
                assert!(!dir.exists());
                assert!(tokio::net::UnixStream::connect(sock).await.is_err());
                for (name, value) in saved {
                    // SAFETY: nextest isolates this test in its own process.
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(name, value),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            })
            .await;
    }
}
