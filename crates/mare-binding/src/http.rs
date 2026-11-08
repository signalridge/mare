//! `mare.http`: requests with streaming bodies and SSE iteration; a one-shot local
//! callback listener for OAuth logins.

use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use eventsource_stream::{Event, EventStreamError, Eventsource};
use futures_util::{Stream, StreamExt};
use mlua::{Lua, LuaSerdeExt, Table, UserData, UserDataMethods, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::task::opt_token;
use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;
type SseStream = Pin<Box<dyn Stream<Item = Result<Event, EventStreamError<reqwest::Error>>> + Send>>;

pub struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: AsyncMutex<Option<ByteStream>>,
    sse: AsyncMutex<Option<SseStream>>,
    cancel: Option<CancellationToken>,
}

async fn cancellable<T>(tok: &Option<CancellationToken>, f: impl std::future::Future<Output = T>) -> mlua::Result<T> {
    match tok {
        Some(t) => tokio::select! {
            v = f => Ok(v),
            _ = t.cancelled() => Err(rt_err("aborted")),
        },
        None => Ok(f.await),
    }
}

fn headers_table(lua: &Lua, h: &[(String, String)]) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    for (k, v) in h {
        t.set(k.as_str(), v.as_str())?;
    }
    Ok(t)
}

impl UserData for Response {
    fn add_fields<F: mlua::UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("status", |_, this| Ok(this.status));
        f.add_field_method_get("ok", |_, this| Ok((200..300).contains(&this.status)));
        f.add_field_method_get("headers", |lua, this| headers_table(lua, &this.headers));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // read() -> next body chunk | nil
        m.add_async_method("read", |lua, this, ()| async move {
            let mut g = this.body.lock().await;
            let Some(s) = g.as_mut() else { return Ok(Value::Nil) };
            match cancellable(&this.cancel, s.next()).await? {
                Some(Ok(b)) => Ok(Value::String(lua.create_string(&b)?)),
                Some(Err(e)) => Err(rt_err(e)),
                None => Ok(Value::Nil),
            }
        });
        // text() -> whole remaining body
        m.add_async_method("text", |lua, this, ()| async move {
            let mut g = this.body.lock().await;
            let mut out = Vec::new();
            if let Some(s) = g.as_mut() {
                while let Some(c) = cancellable(&this.cancel, s.next()).await? {
                    out.extend_from_slice(&c.map_err(rt_err)?);
                }
            }
            lua.create_string(&out)
        });
        m.add_async_method("json", |lua, this, ()| async move {
            let mut g = this.body.lock().await;
            let mut out = Vec::new();
            if let Some(s) = g.as_mut() {
                while let Some(c) = cancellable(&this.cancel, s.next()).await? {
                    out.extend_from_slice(&c.map_err(rt_err)?);
                }
            }
            let v: serde_json::Value = serde_json::from_slice(&out).map_err(rt_err)?;
            json_to_lua(&lua, &v)
        });
        // next_event() -> {event, data, id} | nil  (SSE)
        m.add_async_method("next_event", |lua, this, ()| async move {
            let mut sg = this.sse.lock().await;
            if sg.is_none() {
                let body = this.body.lock().await.take();
                if let Some(b) = body {
                    *sg = Some(Box::pin(b.eventsource()));
                } else {
                    return Ok(Value::Nil);
                }
            }
            let s = sg.as_mut().unwrap();
            match cancellable(&this.cancel, s.next()).await? {
                Some(Ok(ev)) => {
                    let t = lua.create_table()?;
                    t.set("event", if ev.event.is_empty() { "message".to_string() } else { ev.event })?;
                    t.set("data", ev.data)?;
                    if !ev.id.is_empty() {
                        t.set("id", ev.id)?;
                    }
                    Ok(Value::Table(t))
                }
                Some(Err(e)) => Err(rt_err(format!("stream error: {e}"))),
                None => Ok(Value::Nil),
            }
        });
        m.add_async_method("close", |_, this, ()| async move {
            this.body.lock().await.take();
            this.sse.lock().await.take();
            Ok(())
        });
    }
}

fn client() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(concat!("mare/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .build()
            .expect("http client")
    })
}

/// The parts of a request that every hop re-sends (redirects are followed by hand when the
/// network is restricted, so each hop can be re-authorized).
struct Parts {
    method: reqwest::Method,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Option<Duration>,
}

fn parts(lua: &Lua, opts: &Table) -> mlua::Result<Parts> {
    let method: String = opts.get::<Option<String>>("method")?.unwrap_or_else(|| "GET".into());
    let method = reqwest::Method::from_bytes(method.to_uppercase().as_bytes()).map_err(rt_err)?;
    let mut headers = vec![];
    if let Some(h) = opts.get::<Option<Table>>("headers")? {
        for p in h.pairs::<String, String>() {
            headers.push(p?);
        }
    }
    let mut body = None;
    if let Some(v) = opts.get::<Option<Value>>("json")? {
        let j = lua_to_json(lua, v)?;
        headers.push(("content-type".into(), "application/json".into()));
        body = Some(serde_json::to_vec(&j).map_err(rt_err)?);
    } else if let Some(f) = opts.get::<Option<Table>>("form")? {
        let mut pairs = vec![];
        for p in f.pairs::<String, String>() {
            pairs.push(p?);
        }
        headers.push(("content-type".into(), "application/x-www-form-urlencoded".into()));
        body = Some(url::form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish().into_bytes());
    } else if let Some(b) = opts.get::<Option<mlua::LuaString>>("body")? {
        body = Some(b.as_bytes().to_vec());
    }
    let timeout = opts.get::<Option<f64>>("timeout_ms")?.map(|ms| Duration::from_millis(ms as u64));
    Ok(Parts { method, headers, body, timeout })
}

fn builder(
    c: &reqwest::Client,
    p: &Parts,
    url: &str,
    method: reqwest::Method,
    body: bool,
    strip_credentials: bool,
) -> reqwest::RequestBuilder {
    let mut rb = c.request(method, url);
    for (k, v) in &p.headers {
        if strip_credentials
            && matches!(k.to_ascii_lowercase().as_str(), "authorization" | "cookie" | "proxy-authorization")
        {
            continue;
        }
        rb = rb.header(k, v);
    }
    if body && let Some(b) = &p.body {
        rb = rb.body(b.clone());
    }
    if let Some(t) = p.timeout {
        rb = rb.timeout(t);
    }
    rb
}

const MAX_REDIRECTS: usize = 10;

/// A tool call with a restricted network (SPEC §3.6 part 2.5): every hop — the first request and
/// each redirect — goes through the shared authorization layer ([`crate::netauth`]): host rules
/// and approval, DNS, private/loopback check on every resolved address; the connection is then
/// pinned to exactly the addresses that passed (`resolve_to_addrs`, no second lookup).
async fn send_authorized(
    lua: &Lua,
    a: &crate::exec_ctx::Active,
    np: &crate::netauth::NetPolicy,
    p: &Parts,
    url: &str,
    tok: &Option<CancellationToken>,
) -> mlua::Result<reqwest::Response> {
    let mut url = url::Url::parse(url).map_err(|e| rt_err(format!("invalid url {url}: {e}")))?;
    let mut method = p.method.clone();
    let mut with_body = true;
    let first_host = url.host_str().unwrap_or_default().to_string();
    for _ in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(rt_err(format!(
                "sandbox: unsupported URL scheme `{}` under a restricted network",
                url.scheme()
            )));
        }
        let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string();
        let port = url.port_or_known_default().unwrap_or(80);
        let addrs = match np.authorize(&host, port).await {
            Ok(a) => a,
            Err(reason) => return Err(crate::exec_ctx::deny_network(lua, a, &host, &reason)),
        };
        let client = reqwest::Client::builder()
            .user_agent(concat!("mare/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addrs)
            .build()
            .map_err(rt_err)?;
        // credentials never follow a cross-host redirect
        let rb = builder(&client, p, url.as_str(), method.clone(), with_body, host != first_host);
        let resp = cancellable(tok, rb.send()).await?.map_err(|e| rt_err(format!("request failed: {e}")))?;
        let status = resp.status();
        if !status.is_redirection() {
            return Ok(resp);
        }
        let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) else {
            return Ok(resp);
        };
        url = url.join(loc).map_err(|e| rt_err(format!("bad redirect location {loc}: {e}")))?;
        // 303 (and 301/302 for non-GET, as browsers do) switch to GET without a body
        if status == reqwest::StatusCode::SEE_OTHER
            || (matches!(status.as_u16(), 301 | 302)
                && method != reqwest::Method::GET
                && method != reqwest::Method::HEAD)
        {
            method = reqwest::Method::GET;
            with_body = false;
        }
    }
    Err(rt_err(format!("too many redirects (> {MAX_REDIRECTS})")))
}

/// request{url, method="GET", headers={}, body=string, json=table, form=table, timeout_ms, cancel}
/// -> Response (status/ok/headers fields; read/text/json/next_event methods). `authz` = the
/// calling tool's context when its network is restricted (checked per hop, pinned).
async fn request(lua: Lua, opts: Table, authz: Option<crate::exec_ctx::Active>) -> mlua::Result<Response> {
    let url: String = opts.get("url")?;
    let p = parts(&lua, &opts)?;
    let tok = opt_token(&Some(opts.clone()));
    let resp = match &authz {
        Some(a) => {
            let crate::ossandbox::Network::Proxy(np) = &a.policy.network else { unreachable!() };
            send_authorized(&lua, a, np, &p, &url, &tok).await?
        }
        None => {
            let rb = builder(client(), &p, &url, p.method.clone(), true, false);
            cancellable(&tok, rb.send()).await?.map_err(|e| rt_err(format!("request failed: {e}")))?
        }
    };
    let status = resp.status().as_u16();
    let headers = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_ascii_lowercase(), v.to_str().unwrap_or("").to_string()))
        .collect();
    Ok(Response {
        status,
        headers,
        body: AsyncMutex::new(Some(Box::pin(resp.bytes_stream()))),
        sse: AsyncMutex::new(None),
        cancel: tok,
    })
}

const OK_HTML: &str = "<!doctype html><html><body style=\"font-family:system-ui;padding:3em\"><h2>Login complete</h2><p>You can close this window and return to mare.</p></body></html>";

/// listen_once{port, path="/", host="127.0.0.1", timeout_ms} -> {path, query={...}} | nil, err
async fn listen_once(lua: Lua, opts: Table) -> mlua::Result<mlua::MultiValue> {
    let port: u16 = opts.get("port")?;
    let host: String = opts.get::<Option<String>>("host")?.unwrap_or_else(|| "127.0.0.1".into());
    let want_path: Option<String> = opts.get("path")?;
    let timeout = opts.get::<Option<f64>>("timeout_ms")?.unwrap_or(300_000.0);
    let tok = opt_token(&Some(opts.clone()));
    let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => return mare_shared::lua::nil_err(&lua, format!("cannot listen on {host}:{port}: {e}")),
    };
    let fut = async {
        loop {
            let (mut sock, _) = listener.accept().await?;
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await?;
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let target = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/").to_string();
            let parsed = url::Url::parse(&format!("http://localhost{target}")).ok();
            let path = parsed.as_ref().map(|u| u.path().to_string()).unwrap_or_default();
            if let Some(w) = &want_path
                && &path != w
            {
                let _ =
                    sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                continue;
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                OK_HTML.len(),
                OK_HTML
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let query: Vec<(String, String)> = parsed
                .map(|u| u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
                .unwrap_or_default();
            return Ok::<_, std::io::Error>((path, query));
        }
    };
    let res = tokio::time::timeout(Duration::from_millis(timeout as u64), cancellable(&tok, fut)).await;
    match res {
        Ok(Ok(Ok((path, query)))) => {
            let t = lua.create_table()?;
            t.set("path", path)?;
            let q = lua.create_table()?;
            for (k, v) in query {
                q.set(k, v)?;
            }
            t.set("query", q)?;
            Ok(mlua::MultiValue::from_vec(vec![Value::Table(t)]))
        }
        Ok(Ok(Err(e))) => mare_shared::lua::nil_err(&lua, e),
        Ok(Err(e)) => mare_shared::lua::nil_err(&lua, e),
        Err(_) => mare_shared::lua::nil_err(&lua, "timed out"),
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // inside a tool call with a restricted network, every hop is authorized and pinned by the
    // shared network layer (SPEC §3.6 part 2.5); outside tool calls / with an open network the
    // request goes out as asked. The context is captured before the first await.
    t.set(
        "request",
        lua.create_async_function(|lua, opts: Table| {
            let authz = crate::exec_ctx::active(&lua)
                .map(|a| a.filter(|a| matches!(a.policy.network, crate::ossandbox::Network::Proxy(_))));
            async move { request(lua, opts, authz?).await }
        })?,
    )?;
    t.set(
        "listen_once",
        lua.create_async_function(|lua, opts: Table| {
            let pre = crate::exec_ctx::check(&lua, "network", "localhost");
            async move {
                pre?;
                listen_once(lua, opts).await
            }
        })?,
    )?;
    t.set(
        "url_encode",
        lua.create_function(|_, s: String| Ok(url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>()))?,
    )?;
    // build_url(base, {k=v}) -> string
    t.set(
        "build_url",
        lua.create_function(|_, (base, q): (String, Option<Table>)| {
            let mut u = url::Url::parse(&base).map_err(rt_err)?;
            if let Some(q) = q {
                let mut pairs: Vec<(String, String)> = q.pairs::<String, String>().collect::<mlua::Result<_>>()?;
                pairs.sort();
                u.query_pairs_mut().extend_pairs(pairs);
            }
            Ok(u.to_string())
        })?,
    )?;
    mare.set("http", t)?;
    let _ = lua.null();
    let _ = LuaSerdeExt::null(lua);
    Ok(())
}
