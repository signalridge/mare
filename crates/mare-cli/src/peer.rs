//! Peer sessions (SPEC §5.11, core part): serve the bidirectional RPC of §5.8 on a local socket
//! `<state>/peers/<pid>.sock` (mode 0600, any number of clients, each with its own ctx) and keep a
//! registry entry `<state>/peers/<pid>.json` (0600) with name, pid, cwd, socket, a random token
//! and the unified status (§5.10). Both are removed on `app/shutdown`, which every exit path goes
//! through. Peer connections are least-privilege: they present the token, then may only call the
//! default peer methods unless the session allows more (`peer = { allow = {...} }`, see rpc.rs).
//!
//! Interactive TUI sessions register by default; headless and `--rpc` only with `--peer`.
//! `mare.setup { peer = false }` disables it; `peer = { name = "..." }` names the session.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use mare_binding::peers;
use mare_binding::platform::{Ipc, IpcBackend};
use mare_host::Host;
use serde_json::{Value as J, json};
use tokio::sync::mpsc;

/// How often the registry file is rewritten at most while the status changes.
const STATUS_WRITE_INTERVAL: Duration = Duration::from_millis(200);

/// `peer` option: disabled by `false`; `{name = ...}` or `true`/absent = enabled with defaults.
fn option(host: &Host) -> Option<J> {
    match host.kernel.config().get("peer").cloned() {
        Some(J::Bool(false)) => None,
        Some(v @ J::Object(_)) => Some(v),
        _ => Some(json!({})),
    }
}

fn default_name(host: &Host) -> String {
    let base = host.cwd.file_name().and_then(|s| s.to_str()).unwrap_or("mare").to_string();
    format!("{base}-{:02x}", std::process::id() & 0xff)
}

fn current_status(host: &Host) -> J {
    let lua = host.lua();
    let Some(svc) = host.service_table("status") else { return J::Null };
    let Ok(get) = svc.get::<mlua::Function>("get") else { return J::Null };
    get.call::<mlua::Value>(()).ok().and_then(|v| mare_shared::lua::lua_to_json(lua, v).ok()).unwrap_or(J::Null)
}

/// The connecting process: `None` (drop the connection) when it runs as another user; otherwise
/// a registered mare session or "unverified" (SPEC §5.11: SO_PEERCRED / getpeereid + registry +
/// executable path).
#[cfg(unix)]
fn peer_source(stream: &tokio::net::UnixStream) -> Option<peers::PeerSource> {
    let cred = match stream.peer_cred() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("peer socket: no peer credentials: {e}");
            return None;
        }
    };
    let me = unsafe { libc::geteuid() };
    if cred.uid() != me {
        tracing::warn!("peer socket: refused uid {} (not {me})", cred.uid());
        return None;
    }
    Some(peers::source_of(cred.pid().and_then(|p| u32::try_from(p).ok())))
}

/// Windows: the pipe's DACL admits only the owner (same user) and SYSTEM; the client's pid comes
/// from GetNamedPipeClientProcessId and must be registered, then the peer presents that entry's
/// token — the same "registry-token" check as Linux (SPEC §5.11).
#[cfg(windows)]
fn peer_source(stream: &mare_binding::platform::pipe::PipeStream) -> Option<peers::PeerSource> {
    Some(peers::source_of(stream.client_pid()))
}

#[cfg(not(any(unix, windows)))]
fn peer_source<S>(_stream: &S) -> Option<peers::PeerSource> {
    Some(peers::PeerSource::Unverified("peer credentials are not checked on this platform".into()))
}

/// Start serving and register this session. Returns `Ok(false)` when disabled by config.
pub fn start(host: &Arc<Host>) -> Result<bool> {
    let Some(opt) = option(host) else { return Ok(false) };
    let pid = std::process::id();
    // drop entries of sessions that are gone before adding ours
    let _ = peers::list();
    let sock = peers::socket_path(pid);
    // 0700 real directory owned by us, socket 0600; any failure (chmod included) = don't listen
    peers::ensure_dir()?;
    let listener = <Ipc as IpcBackend>::bind(&sock, 0o600)?;

    let entry = Rc::new(RefCell::new(json!({
        "name": opt.get("name").and_then(J::as_str).map(str::to_string).unwrap_or_else(|| default_name(host)),
        "pid": pid,
        "cwd": host.cwd.to_string_lossy(),
        "socket": sock.to_string_lossy(),
        // every peer connection presents this first (SPEC §5.11); the file is 0600
        "token": peers::new_token(),
        // how this session checks who connects (exe | registry-token | none)
        "identity_check": peers::identity_check(),
        "mode": host.mode.as_str(),
        "started": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        "status": current_status(host),
    })));
    peers::write_self(&entry.borrow())?;

    // accept loop: every connection is a secondary RPC frontend with its own ctx
    let h = host.clone();
    let accept = tokio::task::spawn_local(async move {
        loop {
            match <Ipc as IpcBackend>::accept(&listener).await {
                Ok(stream) => {
                    // who connected, from the socket's credentials (never from what it says)
                    let Some(source) = peer_source(&stream) else { continue };
                    let (r, w) = tokio::io::split(stream);
                    tokio::task::spawn_local(crate::rpc::serve_peer(h.clone(), r, w, source));
                }
                Err(e) => {
                    tracing::warn!("peer socket accept: {e}");
                    break;
                }
            }
        }
    });

    // keep the registry's status current (throttled; the last change is always written)
    let (tx, mut rx) = mpsc::unbounded_channel();
    host.kernel.add_tap(tx);
    let e2 = entry.clone();
    let status = tokio::task::spawn_local(async move {
        while let Some(ev) = rx.recv().await {
            if ev.name != "status/changed" {
                continue;
            }
            let mut latest = ev.payload;
            // coalesce a burst: wait out the interval, keep only the newest state
            let deadline = tokio::time::Instant::now() + STATUS_WRITE_INTERVAL;
            while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                if ev.name == "status/changed" {
                    latest = ev.payload;
                }
            }
            e2.borrow_mut()["status"] = latest;
            if peers::self_entry().is_none() {
                break; // unregistered (shutting down)
            }
            if let Err(e) = peers::write_self(&e2.borrow()) {
                tracing::warn!("peer registry: {e}");
            }
        }
    });

    // unregister on app/shutdown (all exit paths), stop serving
    let tasks = RefCell::new(Some((accept, status)));
    let lua = host.lua();
    let off = lua.create_function(move |_, _: mlua::MultiValue| {
        if let Some((a, s)) = tasks.borrow_mut().take() {
            a.abort();
            s.abort();
        }
        peers::unregister_self();
        Ok(())
    })?;
    let root = mare_kernel::root_ctx(&host.kernel)?;
    let root_id = root.borrow::<mare_kernel::Ctx>()?.id;
    host.kernel.on(root_id, "app/shutdown", off, -1000)?;
    Ok(true)
}
