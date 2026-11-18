// exec-ctx: not a tool entry (split from http.rs; gated by exec_ctx::check at http.rs:686)
use super::*;

const OK_HTML: &str = "<!doctype html><html><body style=\"font-family:system-ui;padding:3em\"><h2>Login complete</h2><p>You can close this window and return to mare.</p></body></html>";

/// listen_once{port | ports = {p1, p2, …}, path="/", host="127.0.0.1", timeout_ms, on_bound}
/// -> {path, query={...}, port} | nil, err. With `ports` the first free one is used (an OAuth
/// callback with a fallback port, Codex login/src/server.rs); `on_bound(port)` runs once it is
/// listening, before the first connection (so the caller can build the redirect URL).
pub(super) async fn listen_once(lua: Lua, opts: Table) -> mlua::Result<mlua::MultiValue> {
    let ports: Vec<u16> = match opts.get::<Option<Vec<u16>>>("ports")? {
        Some(p) if !p.is_empty() => p,
        _ => vec![opts.get("port")?],
    };
    let host: String = opts.get::<Option<String>>("host")?.unwrap_or_else(|| "127.0.0.1".into());
    let want_path: Option<String> = opts.get("path")?;
    let timeout = opts.get::<Option<f64>>("timeout_ms")?.unwrap_or(300_000.0);
    let on_bound: Option<mlua::Function> = opts.get("on_bound")?;
    let tok = opt_token(&Some(opts.clone()));
    let mut bound = None;
    let mut errors = vec![];
    for port in &ports {
        match tokio::net::TcpListener::bind((host.as_str(), *port)).await {
            Ok(l) => {
                bound = Some((l, *port));
                break;
            }
            Err(e) => errors.push(format!("{host}:{port}: {e}")),
        }
    }
    let Some((listener, port)) = bound else {
        return mare_shared::lua::nil_err(&lua, format!("cannot listen on {}", errors.join("; ")));
    };
    if let Some(f) = on_bound {
        f.call_async::<()>(port).await?;
    }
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
            t.set("port", port)?;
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
