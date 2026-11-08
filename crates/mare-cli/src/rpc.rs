//! Bidirectional RPC (`mare --rpc`, SPEC §5.8): JSON-RPC 2.0, one message per line on
//! stdin/stdout. Types and schema live in `mare-protocol`.
//!
//! * host → mare requests are handled concurrently (each in its own local task), so a long
//!   `prompt {wait: true}` never blocks the responses to mare's own callbacks;
//! * mare → host callbacks (`tool.call`, `hook.call`, `ui.*`) are JSON-RPC requests with ids
//!   `mare-<n>`; they time out after `callbackTimeoutMs` (default 30s) and fall back to the
//!   default behaviour (tool error, hook doesn't intervene, UI cancelled);
//! * everything the host registers (tools, hooks, UI forwarding) belongs to one connection ctx
//!   and is disposed when the connection closes;
//! * stdout carries protocol messages only — logs go to the log file.
//!
//! The same server also runs over a local socket for peer sessions (SPEC §5.11, see `peer.rs`):
//! [`serve`] takes any reader/writer pair. A socket connection is secondary — it never takes over
//! the session's UI (`ui.*` forwarding stays with the primary frontend) and `shutdown` only ends
//! that connection, not the session.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use mlua::{AnyUserData, Function, MultiValue, Table, Value};
use serde_json::{Value as J, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use mare_host::Host;
use mare_protocol::{self as proto, Message, RequestId, codes, methods};
use mare_shared::lua::{json_to_lua, lua_to_json};

type Pending = RefCell<HashMap<String, oneshot::Sender<Result<J, proto::RpcError>>>>;

/// One RPC connection (single-threaded: everything runs on the main LocalSet).
struct Conn {
    host: Arc<Host>,
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next_id: Cell<u64>,
    caps: RefCell<proto::ClientCapabilities>,
    timeout: Cell<Duration>,
    /// event filter (`events.subscribe`)
    include: RefCell<Option<Vec<String>>>,
    exclude: RefCell<Vec<String>>,
    /// connection ctx: owns host tools / hooks; disposed on disconnect
    ctx: AnyUserData,
    ctx_id: u64,
    /// original mare.ui functions while UI calls are forwarded to the host
    saved_ui: RefCell<Vec<(&'static str, Value)>>,
    shutdown: Cell<bool>,
    /// the host disconnected: new callbacks fail at once
    closed: Cell<bool>,
    /// the session's own frontend (stdio `--rpc`); peer socket connections are secondary
    primary: bool,
}

impl Conn {
    fn send(&self, m: &Message) {
        if let Ok(s) = serde_json::to_string(m) {
            let _ = self.out.send(s);
        }
    }

    fn notify(&self, method: &str, params: J) {
        self.send(&Message::notification(method, params));
    }

    /// Send a callback request to the host and wait (with the connection timeout). `None` on
    /// timeout, error, or when the host closed the connection.
    async fn call(&self, method: &str, params: J) -> Option<J> {
        if self.closed.get() {
            return None;
        }
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let id = format!("mare-{n}");
        let (tx, rx) = oneshot::channel();
        self.pending.borrow_mut().insert(id.clone(), tx);
        self.send(&Message::request(RequestId::String(id.clone()), method, params));
        let r = tokio::time::timeout(self.timeout.get(), rx).await;
        self.pending.borrow_mut().remove(&id);
        match r {
            Ok(Ok(Ok(v))) => Some(v),
            Ok(Ok(Err(e))) => {
                tracing::debug!("rpc callback {method} failed: {}", e.message);
                None
            }
            _ => {
                tracing::debug!("rpc callback {method} timed out");
                None
            }
        }
    }

    fn wants(&self, event: &str) -> bool {
        let m = |pat: &String| match pat.strip_suffix('*') {
            Some(prefix) => event.starts_with(prefix),
            None => pat == event,
        };
        if self.exclude.borrow().iter().any(m) {
            return false;
        }
        match &*self.include.borrow() {
            Some(inc) => inc.iter().any(m),
            None => true,
        }
    }
}

fn params<T: serde::de::DeserializeOwned + Default>(p: &Option<J>) -> Result<T, String> {
    match p {
        None | Some(J::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string()),
    }
}

fn params_req<T: serde::de::DeserializeOwned>(p: &Option<J>) -> Result<T, String> {
    serde_json::from_value(p.clone().unwrap_or(J::Null)).map_err(|e| e.to_string())
}

async fn call_service(host: &Host, service: &str, method: &str, args: Vec<J>) -> Result<J> {
    let lua = host.lua();
    let mut mv = MultiValue::new();
    for a in args {
        mv.push_back(json_to_lua(lua, &a)?);
    }
    let r = host.call_service(service, method, mv).await?;
    Ok(match r.into_iter().next() {
        Some(Value::Nil) | None => J::Null,
        Some(v) => lua_to_json(lua, v)?,
    })
}

fn ok() -> J {
    json!({ "ok": true })
}

/// Attachments → (extra prompt text for files, image blocks).
fn attachments(list: &[proto::Attachment], cwd: &std::path::Path) -> Result<(String, Vec<J>)> {
    let mut text = String::new();
    let mut images = vec![];
    for a in list {
        if let Some(data) = &a.data {
            images.push(
                json!({ "type": "image", "data": data, "mime": a.mime.clone().unwrap_or_else(|| "image/png".into()) }),
            );
            continue;
        }
        let Some(p) = &a.path else { continue };
        let path = if std::path::Path::new(p).is_absolute() { p.into() } else { cwd.join(p) };
        if mare_binding::image::is_image_path(&path) {
            let img = mare_binding::image::load_path(&path, 2000)?;
            images.push(json!({ "type": "image", "data": img.data, "mime": img.mime }));
        } else {
            let body = std::fs::read_to_string(&path)?;
            let _ = write!(text, "\n\n<file path=\"{p}\">\n{body}\n</file>");
        }
    }
    Ok((text, images))
}

/// Handle one host → mare request. Errors become JSON-RPC errors.
async fn handle(conn: &Rc<Conn>, method: &str, p: &Option<J>) -> Result<J, (i64, String)> {
    let host = &conn.host;
    let internal = |e: anyhow::Error| (codes::INTERNAL_ERROR, e.to_string());
    let invalid = |e: String| (codes::INVALID_PARAMS, e);
    match method {
        methods::INITIALIZE => {
            let ip: proto::InitializeParams = params(p).map_err(invalid)?;
            if let Some(v) = &ip.protocol_version
                && !proto::compatible(v)
            {
                return Err((
                    codes::UNSUPPORTED_VERSION,
                    format!("protocol {v} is not supported (server speaks {})", proto::PROTOCOL_VERSION),
                ));
            }
            conn.timeout
                .set(Duration::from_millis(ip.callback_timeout_ms.unwrap_or(proto::DEFAULT_CALLBACK_TIMEOUT_MS)));
            // a peer connection never takes over the session's UI
            let mut caps = ip.capabilities.clone();
            caps.ui &= conn.primary;
            if caps.ui {
                forward_ui(conn).map_err(|e| internal(e.into()))?;
            }
            *conn.caps.borrow_mut() = caps;
            let methods: Vec<String> = [
                methods::INITIALIZE,
                methods::SESSION_NEW,
                methods::SESSION_RESUME,
                methods::SESSION_FORK,
                methods::SESSION_LIST,
                methods::PROMPT,
                methods::STEER,
                methods::FOLLOW_UP,
                methods::ABORT,
                methods::OPTIONS_GET,
                methods::OPTIONS_SET,
                methods::COMMAND_RUN,
                methods::STATE_GET,
                methods::COMPACT,
                methods::SHUTDOWN,
                methods::EVENTS_SUBSCRIBE,
                methods::TOOLS_REGISTER,
                methods::HOOKS_SUBSCRIBE,
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            let r = proto::InitializeResult {
                protocol_version: proto::PROTOCOL_VERSION.into(),
                server: proto::ServerInfo { name: "mare".into(), version: env!("CARGO_PKG_VERSION").into() },
                capabilities: proto::ServerCapabilities { methods, callbacks: conn.caps.borrow().clone() },
            };
            Ok(serde_json::to_value(r).unwrap_or(J::Null))
        }
        methods::SESSION_NEW => {
            call_service(host, "session", "new", vec![]).await.map_err(internal)?;
            call_service(host, "session", "info", vec![]).await.map_err(internal)
        }
        methods::SESSION_RESUME => {
            let sp: proto::SessionResumeParams = params_req(p).map_err(invalid)?;
            let path = resolve_session(host, &sp.session).await.map_err(internal)?;
            call_service(host, "session", "load", vec![J::String(path)]).await.map_err(internal)?;
            call_service(host, "session", "info", vec![]).await.map_err(internal)
        }
        methods::SESSION_FORK => {
            let fp: proto::SessionForkParams = params(p).map_err(invalid)?;
            let args = match fp.before_entry {
                Some(id) => vec![J::String(id)],
                None => vec![J::Null, J::Bool(true)],
            };
            call_service(host, "session", "fork", args).await.map_err(internal)?;
            call_service(host, "session", "info", vec![]).await.map_err(internal)
        }
        methods::SESSION_LIST => {
            let lp: proto::SessionListParams = params(p).map_err(invalid)?;
            call_service(host, "session", "list", vec![J::Bool(lp.all)]).await.map_err(internal)
        }
        methods::PROMPT => {
            let pp: proto::PromptParams = params_req(p).map_err(invalid)?;
            let (extra, images) = attachments(&pp.attachments, &host.cwd).map_err(internal)?;
            let text = format!("{}{extra}", pp.text);
            if host.is_busy().await {
                host.follow_up(&text).await.map_err(internal)?;
                return Ok(
                    serde_json::to_value(proto::PromptResult { queued: true, ..Default::default() }).unwrap_or(J::Null)
                );
            }
            let opts = json!({ "images": images });
            if pp.wait {
                let r = host.prompt(&text, opts).await.map_err(internal)?;
                return Ok(json!({ "started": true, "queued": false, "result": r }));
            }
            let h = host.clone();
            tokio::task::spawn_local(async move {
                let _ = h.prompt(&text, opts).await;
            });
            Ok(json!({ "started": true, "queued": false }))
        }
        methods::STEER => {
            let tp: proto::TextParams = params_req(p).map_err(invalid)?;
            host.steer(&tp.text).await.map_err(internal)?;
            Ok(ok())
        }
        methods::FOLLOW_UP => {
            let tp: proto::TextParams = params_req(p).map_err(invalid)?;
            host.follow_up(&tp.text).await.map_err(internal)?;
            Ok(ok())
        }
        methods::ABORT => {
            host.abort().await.map_err(internal)?;
            Ok(ok())
        }
        methods::OPTIONS_GET => {
            let gp: proto::OptionsGetParams = params(p).map_err(invalid)?;
            options_get(host, gp.keys).await.map_err(internal)
        }
        methods::OPTIONS_SET => {
            let sp: proto::OptionsSetParams = params_req(p).map_err(invalid)?;
            options_set(host, sp.values).await.map_err(internal)?;
            Ok(ok())
        }
        methods::COMMAND_RUN => {
            let cp: proto::CommandRunParams = params_req(p).map_err(invalid)?;
            if !cp.text.starts_with('/') {
                return Err((codes::INVALID_PARAMS, "commands start with `/`".into()));
            }
            host.submit(&cp.text).await;
            Ok(ok())
        }
        methods::STATE_GET => Ok(host.state().await),
        methods::COMPACT => {
            let cp: proto::CompactParams = params(p).map_err(invalid)?;
            let r = call_service(host, "compact", "run", vec![cp.instructions.map(J::String).unwrap_or(J::Null)])
                .await
                .map_err(internal)?;
            Ok(json!({ "ok": !r.is_null() && r != J::Bool(false) }))
        }
        methods::SHUTDOWN => {
            conn.shutdown.set(true);
            Ok(ok())
        }
        methods::EVENTS_SUBSCRIBE => {
            let ep: proto::EventsSubscribeParams = params(p).map_err(invalid)?;
            *conn.include.borrow_mut() = ep.include;
            *conn.exclude.borrow_mut() = ep.exclude.unwrap_or_default();
            Ok(ok())
        }
        methods::TOOLS_REGISTER => {
            let tp: proto::ToolsRegisterParams = params_req(p).map_err(invalid)?;
            for t in tp.tools {
                register_tool(conn, t).await.map_err(|e| internal(e.into()))?;
            }
            Ok(ok())
        }
        methods::HOOKS_SUBSCRIBE => {
            let hp: proto::HooksSubscribeParams = params_req(p).map_err(invalid)?;
            for h in hp.hooks {
                subscribe_hook(conn, h).map_err(|e| internal(e.into()))?;
            }
            Ok(ok())
        }
        other => Err((codes::METHOD_NOT_FOUND, format!("unknown method `{other}`"))),
    }
}

/// A session path, or an id / id-prefix looked up in the session list.
async fn resolve_session(host: &Host, s: &str) -> Result<String> {
    if std::path::Path::new(s).is_file() {
        return Ok(s.to_string());
    }
    let list = call_service(host, "session", "list", vec![J::Bool(true)]).await?;
    for e in list.as_array().into_iter().flatten() {
        let id = e.get("id").or_else(|| e.pointer("/header/id")).and_then(|v| v.as_str()).unwrap_or("");
        let path = e.get("path").and_then(|v| v.as_str()).unwrap_or("");
        if !s.is_empty() && (id.starts_with(s) || path.contains(s)) {
            return Ok(path.to_string());
        }
    }
    anyhow::bail!("no session matches `{s}`")
}

async fn options_get(host: &Host, keys: Option<Vec<String>>) -> Result<J> {
    let lua = host.lua();
    let f: Function = lua
        .load(
            r#"
            local keys = ...
            local out = {}
            local o = rawget(mare, "o")
            local function get(k)
                if o then
                    local ok, v = pcall(function() return o[k] end)
                    if ok and v ~= nil then return v end
                end
                return mare.config[k]
            end
            if keys then
                for _, k in ipairs(keys) do out[k] = get(k) end
            else
                for k, v in pairs(mare.config) do
                    if type(v) ~= "table" or k == "theme" or k == "keys" then out[k] = v end
                end
                local llm = mare._rpc_llm
                if llm then
                    local m = llm:current()
                    out.model = m and m.ref or out.model
                    out.effort = llm:raw_effort()
                end
            end
            return out
        "#,
        )
        .set_name("=rpc/options.get")
        .into_function()?;
    let llm = host.service_table("llm");
    let mare: Table = lua.globals().get("mare")?;
    if let Some(l) = &llm {
        // a bound proxy-less helper: llm service methods take (impl, caller, ...)
        let wrapper = lua
            .load(
                r#"local impl = ...
                return { current = function() return impl.current(impl, nil) end,
                         raw_effort = function() return impl.raw_effort(impl, nil) end }"#,
            )
            .call::<Table>(l.clone())?;
        mare.raw_set("_rpc_llm", wrapper)?;
    }
    let keys = match keys {
        Some(k) => json_to_lua(lua, &json!(k))?,
        None => Value::Nil,
    };
    let v: Value = f.call_async(keys).await?;
    mare.raw_set("_rpc_llm", Value::Nil)?;
    Ok(lua_to_json(lua, v)?)
}

async fn options_set(host: &Host, values: serde_json::Map<String, J>) -> Result<()> {
    for (k, v) in values {
        match k.as_str() {
            // model / effort go through the llm service (validation, state.json, events)
            "model" => {
                call_service(host, "llm", "set_model", vec![v]).await?;
            }
            "effort" => {
                call_service(host, "llm", "set_effort", vec![v]).await?;
            }
            _ => {
                let lua = host.lua();
                let f: Function = lua
                    .load(
                        r#"local k, v = ...
                        local o = rawget(mare, "o")
                        if o then o[k] = v else mare.config[k] = v end"#,
                    )
                    .set_name("=rpc/options.set")
                    .into_function()?;
                f.call_async::<()>((k, json_to_lua(lua, &v)?)).await?;
            }
        }
    }
    Ok(())
}

/// Register a host tool through the tools service, owned by the connection ctx.
async fn register_tool(conn: &Rc<Conn>, t: proto::ToolSpec) -> mlua::Result<()> {
    let host = &conn.host;
    let lua = host.lua();
    let tools = host.service_table("tools").ok_or_else(|| mlua::Error::runtime("tools service not available"))?;
    let def = lua.create_table()?;
    def.set("description", t.description.clone())?;
    let schema =
        if t.parameters.is_null() { json!({ "type": "object", "properties": {} }) } else { t.parameters.clone() };
    def.set("parameters", json_to_lua(lua, &schema)?)?;
    def.set("readonly", t.readonly)?;
    if let Some(s) = &t.snippet {
        def.set("snippet", s.clone())?;
    }
    // the tools service enforces this; give the host its full callback window
    def.set("timeout_ms", conn.timeout.get().as_millis() as u64 + 5_000)?;
    let name = t.name.clone();
    let weak = Rc::downgrade(conn);
    let execute = lua.create_async_function(move |lua, (args, tctx): (Value, Option<Table>)| {
        let weak = weak.clone();
        let name = name.clone();
        async move {
            let Some(conn) = weak.upgrade() else {
                return err_result(&lua, "the RPC host disconnected");
            };
            if !conn.caps.borrow().tools {
                return err_result(&lua, "the RPC host does not handle tool callbacks (capabilities.tools)");
            }
            let n = conn.next_id.get();
            let call_id = format!("call-{n}");
            let params = serde_json::to_value(proto::ToolCallParams {
                name: name.clone(),
                call_id,
                arguments: lua_to_json(&lua, args)?,
            })
            .unwrap_or(J::Null);
            // abort (Esc / `abort`) cancels the wait
            let token = tctx
                .as_ref()
                .and_then(|t| t.get::<Option<AnyUserData>>("cancel").ok().flatten())
                .and_then(|ud| ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()));
            let res = match token {
                Some(tok) => tokio::select! {
                    r = conn.call(methods::TOOL_CALL, params) => r,
                    _ = tok.cancelled() => return err_result(&lua, "aborted"),
                },
                None => conn.call(methods::TOOL_CALL, params).await,
            };
            let Some(v) = res else {
                return err_result(&lua, &format!("host tool `{name}` did not respond"));
            };
            let r: proto::ToolCallResult = serde_json::from_value(v).unwrap_or_default();
            let out = lua.create_table()?;
            match r.content {
                J::String(s) => out.set("content", s)?,
                J::Null => out.set("content", "")?,
                other => out.set("content", json_to_lua(&lua, &other)?)?,
            }
            out.set("is_error", r.is_error)?;
            Ok(out)
        }
    })?;
    def.set("execute", execute)?;
    // runs in the host process: not confined by the local sandbox (SPEC §3.6) — declared so
    // the permissions layer requires approval under safe/auto and says so
    def.set("unconfined", true)?;
    def.set("side_effect", if t.readonly { "read" } else { "external" })?;
    let register: Function = tools.get("register")?;
    register.call_async::<()>((tools, conn.ctx.clone(), t.name, def)).await
}

fn err_result(lua: &mlua::Lua, msg: &str) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("content", msg)?;
    t.set("is_error", true)?;
    Ok(t)
}

/// Kernel events dispatched with `policy` (fail-closed) — see SPEC §3.6.
const POLICY_EVENTS: &[&str] = &["tool/before", "tool/approval"];

/// Subscribe a host hook as a kernel listener on the connection ctx.
fn subscribe_hook(conn: &Rc<Conn>, h: proto::HookSpec) -> mlua::Result<()> {
    let lua = conn.host.lua();
    let weak = Rc::downgrade(conn);
    let event = h.event.clone();
    // security events are fail-closed whatever mode the host asked for (SPEC §3.6)
    let policy = h.mode == proto::HookMode::Policy || POLICY_EVENTS.contains(&h.event.as_str());
    let mode = if policy { proto::HookMode::Policy } else { h.mode };
    let f = lua.create_async_function(move |lua, args: MultiValue| {
        let weak = weak.clone();
        let event = event.clone();
        async move {
            let deny = |lua: &mlua::Lua, why: &str| -> mlua::Result<Value> {
                let t = lua.create_table()?;
                t.set("decision", "deny")?;
                t.set("reason", format!("RPC host hook: {why}"))?;
                Ok(Value::Table(t))
            };
            let Some(conn) = weak.upgrade() else {
                return if policy { deny(&lua, "disconnected") } else { Ok(Value::Nil) };
            };
            if !conn.caps.borrow().hooks {
                return Ok(Value::Nil); // undeclared capability: don't intervene
            }
            let mut jargs = vec![];
            for a in args {
                jargs.push(lua_to_json(&lua, a).unwrap_or(J::Null));
            }
            let params = serde_json::to_value(proto::HookCallParams { event, mode, args: jargs }).unwrap_or(J::Null);
            let Some(v) = conn.call(methods::HOOK_CALL, params).await else {
                // timeout / disconnect / error reply
                return if policy { deny(&lua, "no answer (timeout or disconnect)") } else { Ok(Value::Nil) };
            };
            let r: proto::HookCallResult = match serde_json::from_value(v) {
                Ok(r) => r,
                Err(e) if policy => return deny(&lua, &format!("invalid answer: {e}")),
                Err(_) => proto::HookCallResult::default(),
            };
            match (mode, r.value) {
                (proto::HookMode::Policy, None | Some(J::Null)) => Ok(Value::Nil),
                (proto::HookMode::Emit, _) | (_, None) | (_, Some(J::Null)) => Ok(Value::Nil),
                (_, Some(v)) => json_to_lua(&lua, &v),
            }
        }
    })?;
    conn.host.kernel.on(conn.ctx_id, &h.event, f, h.priority)?;
    Ok(())
}

/// Forward mare.ui.select / input / confirm / notify to the host (restored on disconnect).
fn forward_ui(conn: &Rc<Conn>) -> mlua::Result<()> {
    if !conn.saved_ui.borrow().is_empty() {
        return Ok(());
    }
    let lua = conn.host.lua();
    let ui: Table = lua.globals().get::<Table>("mare")?.get("ui")?;
    for k in ["select", "input", "confirm", "notify"] {
        conn.saved_ui.borrow_mut().push((k, ui.get::<Value>(k)?));
    }
    let w = Rc::downgrade(conn);
    ui.set(
        "select",
        lua.create_async_function(move |_, t: Table| {
            let w = w.clone();
            async move {
                let Some(conn) = w.upgrade() else { return Ok(None) };
                let mut items = vec![];
                if let Some(list) = t.get::<Option<Table>>("items")? {
                    for v in list.sequence_values::<Value>() {
                        match v? {
                            Value::String(s) => {
                                items.push(proto::UiSelectItem { label: s.to_str()?.to_string(), detail: None })
                            }
                            Value::Table(it) => items.push(proto::UiSelectItem {
                                label: it.get::<Option<String>>("label")?.unwrap_or_default(),
                                detail: it.get("detail")?,
                            }),
                            _ => {}
                        }
                    }
                }
                let params = proto::UiSelectParams {
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    items,
                    selected: t.get::<Option<usize>>("selected")?.unwrap_or(1).saturating_sub(1),
                };
                let r = conn.call(methods::UI_SELECT, serde_json::to_value(params).unwrap_or(J::Null)).await;
                let r: proto::UiSelectResult = r.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                Ok(r.index.map(|i| i + 1))
            }
        })?,
    )?;
    let w = Rc::downgrade(conn);
    ui.set(
        "input",
        lua.create_async_function(move |_, t: Table| {
            let w = w.clone();
            async move {
                let Some(conn) = w.upgrade() else { return Ok(None) };
                let params = proto::UiInputParams {
                    title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                    placeholder: t.get::<Option<String>>("placeholder")?.unwrap_or_default(),
                    secret: t.get::<Option<bool>>("secret")?.unwrap_or(false),
                };
                let r = conn.call(methods::UI_INPUT, serde_json::to_value(params).unwrap_or(J::Null)).await;
                let r: proto::UiInputResult = r.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                Ok(r.text)
            }
        })?,
    )?;
    let w = Rc::downgrade(conn);
    ui.set(
        "confirm",
        lua.create_async_function(move |_, (prompt, default): (String, Option<bool>)| {
            let w = w.clone();
            async move {
                let Some(conn) = w.upgrade() else { return Ok(false) };
                let params = proto::UiConfirmParams { prompt, default };
                let r = conn.call(methods::UI_CONFIRM, serde_json::to_value(params).unwrap_or(J::Null)).await;
                let r: proto::UiConfirmResult = r.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                Ok(r.confirmed)
            }
        })?,
    )?;
    let w = Rc::downgrade(conn);
    ui.set(
        "notify",
        lua.create_function(move |_, (text, level): (String, Option<String>)| {
            if let Some(conn) = w.upgrade() {
                conn.notify(
                    methods::UI_NOTIFY,
                    serde_json::to_value(proto::UiNotifyParams { text, level }).unwrap_or(J::Null),
                );
            }
            Ok(())
        })?,
    )?;
    Ok(())
}

fn restore_ui(conn: &Conn) {
    let saved = std::mem::take(&mut *conn.saved_ui.borrow_mut());
    if saved.is_empty() {
        return;
    }
    if let Ok(ui) = conn.host.lua().globals().get::<Table>("mare").and_then(|m| m.get::<Table>("ui")) {
        for (k, v) in saved {
            let _ = ui.set(k, v);
        }
    }
}

pub async fn run(host: Arc<Host>) -> Result<i32> {
    // with --peer the stdio session is also reachable over its socket (SPEC §5.11)
    serve(host, tokio::io::stdin(), tokio::io::stdout(), true, crate::signals::terminate()).await;
    Ok(0)
}

/// Serve one RPC connection until the peer closes it (or `stop` resolves, e.g. on SIGTERM).
/// `primary`: the session's own frontend — it may forward UI, and when it ends the session ends.
pub async fn serve<R, W>(
    host: Arc<Host>,
    reader: R,
    writer: W,
    primary: bool,
    stop: impl std::future::Future<Output = ()>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // single writer: protocol messages only
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut w = writer;
        while let Some(line) = out_rx.recv().await {
            if w.write_all(line.as_bytes()).await.is_err() || w.write_all(b"\n").await.is_err() {
                break;
            }
            let _ = w.flush().await;
        }
    });

    let Ok(ctx) = mare_kernel::root_ctx(&host.kernel) else { return };
    let Ok(ctx_id) = ctx.borrow::<mare_kernel::Ctx>().map(|c| c.id) else { return };
    let conn = Rc::new(Conn {
        host: host.clone(),
        out: out_tx.clone(),
        pending: RefCell::new(HashMap::new()),
        next_id: Cell::new(1),
        caps: RefCell::new(proto::ClientCapabilities::default()),
        timeout: Cell::new(Duration::from_millis(proto::DEFAULT_CALLBACK_TIMEOUT_MS)),
        include: RefCell::new(None),
        exclude: RefCell::new(vec![]),
        ctx,
        ctx_id,
        saved_ui: RefCell::new(vec![]),
        shutdown: Cell::new(false),
        closed: Cell::new(false),
        primary,
    });

    // event stream → `event` notifications (same shape as `mare -p --json`)
    let (tap_tx, mut tap_rx) = mpsc::unbounded_channel();
    host.kernel.add_tap(tap_tx);
    let ev_conn = conn.clone();
    let events = tokio::task::spawn_local(async move {
        while let Some(ev) = tap_rx.recv().await {
            if ev.name == methods::STATUS_CHANGED {
                ev_conn.notify(methods::STATUS_CHANGED, ev.payload.clone());
            }
            if ev_conn.wants(&ev.name) {
                ev_conn.notify(methods::EVENT, json!({ "type": ev.name, "data": ev.payload }));
            }
        }
    });

    let mut lines = BufReader::new(reader).lines();
    let term = stop;
    tokio::pin!(term);
    let mut signaled = false;
    loop {
        let line = tokio::select! {
            r = lines.next_line() => match r {
                Ok(Some(l)) => l,
                _ => break,
            },
            _ = &mut term => {
                signaled = true;
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Message = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(e) => {
                conn.send(&Message::error(None, codes::PARSE_ERROR, format!("parse error: {e}")));
                continue;
            }
        };
        match (msg.method.clone(), msg.id.clone()) {
            // response to one of our callbacks
            (None, Some(id)) => {
                let key = match &id {
                    RequestId::String(s) => s.clone(),
                    RequestId::Number(n) => n.to_string(),
                };
                if let Some(tx) = conn.pending.borrow_mut().remove(&key) {
                    let _ = tx.send(match msg.error {
                        Some(e) => Err(e),
                        None => Ok(msg.result.unwrap_or(J::Null)),
                    });
                }
            }
            // request: handled concurrently so callbacks can be answered meanwhile
            (Some(method), Some(id)) => {
                let c = conn.clone();
                let params = msg.params.clone();
                tokio::task::spawn_local(async move {
                    let reply = match handle(&c, &method, &params).await {
                        Ok(v) => Message::response(id, v),
                        Err((code, m)) => Message::error(Some(id), code, m),
                    };
                    c.send(&reply);
                });
            }
            // notification from the host: nothing defined yet (ignored, forward compatible)
            (Some(_), None) => {}
            (None, None) => {
                conn.send(&Message::error(None, codes::INVALID_REQUEST, "neither a request nor a response"));
            }
        }
        if conn.shutdown.get() {
            break;
        }
        // let spawned handlers run (e.g. shutdown) before reading the next line
        tokio::task::yield_now().await;
        if conn.shutdown.get() {
            break;
        }
    }

    // callbacks still waiting on the host fail now (policy hooks deny, tools error, UI cancels:
    // SPEC §3.6) — the running turn must not wait for a host that is gone
    let fail_pending = |conn: &Rc<Conn>| {
        for (_, tx) in conn.pending.borrow_mut().drain() {
            let _ = tx.send(Err(proto::RpcError {
                code: codes::INTERNAL_ERROR,
                message: "disconnected".into(),
                data: None,
            }));
        }
    };
    conn.closed.set(true);
    fail_pending(&conn);
    // disconnect / shutdown: the primary frontend finishes a running turn first; a peer
    // connection just leaves (the session keeps running)
    if primary {
        if signaled {
            let _ = host.abort().await;
        } else if !conn.shutdown.get() {
            while host.is_busy().await {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        } else if host.is_busy().await {
            let _ = host.abort().await;
        }
    }
    fail_pending(&conn);
    restore_ui(&conn);
    host.kernel.dispose_ctx(conn.ctx_id).await;
    events.abort();
    if primary {
        host.shutdown().await;
    }
    drop(conn);
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_millis(500), writer).await;
}
