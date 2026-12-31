//! Peer sessions: serve bidirectional RPC on a local socket
//! `<state>/peers/<pid>.sock` (mode 0600, any number of clients, each with its own ctx) and keep a
//! registry entry `<state>/peers/<pid>.json` (0600) with name, pid, cwd, socket, a random token,
//! the unified status and `plugins`, what plugins published with `mare.peers.publish`
//! (opaque here: core knows no plugin's fields). Both are removed on `app/shutdown`, which every exit path goes
//! through. Peer connections are least-privilege: they present the token, then may only call the
//! default peer methods unless the session allows more (`peer = { allow = {...} }`, see rpc.rs).
//!
//! Interactive TUI sessions register by default; headless and `--rpc` only with `--peer`.
//! `mare.setup { peer = false }` disables it; `peer = { name = "..." }` names the session.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use mare_binding::peers;
use mare_binding::platform::{Ipc, IpcBackend};
use mare_host::Host;
use serde_json::{Value as J, json};

/// How often the registry file is rewritten at most while the status or published fields change.
const STATUS_WRITE_INTERVAL: Duration = Duration::from_millis(200);

/// `peer` option: disabled by `false`; `{name = ...}` or `true`/absent = enabled with defaults.
fn option(host: &Host) -> Option<J> {
    match host.kernel.config().get("peer").cloned() {
        Some(J::Bool(false)) => None,
        Some(v @ J::Object(_)) => Some(v),
        _ => Some(json!({})),
    }
}

/// "<directory>-<4 random hex digits>", not taken by another
/// registered session: `pid & 0xff` collided once in 256 sessions.
pub(crate) fn default_name_for(cwd: &std::path::Path) -> String {
    let base = cwd.file_name().and_then(|s| s.to_str()).unwrap_or("mare").to_string();
    let taken: Vec<String> =
        peers::list().iter().filter_map(|e| e.get("name").and_then(J::as_str).map(str::to_string)).collect();
    let mut name = String::new();
    for _ in 0..16 {
        name = format!("{base}-{}", &uuid::Uuid::new_v4().simple().to_string()[..4]);
        if !taken.contains(&name) {
            break;
        }
    }
    name
}

fn default_name(host: &Host) -> String {
    default_name_for(&host.cwd)
}

/// Configured `peer.name` option, if non-empty.
pub(crate) fn configured_name(host: &Host) -> Option<String> {
    host.kernel.config().pointer("/peer/name").and_then(J::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

/// `plugins`: what plugins published (`mare.peers.publish`), by namespace; no field while empty.
fn set_plugins(entry: &mut J, published: &serde_json::Map<String, J>) {
    let Some(o) = entry.as_object_mut() else { return };
    if published.is_empty() {
        o.remove("plugins");
    } else {
        o.insert("plugins".into(), J::Object(published.clone()));
    }
}

pub(crate) fn current_status(host: &Host) -> J {
    let lua = host.lua();
    let Some(svc) = host.service_table("status") else { return J::Null };
    let Ok(get) = svc.get::<mlua::Function>("get") else { return J::Null };
    // a method of the status service (a mare.Service: called on the service)
    get.call::<mlua::Value>(svc.clone())
        .ok()
        .and_then(|v| mare_shared::lua::lua_to_json(lua, v).ok())
        .unwrap_or(J::Null)
}

struct ActiveHostState<'a> {
    tracked_host: &'a mut Arc<Host>,
    cursor: &'a mut mare_kernel::EventCursor,
    cursor_open: &'a mut bool,
    published: &'a mut tokio::sync::watch::Receiver<serde_json::Map<String, J>>,
    published_open: &'a mut bool,
    projector: &'a mut Option<mare_shared::wire_projection::WireProjector>,
}

fn watched_peer_event(name: &str) -> bool {
    matches!(name, "status/changed" | "session/started" | "session/changed" | "session/new" | "session/loaded")
}

/// Maintain core `session_id` and `detachable` fields on the peer registry entry.
/// `detachable` carries only `{ attached }`; the attach socket path never appears here.
fn set_core_dynamic_fields(entry: &mut J, host: &Host, include_detachable: bool) {
    let Some(o) = entry.as_object_mut() else { return };
    match peers::session_cell(host.lua()).get().filter(|s| !s.is_empty()) {
        Some(sid) => {
            o.insert("session_id".into(), J::String(sid));
        }
        None => {
            o.remove("session_id");
        }
    }
    if include_detachable {
        o.insert("detachable".into(), json!({ "attached": crate::detach::is_attached() }));
    }
}

fn switch_active_host(state: ActiveHostState<'_>, next: Option<Arc<Host>>, entry: &RefCell<J>) -> Option<J> {
    let next = next?;
    if Arc::ptr_eq(state.tracked_host, &next) {
        return None;
    }
    *state.tracked_host = next;
    *state.cursor = state.tracked_host.kernel.open_cursor(Arc::new(|e| watched_peer_event(e).then_some(true)));
    *state.cursor_open = true;
    *state.published = peers::published(state.tracked_host.lua());
    *state.published_open = true;
    *state.projector = mare_shared::wire_projection::hook(state.tracked_host.lua());
    entry.borrow_mut()["cwd"] = json!(state.tracked_host.cwd.to_string_lossy());
    Some(current_status(state.tracked_host))
}

fn write_projected_self(proj: Option<&mare_shared::wire_projection::WireProjector>, entry: &J) -> std::io::Result<()> {
    if let Some(proj) = proj.filter(|p| p.is_active()) {
        let mut projected = entry.clone();
        proj.project_json(&mut projected);
        return peers::write_self(&projected);
    }
    peers::write_self(entry)
}

/// Admit a connection only from the same OS user: Unix compares the socket's
/// peer uid (SO_PEERCRED / getpeereid); Windows relies on the pipe's DACL (this user's SID and
/// SYSTEM only, mare-binding `platform/pipe.rs`).
/// `Some(pid)` when admitted, with the connecting process's pid (Windows:
/// `GetNamedPipeClientProcessId`) where the platform reports it (a `from` in `peer.message` that
/// disagrees with it is refused, rpc/inbound.rs); `None` = refused.
#[cfg(unix)]
pub(crate) fn admit_uid(peer_uid: u32, my_uid: u32, peer_pid: Option<i32>) -> Option<Option<u32>> {
    if peer_uid == my_uid {
        Some(peer_pid.and_then(|p| u32::try_from(p).ok()))
    } else {
        tracing::warn!("peer socket: refused uid {peer_uid}");
        None
    }
}

#[cfg(unix)]
fn admit(stream: &tokio::net::UnixStream) -> Option<Option<u32>> {
    match stream.peer_cred() {
        Ok(c) => admit_uid(c.uid(), unsafe { libc::geteuid() }, c.pid()),
        Err(e) => {
            tracing::warn!("peer socket: no peer credentials: {e}");
            None
        }
    }
}

#[cfg(windows)]
fn admit(stream: &mare_binding::platform::pipe::PipeStream) -> Option<Option<u32>> {
    Some(stream.client_pid())
}

/// Start serving and register this session. Returns `Ok(false)` when disabled by config.
pub fn start(host: &Arc<Host>) -> Result<bool> {
    let started = start_inner(host, None);
    crate::detach::observe_host(host);
    started
}

/// Start serving and register this multi-session RPC process peer endpoint.
pub fn start_manager(rpc: Rc<crate::rpc::RpcRuntime>, anchor_host: &Arc<Host>) -> Result<bool> {
    start_inner(anchor_host, Some(rpc))
}

pub(crate) fn start_peer(host: &Arc<Host>) {
    report_peer_start(host, start(host));
}

pub(crate) fn start_peer_manager(rpc: &Rc<crate::rpc::RpcRuntime>, host: &Arc<Host>) {
    report_peer_start(host, start_manager(rpc.clone(), host));
}

fn report_peer_start(host: &Arc<Host>, result: Result<bool>) {
    let Err(e) = result else { return };
    let msg = format!("peer socket unavailable, other sessions can't reach this one: {e:#}");
    tracing::warn!("{msg}");
    let notify = || -> mlua::Result<()> {
        let ui = host.lua().globals().get::<mlua::Table>("mare")?.get::<mlua::Table>("ui")?;
        ui.get::<mlua::Function>("notify")?.call::<()>((msg.as_str(), "warning"))
    };
    if host.mode != mare_plugin::Mode::Tui {
        eprintln!("mare: warning: {msg}");
    } else if let Err(e) = notify() {
        tracing::warn!("peer socket notice: {e}");
    }
}

struct BoundSocketGuard {
    path: PathBuf,
    #[cfg(unix)]
    id: Option<(u64, u64)>,
    armed: bool,
}

impl BoundSocketGuard {
    fn arm(path: PathBuf) -> Self {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(&path).ok().map(|m| (m.dev(), m.ino()))
        };
        Self {
            path,
            #[cfg(unix)]
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BoundSocketGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Some((dev, ino)) = self.id else { return };
            let Ok(meta) = std::fs::symlink_metadata(&self.path) else { return };
            if (meta.dev(), meta.ino()) != (dev, ino) {
                return;
            }
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn start_inner(host: &Arc<Host>, rpc: Option<Rc<crate::rpc::RpcRuntime>>) -> Result<bool> {
    if option(host).is_none() {
        return Ok(false);
    }
    let pid = std::process::id();
    // drop entries of sessions that are gone before adding ours
    let _ = peers::list();
    let sock = peers::socket_path(pid);
    // 0700 real directory owned by us, socket 0600; any failure (chmod included) = don't listen
    peers::ensure_dir()?;
    let listener = <Ipc as IpcBackend>::bind(&sock, 0o600)?;
    let mut sock_guard = BoundSocketGuard::arm(sock.clone());

    let session_name = match configured_name(host) {
        Some(name) => {
            if rpc.is_none() {
                crate::detach::set_name(&name);
            }
            name
        }
        None => {
            if rpc.is_none() {
                crate::detach::name().unwrap_or_else(|| default_name(host))
            } else {
                default_name(host)
            }
        }
    };
    let entry = Rc::new(RefCell::new(json!({
        "name": session_name,
        "pid": pid,
        "cwd": host.cwd.to_string_lossy(),
        "socket": sock.to_string_lossy(),
        "mode": host.mode.as_str(),
        "started_at_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        "status": current_status(host),
    })));
    let include_detachable = rpc.is_none() && crate::detach::is_worker();
    let mut published = peers::published(host.lua());
    let mut projector = mare_shared::wire_projection::hook(host.lua());
    {
        let mut e = entry.borrow_mut();
        set_core_dynamic_fields(&mut e, host, include_detachable);
        set_plugins(&mut e, &published.borrow_and_update());
    }
    write_projected_self(projector.as_ref(), &entry.borrow())?;
    sock_guard.disarm();

    // accept loop: every connection is a secondary RPC frontend with its own ctx
    let h = host.clone();
    let has_rpc_accept = rpc.is_some();
    let rpc_accept = rpc.as_ref().map(Rc::downgrade);
    let accept = tokio::task::spawn_local(async move {
        loop {
            match <Ipc as IpcBackend>::accept(&listener).await {
                Ok(stream) => {
                    let Some(pid) = admit(&stream) else { continue };
                    let (r, w) = tokio::io::split(stream);
                    if has_rpc_accept {
                        let Some(runtime) = rpc_accept.as_ref().and_then(Weak::upgrade) else {
                            break;
                        };
                        tokio::task::spawn_local(async move {
                            crate::rpc::serve_peer_manager(runtime, r, w, pid).await;
                        });
                    } else {
                        let host = h.clone();
                        tokio::task::spawn_local(async move {
                            crate::rpc::serve_peer(host, r, w, pid).await;
                        });
                    }
                }
                Err(e) => {
                    tracing::warn!("peer socket accept: {e}");
                    break;
                }
            }
        }
    });

    // keep the registry's status, session_id, detach state and published fields current
    // (throttled; the last change is always written). In multi-runtime RPC mode, follow the active
    // default session host whenever sessions switch.
    let mut tracked_host = host.clone();
    let mut cursor = tracked_host.kernel.open_cursor(Arc::new(|e| watched_peer_event(e).then_some(true)));
    let has_rpc_watch = rpc.is_some();
    let rpc_watch = rpc.as_ref().map(Rc::downgrade);
    let mut rpc_wake = rpc.as_ref().map(|r| r.subscribe_wake());
    let mut detach_attached = include_detachable.then(crate::detach::subscribe_attached).flatten();
    let e2 = entry.clone();
    let status = tokio::task::spawn_local(async move {
        enum StatusUpdate {
            Closed,
            Ignore,
            Lagged,
            Rewrite,
            Status(J),
        }
        let status_of = |rec: Option<mare_kernel::CursorRecord>| match rec {
            None => StatusUpdate::Closed,
            Some(mare_kernel::CursorRecord::Event { event, selected }) => {
                if !selected {
                    StatusUpdate::Ignore
                } else if event.name == "status/changed" {
                    StatusUpdate::Status(event.payload)
                } else {
                    StatusUpdate::Rewrite
                }
            }
            Some(mare_kernel::CursorRecord::Lagged { .. } | mare_kernel::CursorRecord::Dropped { .. }) => {
                StatusUpdate::Lagged
            }
        };
        let mut cursor_open = true;
        let mut published_open = true;
        let mut detach_open = detach_attached.is_some();
        loop {
            let mut latest = tokio::select! {
                rec = cursor.recv(), if cursor_open => match status_of(rec) {
                    StatusUpdate::Closed => {
                        if has_rpc_watch {
                            cursor_open = false;
                            continue;
                        }
                        break;
                    }
                    StatusUpdate::Ignore => continue,
                    StatusUpdate::Lagged => Some(current_status(&tracked_host)),
                    StatusUpdate::Rewrite => None,
                    StatusUpdate::Status(s) => Some(s),
                },
                r = published.changed(), if published_open => match r {
                    Ok(()) => None,
                    Err(_) => {
                        if has_rpc_watch {
                            published_open = false;
                            continue;
                        }
                        break;
                    }
                },
                r = async {
                    match detach_attached.as_mut() {
                        Some(rx) => rx.changed().await,
                        None => std::future::pending().await,
                    }
                }, if detach_open => match r {
                    Ok(()) => None,
                    Err(_) => {
                        detach_open = false;
                        continue;
                    }
                },
                r = async {
                    match rpc_wake.as_mut() {
                        Some(rx) => rx.changed().await,
                        None => std::future::pending().await,
                    }
                } => match r {
                    Ok(()) => {
                        let Some(rt) = rpc_watch.as_ref().and_then(Weak::upgrade) else {
                            break;
                        };
                        match switch_active_host(
                            ActiveHostState {
                                tracked_host: &mut tracked_host,
                                cursor: &mut cursor,
                                cursor_open: &mut cursor_open,
                                published: &mut published,
                                published_open: &mut published_open,
                                projector: &mut projector,
                            },
                            rt.active_peer_host(),
                            &e2,
                        ) {
                            Some(status) => Some(status),
                            None => continue,
                        }
                    }
                    Err(_) => break,
                },
            };
            // coalesce a burst: wait out the interval, keep only the newest state
            let deadline = tokio::time::sleep(STATUS_WRITE_INTERVAL);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    rec = cursor.recv(), if cursor_open => match status_of(rec) {
                        StatusUpdate::Closed => {
                            cursor_open = false;
                            if !has_rpc_watch { break; }
                        }
                        StatusUpdate::Ignore | StatusUpdate::Rewrite => {}
                        StatusUpdate::Lagged => latest = Some(current_status(&tracked_host)),
                        StatusUpdate::Status(s) => latest = Some(s),
                    },
                    r = published.changed(), if published_open => if r.is_err() {
                        published_open = false;
                        if !has_rpc_watch { break; }
                    },
                    r = async {
                        match detach_attached.as_mut() {
                            Some(rx) => rx.changed().await,
                            None => std::future::pending().await,
                        }
                    }, if detach_open => if r.is_err() {
                        detach_open = false;
                    },
                    r = async {
                        match rpc_wake.as_mut() {
                            Some(rx) => rx.changed().await,
                            None => std::future::pending().await,
                        }
                    } => match r {
                        Ok(()) => {
                            let Some(rt) = rpc_watch.as_ref().and_then(Weak::upgrade) else {
                                break;
                            };
                            if let Some(status) = switch_active_host(
                                ActiveHostState {
                                    tracked_host: &mut tracked_host,
                                    cursor: &mut cursor,
                                    cursor_open: &mut cursor_open,
                                    published: &mut published,
                                    published_open: &mut published_open,
                                    projector: &mut projector,
                                },
                                rt.active_peer_host(),
                                &e2,
                            ) {
                                latest = Some(status);
                            }
                        }
                        Err(_) => break,
                    },
                }
            }
            {
                let mut e = e2.borrow_mut();
                if let Some(s) = latest {
                    e["status"] = s;
                }
                set_core_dynamic_fields(&mut e, &tracked_host, include_detachable);
                set_plugins(&mut e, &published.borrow_and_update());
            }
            if peers::self_entry().is_none() {
                break; // unregistered (shutting down)
            }
            if let Err(e) = write_projected_self(projector.as_ref(), &e2.borrow()) {
                tracing::warn!("peer registry: {e}");
            }
        }
    });

    // unregister and stop serving when the plugin tree closes (or when RpcRuntime drops for manager mode)
    let tasks = RefCell::new(Some((accept, status)));
    let cleanup = move || {
        if let Some((a, s)) = tasks.borrow_mut().take() {
            a.abort();
            s.abort();
        }
        peers::unregister_self();
    };
    if let Some(rpc) = rpc {
        rpc.set_peer_cleanup(Box::new(cleanup));
    } else {
        let lua = host.lua();
        let off = mare_shared::lua::reg::internal_sync_fn(lua, move |_, _: mlua::MultiValue| {
            cleanup();
            Ok(())
        })?;
        let root: mlua::Table = host.kernel.cordis_boot()?.get("root")?;
        lua.load("local root, off = ... root:effect(function() return off end, 'peer registration')")
            .set_name("=peer registration")
            .call::<()>((root, off))?;
    }
    Ok(true)
}

/// `mare peer send [--to …] <text>`: one message over a
/// session's peer socket. Without `--to` it goes to `$MARE_PEER_SOCKET` — the session that
/// started this process — and fails when that's unset instead of guessing another session. The
/// receiver holds it until its user confirms, like every inbound message; message only, no
/// actions. Exit code 0 when the receiver accepted it (held, delivered or handled).
pub async fn send_cli(to: Option<&str>, text: &[String]) -> Result<i32> {
    use tokio::io::AsyncReadExt;
    let socket = match to {
        Some(t) if std::path::Path::new(t).exists() => t.to_string(),
        Some(t) => match peers::list().into_iter().find(|e| e.get("name").and_then(J::as_str) == Some(t)) {
            Some(e) => e.get("socket").and_then(J::as_str).unwrap_or_default().to_string(),
            None => anyhow::bail!("no session named {t:?} (and no such socket path)"),
        },
        None => match std::env::var("MARE_PEER_SOCKET") {
            Ok(s) if !s.is_empty() => s,
            _ => anyhow::bail!(
                "MARE_PEER_SOCKET is not set: run this from a tool or hook inside a mare session with its peer socket on, or pass --to"
            ),
        },
    };
    let mut body = text.join(" ");
    if body.trim().is_empty() {
        tokio::io::stdin().read_to_string(&mut body).await?;
    }
    if body.trim().is_empty() {
        anyhow::bail!("nothing to send");
    }
    let stream = <Ipc as IpcBackend>::connect(&socket).await.with_context(|| format!("connecting to {socket}"))?;
    let status = send_over_stream(stream, &socket, body, std::time::Duration::from_secs(30)).await?;
    crate::signals::write_stdout_line(&status)?;
    Ok(0)
}

async fn send_over_stream<S>(stream: S, socket: &str, body: String, timeout: std::time::Duration) -> Result<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, BufReader};
    let (r, mut w) = tokio::io::split(stream);
    let mut lines = BufReader::new(r).lines();
    let deadline = tokio::time::Instant::now() + timeout;

    // 1. Complete the `initialize` handshake before sending `peer.message`.
    let mut buffered_notifications = Vec::new();
    let _ = request_over_stream(
        &mut w,
        &mut lines,
        socket,
        deadline,
        timeout,
        &mut buffered_notifications,
        StreamRequest {
            id: 1,
            method: mare_protocol::methods::INITIALIZE,
            params: json!({ "protocol_version": mare_protocol::PROTOCOL_VERSION, "client": { "name": "mare peer send" } }),
            default_error: "initialize failed",
        },
    )
    .await?;

    // 2. Send `peer.message` and wait for its reply under the same overall deadline.
    let from = json!({
        "name": "mare peer send",
        "pid": std::process::id(),
        "cwd": std::env::current_dir().ok().map(|d| d.to_string_lossy().into_owned()),
        // the session this process was started from (the receiver labels it "a child process of
        // this session" when it matches its own)
        "session_id": std::env::var("MARE_SESSION_ID").ok().filter(|s| !s.is_empty()),
    });
    let response = request_over_stream(
        &mut w,
        &mut lines,
        socket,
        deadline,
        timeout,
        &mut buffered_notifications,
        StreamRequest {
            id: 2,
            method: mare_protocol::methods::PEER_MESSAGE,
            params: json!({ "text": body, "from": from }),
            default_error: "refused",
        },
    )
    .await?;
    let status = response.pointer("/result/status").and_then(J::as_str).unwrap_or("sent");
    if status == "held"
        && let Some(message_id) = response.pointer("/result/message_id").and_then(J::as_str)
    {
        if let Some(outcome) = check_buffered_message_status(&buffered_notifications, message_id, socket)? {
            return Ok(outcome);
        }
        loop {
            let line = match tokio::time::timeout_at(deadline, lines.next_line()).await {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) => anyhow::bail!("{socket} closed the connection before deciding held message"),
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => return Ok("held".to_string()),
            };
            let Ok(msg) = serde_json::from_str::<J>(&line) else { continue };
            if let Some(outcome) = check_message_status(&msg, message_id, socket)? {
                return Ok(outcome);
            }
        }
    }
    Ok(status.to_string())
}

fn check_buffered_message_status(messages: &[J], message_id: &str, socket: &str) -> Result<Option<String>> {
    for msg in messages {
        if let Some(outcome) = check_message_status(msg, message_id, socket)? {
            return Ok(Some(outcome));
        }
    }
    Ok(None)
}

fn check_message_status(msg: &J, message_id: &str, socket: &str) -> Result<Option<String>> {
    if msg.get("method").and_then(J::as_str) != Some(mare_protocol::methods::PEER_MESSAGE_STATUS) {
        return Ok(None);
    }
    let params = &msg["params"];
    if params.get("message_id").and_then(J::as_str) != Some(message_id) {
        return Ok(None);
    }
    match params.get("status").and_then(J::as_str) {
        Some("rejected") => {
            let reason = params.get("reason").and_then(J::as_str).filter(|s| !s.is_empty());
            match reason {
                Some(why) => anyhow::bail!("{socket}: message rejected ({why})"),
                None => anyhow::bail!("{socket}: message rejected"),
            }
        }
        Some(other) => Ok(Some(other.to_string())),
        None => Ok(None),
    }
}

struct StreamRequest<'a> {
    id: u64,
    method: &'a str,
    params: J,
    default_error: &'a str,
}

async fn request_over_stream<R>(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    lines: &mut tokio::io::Lines<R>,
    socket: &str,
    deadline: tokio::time::Instant,
    timeout: std::time::Duration,
    buffered_notifications: &mut Vec<J>,
    request: StreamRequest<'_>,
) -> Result<J>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncWriteExt;

    let timeout_err = || anyhow::anyhow!("no answer from {socket} within {}s", timeout.as_secs());
    let frame = json!({
        "jsonrpc": "2.0",
        "id": request.id,
        "method": request.method,
        "params": request.params,
    })
    .to_string()
        + "\n";
    tokio::time::timeout_at(deadline, writer.write_all(frame.as_bytes())).await.map_err(|_| timeout_err())??;
    tokio::time::timeout_at(deadline, writer.flush()).await.map_err(|_| timeout_err())??;

    loop {
        let line = tokio::time::timeout_at(deadline, lines.next_line())
            .await
            .map_err(|_| timeout_err())??
            .ok_or_else(|| anyhow::anyhow!("{socket} closed the connection"))?;
        let Ok(response) = serde_json::from_str::<J>(&line) else { continue };
        if response.get("id").and_then(J::as_u64) != Some(request.id) {
            if response.get("method").and_then(J::as_str) == Some(mare_protocol::methods::PEER_MESSAGE_STATUS) {
                buffered_notifications.push(response);
            }
            continue;
        }
        if let Some(error) = response.get("error") {
            anyhow::bail!("{socket}: {}", error.get("message").and_then(J::as_str).unwrap_or(request.default_error));
        }
        return Ok(response);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{admit_uid, send_over_stream};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// Peer socket rejects connections whose OS UID differs from this process's euid.
    #[test]
    fn admit_uid_accepts_matching_uid_and_refuses_mismatch() {
        assert_eq!(admit_uid(1000, 1000, Some(4242)), Some(Some(4242)));
        assert_eq!(admit_uid(1000, 1000, None), Some(None));
        assert_eq!(admit_uid(1001, 1000, Some(4242)), None);
        assert_eq!(admit_uid(0, 1000, Some(1)), None);

        let mut entry = serde_json::json!({ "plugins": { "a": 1 } });
        super::set_plugins(&mut entry, &serde_json::Map::new());
        assert!(entry.get("plugins").is_none());
        let mut published = serde_json::Map::new();
        published.insert("x".into(), serde_json::json!(true));
        super::set_plugins(&mut entry, &published);
        assert_eq!(entry["plugins"]["x"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn send_over_stream_enforces_overall_deadline_under_notifications() {
        let (client, server) = tokio::io::duplex(4096);
        let srv = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let mut lines = BufReader::new(r).lines();
            let _ = lines.next_line().await;
            let _ = w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n").await;
            let _ = w.flush().await;
            for _ in 0..40 {
                // sleep-ok: periodic notification stream simulating a busy peer session
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                if w.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"status/changed\",\"params\":{}}\n").await.is_err() {
                    break;
                }
                let _ = w.flush().await;
            }
        });
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(450),
            send_over_stream(client, "mock", "hello".into(), std::time::Duration::from_millis(120)),
        )
        .await;
        srv.abort();
        let err = res.expect("notifications must not reset the overall peer send deadline").unwrap_err();
        assert!(err.to_string().contains("no answer"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn send_over_stream_waits_for_initialize_before_sending_message() {
        let (client, server) = tokio::io::duplex(4096);
        let srv = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let mut lines = BufReader::new(r).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            assert!(first.contains("initialize"), "expected initialize first: {first}");
            // Reject pipelined peer.message arriving before initialize response is sent.
            let early = tokio::time::timeout(std::time::Duration::from_millis(60), lines.next_line()).await;
            if let Ok(Ok(Some(second))) = early {
                let _ = w
                    .write_all(
                        b"{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-32002,\"message\":\"not initialized\"}}\n",
                    )
                    .await;
                let _ = w.flush().await;
                panic!("peer.message was sent before initialize completed: {second}");
            }
            w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n").await.unwrap();
            w.flush().await.unwrap();
            let second = lines.next_line().await.unwrap().unwrap();
            assert!(second.contains("peer.message"), "expected peer.message second: {second}");
            w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"status\":\"delivered\"}}\n").await.unwrap();
            w.flush().await.unwrap();
        });
        let status = send_over_stream(client, "mock", "hello".into(), std::time::Duration::from_secs(2)).await.unwrap();
        assert_eq!(status, "delivered");
        srv.await.unwrap();
    }

    #[test]
    fn bound_socket_guard_unlinks_matching_inode_and_preserves_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("peer.sock");
        std::fs::write(&sock, b"a").unwrap();
        {
            let _guard = super::BoundSocketGuard::arm(sock.clone());
        }
        assert!(!sock.exists(), "armed guard must unlink its bound socket file");

        use std::os::unix::fs::MetadataExt;
        std::fs::write(&sock, b"b").unwrap();
        let orig_ino = std::fs::symlink_metadata(&sock).unwrap().ino();
        let guard = super::BoundSocketGuard::arm(sock.clone());
        let replacement = dir.path().join("replacement.sock");
        std::fs::write(&replacement, b"replacement").unwrap();
        std::fs::rename(&replacement, &sock).unwrap();
        assert_ne!(std::fs::symlink_metadata(&sock).unwrap().ino(), orig_ino);
        drop(guard);
        assert!(sock.exists(), "guard must not unlink a replaced socket with a different inode");

        let mut guard = super::BoundSocketGuard::arm(sock.clone());
        guard.disarm();
        drop(guard);
        assert!(sock.exists(), "disarmed guard must preserve socket file");
    }

    #[tokio::test]
    async fn send_over_stream_waits_for_held_message_status() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        for (terminal_status, detail, expect_ok) in
            [("rejected", Some("blocked by peer policy"), false), ("delivered", None, true)]
        {
            let (client, server) = tokio::io::duplex(4096);
            let server_task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(server);
                let mut lines = BufReader::new(r).lines();
                // 1. Handshake (`initialize`)
                let init_line = lines.next_line().await.unwrap().unwrap();
                let init_req: serde_json::Value = serde_json::from_str(&init_line).unwrap();
                let init_resp = serde_json::json!({ "jsonrpc": "2.0", "id": init_req["id"], "result": {} });
                w.write_all(format!("{init_resp}\n").as_bytes()).await.unwrap();
                w.flush().await.unwrap();

                // 2. `peer.message` -> `"held"`
                let msg_line = lines.next_line().await.unwrap().unwrap();
                let msg_req: serde_json::Value = serde_json::from_str(&msg_line).unwrap();
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": msg_req["id"],
                    "result": { "ok": true, "status": "held", "message_id": "m-42" }
                });
                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                let mut notif = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "peer.message_status",
                    "params": { "message_id": "m-42", "status": terminal_status }
                });
                if let Some(d) = detail {
                    notif["params"]["reason"] = serde_json::json!(d);
                }
                w.write_all(format!("{notif}\n").as_bytes()).await.unwrap();
                w.flush().await.unwrap();
                let _ = lines.next_line().await;
            });

            let res =
                super::send_over_stream(client, "mock-peer", "hello".to_owned(), std::time::Duration::from_secs(2))
                    .await;
            server_task.await.unwrap();
            if expect_ok {
                let status = res.unwrap_or_else(|e| panic!("expected delivery, got {e:#}"));
                assert_eq!(status, "delivered");
            } else {
                let err = res.expect_err("rejected held message must error");
                let msg = format!("{err:#}");
                assert!(msg.contains("rejected") && msg.contains("blocked by peer policy"), "got: {msg}");
            }
        }
    }
}
