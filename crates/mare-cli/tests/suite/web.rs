//! Public web provider registry: selection, disposal, inflight cancellation, tools, and RPC parity.
use std::io::BufReader;
use std::process::Stdio;

use serde_json::json;

use crate::common::*;

#[tokio::test]
async fn web_service_contract_runs_in_child_headless_and_rpc_hosts() {
    local(async {
        for mode in [mare_shared::ui::Mode::Child, mare_shared::ui::Mode::Print, mare_shared::ui::Mode::Rpc] {
            let env = TestEnv::new().await;
            let mut builder =
                env.host().no_session().config(json!({"plugins": {"web-fetch-http": {"enabled": false}}}));
            builder.opts.mode = mode;
            let h = builder.build().await;
            expose(&h);
            let (value, removed): (String, bool) = eval(
                &h,
                r#"
                local dispose = C.cordis:get('web'):register_fetch({
                    id = "contract",
                    fetch = function(request, context)
                        assert(context.cancel and not context.cancel:is_cancelled())
                        return { requested_url = request.url, content = mare.mode }
                    end,
                })
                local result = C.cordis:get('web'):fetch({ url = "https://example.test" }, { cancel = mare.task.token() })
                dispose(); dispose()
                return result.content, C.cordis:get('web'):selection("fetch").reason == "unavailable"
            "#,
            )
            .await;
            assert_eq!(value, mode.as_str());
            assert!(removed);
            h.shutdown().await;
        }
    })
    .await
}

#[tokio::test]
async fn web_queries_deduplicate_run_concurrently_and_merge_fairly() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({"plugins": {"web": {"search_max_results": 3}}}))
            .build()
            .await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local queries, running = {}, 0
            local both_tx, both_rx = mare.task.channel()
            local dispose = C.cordis:get('web'):register_search({
                id = "fixture",
                search = function(req, call)
                    local q = req.queries[1]
                    queries[#queries + 1] = q
                    running = running + 1
                    if q == "fail" then error("query failed") end
                    if q == "slow" then call.cancel:wait(); return { sources = {} } end
                    if running == 2 then
                        both_tx:send(true)
                        both_tx:send(true)
                    end
                    both_rx:recv()
                    return { content = q, sources = {{ url = q .. "1" }, { url = "shared" }, { url = q .. "3" }} }
                end,
            })
            local r = C.cordis:get('web'):search({ queries = { "a", "b", "a" } }, { cancel = mare.task.token() })
            assert(#queries == 2 and #r.sources == 3 and r.truncated)
            assert(r.sources[1].url == "a1" and r.sources[2].url == "b1" and r.sources[3].url == "shared")
            local ok, err = pcall(function() C.cordis:get('web'):search({ queries = { "slow", "fail" } }, { cancel = mare.task.token() }) end)
            assert(not ok and tostring(err):find("query failed", 1, true), tostring(err))
            dispose()
            return true
        "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn web_registry_selects_at_execution_and_revokes_inflight_calls() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.config_dir().join("plugins/web-probe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r#"return {
 name="web-probe",inject={"web","tools"}, apply=function(ctx)
  ctx:on("doctor",function(checks)
   local function check()
    assert(ctx.web:selection("fetch").reason=="unavailable")
    local events=0
    ctx:on("web/providers-changed",function() events=events+1 end)
    local dispose=ctx.web:register_fetch({id="one",fetch=function(req) return {requested_url=req.url,content="one"} end})
    assert(not pcall(function() ctx.web:register_fetch({id="one",fetch=function() end}) end))
    local t={cancel=mare.task.token()}
    assert(ctx.web:fetch({url="test"},t).content=="one")
    local second=ctx.web:register_fetch({id="two",fetch=function() return {} end})
    assert(ctx.web:selection("fetch").reason=="ambiguous")
    assert(not pcall(function() ctx.web:fetch({url="test"},t) end))
    second();second()
    assert(ctx.web:selection("fetch").id=="one")
    dispose()
    local ready_tx,ready_rx=mare.task.channel()
    local slow_dispose=ctx.web:register_fetch({id="slow",fetch=function(_,call)
     ready_tx:send(true);call.cancel:wait();error("backend cancelled during removal")
    end})
    local hold_tx, hold_rx = mare.task.channel()
    local winner, message=mare.task.select(function()
     local ok,err=pcall(function() ctx.web:fetch({url="test"},t) end)
     assert(not ok and tostring(err):find("WEB_PROVIDER_REMOVED",1,true),tostring(err))
     return "removed"
    end,function() ready_rx:recv();slow_dispose();hold_rx:recv() end)
    hold_tx:send(true)
    assert(winner==1 and message=="removed")
    assert(events==6,tostring(events))
   end
   local ok,err=pcall(check)
   checks[#checks+1]={name="web registry contracts",ok=ok,detail=tostring(err or "passed")}
  end)
 end}"#,
        )
        .unwrap();
        let h = env
            .host()
            .user_plugins()
            .no_session()
            .config(json!({"plugins": {"web-fetch-http": {"enabled": false}}}))
            .build()
            .await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local checks={}
            C.cordis:get("bus"):emit("doctor",checks)
            for _,c in ipairs(checks) do if c.name=="web registry contracts" then assert(c.ok,c.detail);return true end end
            error("missing web check")
        "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn web_configured_selection_and_backend_reload_are_explicit() {
    local(async {
        let env = TestEnv::new().await;
        let dir = env.config_dir().join("plugins/web-choice");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r#"return {
 name="web-choice",inject={"web"},apply=function(ctx)
  assert(ctx.web:selection("fetch").reason=="configured_missing")
  local ready=false
  ctx.web:register_fetch({id="chosen",available=function() return ready end,fetch=function() return {content="chosen"} end})
  ctx.web:register_fetch({id="other",fetch=function() return {content="wrong"} end})
  assert(ctx.web:selection("fetch").reason=="configured_unavailable")
  ready=true
  assert(ctx.web:selection("fetch").id=="chosen")
 end}"#,
        )
        .unwrap();
        let h = env
            .host()
            .user_plugins()
            .no_session()
            .config(json!({"plugins": {"web": {"fetch_provider": "chosen", "web_search": "disabled"}}}))
            .build()
            .await;
        global(&h, "W", h.service_table("web").unwrap());
        let id: String = eval(&h, "return assert(W:selection('fetch').id)").await;
        assert_eq!(id, "chosen");
        h.kernel.reload(Some("web-choice")).await.unwrap();
        let (count, search): (usize, String) =
            eval(&h, "return #W:providers('fetch'), W:selection('search').reason").await;
        assert_eq!(count, 3);
        assert_eq!(search, "disabled");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn web_remote_backend_refused_inside_sandbox_execution() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({"plugins": {"web": {"fetch_provider": "remote"}}}))
            .build()
            .await;
        expose(&h);
        let (ok, err): (bool, String) = eval(
            &h,
            r#"
            C.cordis:get('web'):register_fetch({
                id = "remote",
                unconfined = true,
                fetch = function() error("must not run inside sandbox") end,
            })
            return mare.exec.run({ sandbox = { level = "workspace-write", network = false } }, function()
                local ok, err = pcall(function() return C.cordis:get('web'):fetch({ url = "https://example.test" }, { cancel = mare.task.token() }) end)
                return ok, tostring(err)
            end)
        "#,
        )
        .await;
        assert!(!ok && err.contains("WEB_UNCONFINED_DENIED"), "{err}");
        h.shutdown().await;
    })
    .await
}

#[test]
fn web_rpc_providers_selection_register_call_unregister_and_cancel() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(home.path().join("config/init.lua"), r#"mare.plugin("web-fetch-http", { enabled = false })"#)
        .unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--no-session", "--yolo", "--rpc"])
        .env("MARE_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = rpc.call("initialize", json!({ "capabilities": { "web": true } }), |_| json!(null));
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in ["web.providers", "web.search", "web.fetch", "web.selection", "web.register", "web.unregister"] {
        assert!(methods.iter().any(|v| v == m), "missing {m}: {methods:?}");
    }
    assert_eq!(init["result"]["capabilities"]["callbacks"]["web"], true);

    assert_eq!(rpc.call("web.providers", json!({ "kind": "fetch" }), |_| json!(null))["result"], json!([]));
    assert_eq!(
        rpc.call("web.selection", json!({ "kind": "fetch" }), |_| json!(null))["result"]["reason"],
        "unavailable"
    );

    assert_eq!(
        rpc.call("web.register", json!({ "kind": "fetch", "id": "rpc-fetch" }), |_| json!(null))["result"]["ok"],
        true
    );
    assert_eq!(
        rpc.call("web.register", json!({ "kind": "search", "id": "rpc-search" }), |_| json!(null))["result"]["ok"],
        true
    );

    let providers = rpc.call("web.providers", json!({ "kind": "fetch" }), |_| json!(null))["result"].clone();
    assert_eq!(providers, json!([{ "id": "rpc-fetch", "available": true, "unconfined": true }]));
    assert_eq!(rpc.call("web.selection", json!({ "kind": "fetch" }), |_| json!(null))["result"]["id"], "rpc-fetch");

    let fetched = rpc.call("web.fetch", json!({ "url": "https://example.test/page" }), |req| {
        assert_eq!(req["method"], "web.call");
        assert_eq!(req["params"]["kind"], "fetch");
        assert_eq!(req["params"]["id"], "rpc-fetch");
        json!({
            "requested_url": req["params"]["request"]["url"],
            "url": "https://example.test/final",
            "status": 200,
            "content": "hello from rpc"
        })
    });
    assert_eq!(fetched["result"]["content"], "hello from rpc");
    assert_eq!(fetched["result"]["url"], "https://example.test/final");

    let searched = rpc.call("web.search", json!({ "queries": ["rust", "lua"] }), |req| {
        assert_eq!(req["method"], "web.call");
        let q = req["params"]["request"]["queries"][0].as_str().unwrap();
        json!({ "sources": [{ "url": format!("https://example.test/{q}"), "title": q }] })
    });
    assert_eq!(searched["result"]["sources"].as_array().unwrap().len(), 2);

    // $/cancelRequest aborts an inflight web.fetch and cancels the pending web.call callback.
    let slow_id = rpc.request("web.fetch", json!({ "url": "https://example.test/slow" }));
    let cb_id = loop {
        let msg = rpc.read();
        if msg["method"] == "web.call" {
            break msg["id"].clone();
        }
    };
    rpc.notify("$/cancelRequest", json!({ "id": slow_id }));
    let mut saw_cancel_cb = false;
    let cancel_reply = loop {
        let msg = rpc.read();
        if msg["method"] == "$/cancelRequest" && msg["params"]["id"] == cb_id {
            saw_cancel_cb = true;
        } else if msg["id"] == slow_id {
            break msg;
        }
    };
    assert!(saw_cancel_cb, "expected $/cancelRequest for callback {cb_id}");
    assert!(cancel_reply["error"]["message"].as_str().is_some_and(|m| m.contains("WEB_CANCELLED")), "{cancel_reply}");

    assert_eq!(
        rpc.call("web.unregister", json!({ "kind": "fetch", "id": "rpc-fetch" }), |_| json!(null))["result"]["ok"],
        true
    );
    assert_eq!(rpc.call("web.providers", json!({ "kind": "fetch" }), |_| json!(null))["result"], json!([]));

    assert_eq!(rpc.call("shutdown", json!({}), |_| json!(null))["result"]["ok"], true);
    drop(rpc);
    assert!(child.wait().unwrap().success());
}

fn resp_with(status: u16, content_type: &str, body: impl Into<String>) -> Resp {
    let mut r = Resp::status(status, body);
    r.headers = vec![("content-type".into(), content_type.into())];
    r
}

#[tokio::test]
async fn web_builtin_http_text_is_available_without_extras_and_extracts_content() {
    local(async {
        let server = MockServer::start().await;
        server.route("/plain", vec![resp_with(200, "text/plain; charset=utf-8", "hello 世界")]);
        server.route(
            "/html",
            vec![resp_with(
                200,
                "text/html; charset=utf-8",
                "<h1>Title</h1><script>secret</script><p hidden>hidden-p</p><p>visible</p><table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
            )],
        );
        server.route("/binary", vec![resp_with(200, "application/octet-stream", "binary")]);
        server.route("/not-found", vec![resp_with(404, "text/plain", "nope")]);
        server.route("/long", vec![resp_with(200, "text/plain", "x".repeat(500))]);

        let env = TestEnv::new().await;
        let h = env
            .host()
            .no_session()
            .config(json!({"plugins": {"web-fetch-http": {"max_output_bytes": 100}}}))
            .build()
            .await;
        expose(&h);
        global(&h, "BASE", server.base.clone());
        let (sel_id, plain_content, html_content, bin_err, nf_err, long_len, long_trunc): (
            String,
            String,
            String,
            String,
            String,
            usize,
            bool,
        ) = eval(
            &h,
            r#"
            local sel = C.cordis:get('web'):selection("fetch")
            local tok = { cancel = mare.task.token() }
            local plain = C.cordis:get('web'):fetch({ url = BASE .. "/plain" }, tok)
            local html = C.cordis:get('web'):fetch({ url = BASE .. "/html" }, tok)
            local ok_bin, err_bin = pcall(function() return C.cordis:get('web'):fetch({ url = BASE .. "/binary" }, tok) end)
            assert(not ok_bin)
            local ok_nf, err_nf = pcall(function() return C.cordis:get('web'):fetch({ url = BASE .. "/not-found" }, tok) end)
            assert(not ok_nf)
            local long = C.cordis:get('web'):fetch({ url = BASE .. "/long" }, tok)
            return sel.id or tostring(sel.reason), plain.content, html.content, tostring(err_bin), tostring(err_nf), #long.content, long.truncated == true
        "#,
        )
        .await;
        assert_eq!(sel_id, "http-text");
        assert_eq!(plain_content, "hello 世界");
        assert!(html_content.contains("Title") && html_content.contains("visible"), "{html_content}");
        assert!(html_content.contains("| A | B |") && html_content.contains("| 1 | 2 |"), "{html_content}");
        assert!(!html_content.contains("secret") && !html_content.contains("hidden-p"), "{html_content}");
        assert!(bin_err.contains("WEB_UNSUPPORTED_CONTENT_TYPE"), "{bin_err}");
        assert!(nf_err.contains("WEB_HTTP_STATUS"), "{nf_err}");
        assert_eq!(long_len, 100);
        assert!(long_trunc);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn web_builtin_http_text_respects_netauth_ssrf_and_offline_guard() {
    local(async {
        let server = MockServer::start().await;
        server.route("/plain", vec![resp_with(200, "text/plain; charset=utf-8", "loopback-ok")]);

        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "BASE", server.base.clone());
        let (ok_priv, err_priv, ok_fake, err_fake, ok_allow, allow_content): (
            bool,
            String,
            bool,
            String,
            bool,
            String,
        ) = eval(
            &h,
            r#"
                local tok = { cancel = mare.task.token() }
                local ok1, err1 = mare.exec.run(
                    { sandbox = { level = "workspace-write", network = { allow = { "127.0.0.1" } } } },
                    function()
                        return pcall(function()
                            return C.cordis:get('web'):fetch({ url = BASE .. "/plain" }, tok)
                        end)
                    end
                )
                local ok2, err2 = mare.exec.run(
                    { sandbox = { level = "workspace-write", network = { allow = { "198.18.0.5" } } } },
                    function()
                        return pcall(function()
                            return C.cordis:get('web'):fetch({ url = "http://198.18.0.5/plain" }, tok)
                        end)
                    end
                )
                local ok3, res3 = mare.exec.run(
                    { sandbox = { level = "workspace-write", network = { allow = { "127.0.0.1" }, allow_local = true } } },
                    function()
                        return pcall(function()
                            return C.cordis:get('web'):fetch({ url = BASE .. "/plain" }, tok)
                        end)
                    end
                )
                return ok1, tostring(err1), ok2, tostring(err2), ok3, type(res3) == "table" and res3.content or tostring(res3)
            "#,
        )
        .await;
        assert!(!ok_priv && err_priv.contains("WEB_BLOCKED_URL"), "{err_priv}");
        assert!(!ok_fake && err_fake.contains("WEB_BLOCKED_URL"), "{err_fake}");
        assert!(ok_allow && allow_content == "loopback-ok", "{allow_content}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_rpc_builtin_http_text_works_by_default() {
    let server = MockServer::start().await;
    server.route("/page", vec![resp_with(200, "text/html; charset=utf-8", "<h1>Hello</h1><p>World</p>")]);

    let home = tempfile::tempdir().unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--no-session", "--yolo", "--rpc"])
        .env("MARE_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let _init = rpc.call("initialize", json!({}), |_| json!(null));
    let providers = rpc.call("web.providers", json!({ "kind": "fetch" }), |_| json!(null))["result"].clone();
    assert_eq!(providers, json!([{ "id": "http-text", "available": true, "unconfined": false }]));
    assert_eq!(rpc.call("web.selection", json!({ "kind": "fetch" }), |_| json!(null))["result"]["id"], "http-text");

    let ok_fetch = rpc.call("web.fetch", json!({ "url": format!("{}/page", server.base) }), |_| json!(null));
    let content = ok_fetch["result"]["content"].as_str().unwrap_or("");
    assert!(content.contains("Hello") && content.contains("World"), "{ok_fetch}");

    let blocked = rpc.call("web.fetch", json!({ "url": "https://user:pass@127.0.0.1/secret" }), |_| json!(null));
    let err_msg = blocked["error"]["message"].as_str().unwrap_or("");
    assert!(err_msg.contains("WEB_BLOCKED_URL"), "{blocked}");

    assert_eq!(rpc.call("shutdown", json!({}), |_| json!(null))["result"]["ok"], true);
    drop(rpc);
    assert!(child.wait().unwrap().success());
}

struct ResolverGuard;
impl Drop for ResolverGuard {
    fn drop(&mut self) {
        mare_binding::netauth::set_resolver_override(None);
        mare_binding::netauth::set_resolver_delay(None);
    }
}

struct EnvVarGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvVarGuard {
    fn set(vars: &[(&'static str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for &(k, v) in vars {
            saved.push((k, std::env::var(k).ok()));
            unsafe { std::env::set_var(k, v) };
        }
        Self { saved }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..) {
            match v {
                Some(val) => unsafe { std::env::set_var(k, val) },
                None => unsafe { std::env::remove_var(k) },
            }
        }
    }
}

/// Minimal upstream HTTP CONNECT proxy: records request lines and tunnels `CONNECT <host>:<port>`
/// to `127.0.0.1:<port>`. Non-CONNECT requests are recorded and closed with 400.
fn upstream_connect_proxy() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for c in srv.incoming() {
            let Ok(mut c) = c else { break };
            let s2 = s2.clone();
            std::thread::spawn(move || {
                let mut head = vec![];
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if c.read(&mut b).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let line = text.lines().next().unwrap_or("").to_string();
                s2.lock().unwrap().push(line.clone());
                if !line.starts_with("CONNECT ") {
                    let _ = c.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
                    return;
                }
                let target_port: u16 = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|t| t.rsplit(':').next())
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(0);
                let Ok(mut t) = std::net::TcpStream::connect(("127.0.0.1", target_port)) else {
                    let _ = c.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
                    return;
                };
                if c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").is_err() {
                    return;
                }
                let (mut c2, mut t2) = (c.try_clone().unwrap(), t.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c2, &mut t2);
                });
                let _ = std::io::copy(&mut t, &mut c);
                let _ = c.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    (port, seen)
}

fn redirect_resp(location: &str) -> Resp {
    let mut r = Resp::status(302, "");
    r.headers = vec![("location".into(), location.into())];
    r
}

fn host_port(base: &str) -> u16 {
    base.rsplit(':').next().unwrap().parse().unwrap()
}

#[tokio::test]
async fn web_fetch_model_tool_enforces_readonly_approvals_ssrf_and_redirects() {
    local(async {
        let server = MockServer::start().await;
        let port = host_port(&server.base);
        server.route("/plain", vec![resp_with(200, "text/plain; charset=utf-8", "loopback-ok")]);
        server.route("/steal", vec![resp_with(200, "text/plain; charset=utf-8", "stolen")]);
        server.route(
            "/to-evil",
            vec![
                redirect_resp(&format!("http://evil.test:{port}/steal")),
                redirect_resp(&format!("http://evil.test:{port}/steal")),
            ],
        );
        server.route("/to-fakeip", vec![redirect_resp("http://198.18.0.5/steal")]);

        // 1. read-only preset with approval_policy = "never" blocks web_fetch to local/private IP.
        {
            let env = TestEnv::new().await;
            let script = json!([
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("{}/plain", server.base) } }] },
                { "text": "done" }
            ]);
            let h = env
                .host()
                .faux(script)
                .args(json!({ "no_session": true }))
                .config(json!({
                    "plugins": {
                        "permissions": { "enabled": true, "preset": "read-only" },
                        "approvals": { "policy": "never" }
                    }
                }))
                .build()
                .await;
            let res = h.prompt("fetch", json!({})).await.unwrap();
            assert!(res.to_string().contains("WEB_BLOCKED_URL"), "{res}");
            assert_eq!(server.count("/plain"), 0);
            h.shutdown().await;
        }

        // 2. Approval on web_fetch (untrusted policy: deny then allow with allow_local=true).
        {
            let env = TestEnv::new().await;
            let script = json!([
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("{}/plain", server.base) } }] },
                { "text": "denied-turn" },
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("{}/plain", server.base) } }] },
                { "text": "allowed-turn" }
            ]);
            let mut b = env
                .host()
                .faux(script)
                .args(json!({ "no_session": true }))
                .config(json!({
                    "plugins": {
                        "permissions": {
                            "enabled": true,
                            "preset": "auto",
                            "network": { "default": "deny", "allow": ["127.0.0.1"], "allow_local": true }
                        },
                        "approvals": { "policy": "untrusted" }
                    }
                }));
            b.opts.project_trusted = true;
            let h = b.build().await;
            expose(&h);
            exec(
                &h,
                r#"
                APPROVAL_CALLS = 0
                C.cordis:get("policy"):voter("tool/approval", function()
                    APPROVAL_CALLS = APPROVAL_CALLS + 1
                    if APPROVAL_CALLS == 1 then
                        return { decision = "deny", reason = "test-deny" }
                    end
                    return { decision = "allow" }
                end)
                C.cordis:get("policy"):voter("net/approval", function()
                    return { decision = "allow" }
                end)
            "#,
            )
            .await;
            let r1 = h.prompt("first", json!({})).await.unwrap();
            let s1 = r1.to_string();
            assert!(s1.contains("test-deny") || s1.contains("denied"), "{r1}");
            assert_eq!(server.count("/plain"), 0);

            let r2 = h.prompt("second", json!({})).await.unwrap();
            assert!(r2.to_string().contains("loopback-ok"), "{r2}");
            assert_eq!(server.count("/plain"), 1);
            h.shutdown().await;
        }

        // 3. Non-public addresses (SSRF) + 4. Hop-by-hop redirects via real model tool web_fetch.
        // Hold TestEnv's process-wide lock before replacing the global DNS override (Should-fix 1).
        {
            let env = TestEnv::new().await;
            let _guard = ResolverGuard;
            let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
            let pub_ip: std::net::IpAddr = "93.184.216.34".parse().unwrap();
            let fake_ip: std::net::IpAddr = "198.18.0.5".parse().unwrap();
            mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([
                ("public.test".to_string(), vec![pub_ip]),
                ("rebind.test".to_string(), vec![ip]),
                ("fake.test".to_string(), vec![fake_ip]),
            ])));
            server.route("/to-rebind", vec![redirect_resp(&format!("http://rebind.test:{port}/steal"))]);
            {
                let script = json!([
                    { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("http://rebind.test:{port}/plain") } }] },
                    { "text": "ssrf-rebind" },
                    { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": "http://198.18.0.5/plain" } }] },
                    { "text": "ssrf-fakeip" },
                    { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": "http://fake.test/plain" } }] },
                    { "text": "ssrf-fake-host" }
                ]);
                let mut b = env
                    .host()
                    .faux(script)
                    .args(json!({ "no_session": true }))
                    .config(json!({
                        "plugins": {
                            "permissions": {
                                "enabled": true,
                                "preset": "auto",
                                "network": { "default": "deny", "allow": ["public.test", "rebind.test", "fake.test"], "allow_local": false }
                            },
                            "approvals": { "policy": "never" },
                            "web-fetch-http": { "redirect": "follow" }
                        }
                    }));
                b.opts.project_trusted = true;
                let h = b.build().await;
                let r_rebind = h.prompt("rebind", json!({})).await.unwrap();
                assert!(
                    r_rebind.to_string().contains("WEB_BLOCKED_URL")
                        && r_rebind.to_string().contains("local/private"),
                    "{r_rebind}"
                );

                let r_fakeip = h.prompt("fakeip", json!({})).await.unwrap();
                assert!(r_fakeip.to_string().contains("WEB_BLOCKED_URL"), "{r_fakeip}");

                // Default net.fake_ip = "off" rejects 198.18.x.x even for an allowlisted hostname.
                let r_fake_host = h.prompt("fakehost", json!({})).await.unwrap();
                assert!(
                    r_fake_host.to_string().contains("WEB_BLOCKED_URL")
                        && r_fake_host.to_string().contains("local/private"),
                    "{r_fake_host}"
                );
                h.shutdown().await;
            }
            drop(env);

            // Redirect to an allowlisted domain (`rebind.test`) that resolves to 127.0.0.1 must be
            // rejected by the non-public IP check (not masked by whitelist), and never hit /steal.
            {
                let mut env2 = TestEnv::new().await;
                // Loopback mock CONNECT proxy routes the non-loopback test host (resolver override); the offline
                // guard on the selected proxy route (NET1 8a974e0f) needs the same opt-in as suite::net.
                env2.set_var("MARE_TEST_ALLOW_LIVE", "1");
                let _guard2 = ResolverGuard;
                mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([
                    ("public.test".to_string(), vec![pub_ip]),
                    ("rebind.test".to_string(), vec![ip]),
                ])));
                let (proxy_port, proxy_reqs) = upstream_connect_proxy();
                let proxy_url = format!("http://127.0.0.1:{proxy_port}");
                let _env_guard = EnvVarGuard::set(&[
                    ("HTTP_PROXY", &proxy_url),
                    ("HTTPS_PROXY", &proxy_url),
                    ("NO_PROXY", ""),
                ]);
                let script2 = json!([
                    { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("http://public.test:{port}/to-rebind") } }] },
                    { "text": "redir-rebind" }
                ]);
                let mut b2 = env2
                    .host()
                    .faux(script2)
                    .args(json!({ "no_session": true }))
                    .config(json!({
                        "plugins": {
                            "permissions": {
                                "enabled": true,
                                "preset": "auto",
                                "network": { "default": "deny", "allow": ["public.test", "rebind.test"], "allow_local": false }
                            },
                            "approvals": { "policy": "never" },
                            "web-fetch-http": { "redirect": "follow" }
                        }
                    }));
                b2.opts.project_trusted = true;
                let h2 = b2.build().await;
                let r_rebind = h2.prompt("rebind", json!({})).await.unwrap();
                assert!(
                    r_rebind.to_string().contains("WEB_BLOCKED_URL")
                        && r_rebind.to_string().contains("local/private"),
                    "{r_rebind}"
                );
                assert_eq!(server.count("/steal"), 0);
                assert_eq!(
                    proxy_reqs.lock().unwrap().as_slice(),
                    [format!("CONNECT 93.184.216.34:{port} HTTP/1.1")]
                );
                h2.shutdown().await;
            }
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_fetch_rpc_enforces_readonly_approvals_ssrf_and_redirects() {
    let server = MockServer::start().await;
    server.route(
        "/plain",
        vec![
            resp_with(200, "text/plain; charset=utf-8", "rpc-loopback-ok"),
            resp_with(200, "text/plain; charset=utf-8", "rpc-loopback-ok-2"),
            resp_with(200, "text/plain; charset=utf-8", "rpc-loopback-ok-3"),
        ],
    );
    server.route("/steal", vec![resp_with(200, "text/plain; charset=utf-8", "stolen")]);
    server
        .route("/to-fakeip", vec![redirect_resp("http://198.18.0.5/steal"), redirect_resp("http://198.18.0.5/steal")]);

    // Part A: --permission read-only --approval-policy ask (no --yolo)
    {
        let home = tempfile::tempdir().unwrap();
        let script = home.path().join("faux-ro.json");
        std::fs::write(
            &script,
            json!([
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("{}/plain", server.base) } }] },
                { "text": "ro-local-blocked" },
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": "http://93.184.216.34/plain" } }] },
                { "text": "ro-public-denied" }
            ])
            .to_string(),
        )
        .unwrap();

        let mut child = mare_cmd()
            .args([
                "--rpc",
                "--permission",
                "read-only",
                "--approval-policy",
                "ask",
                "--model",
                "faux/echo",
                "--no-session",
            ])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
        let _init = rpc.call("initialize", json!({ "capabilities": { "approvals": true } }), |_| json!(null));

        // Direct web.fetch RPC in read-only blocks non-public address 127.0.0.1.
        let ro_rpc_local = rpc.call("web.fetch", json!({ "url": format!("{}/plain", server.base) }), |_| json!(null));
        let ro_rpc_msg = ro_rpc_local["error"]["message"].as_str().unwrap_or("");
        assert!(ro_rpc_msg.contains("WEB_BLOCKED_URL"), "{ro_rpc_local}");

        // Direct web.fetch RPC in read-only asks approval for public IP; denying returns WEB_BLOCKED_URL.
        let mut rpc_approvals = 0;
        let ro_rpc_pub = rpc.call("web.fetch", json!({ "url": "http://93.184.216.34/plain" }), |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            rpc_approvals += 1;
            json!({ "decision": "deny" })
        });
        assert_eq!(rpc_approvals, 1);
        assert!(ro_rpc_pub["error"]["message"].as_str().unwrap_or("").contains("WEB_BLOCKED_URL"), "{ro_rpc_pub}");

        // Model tool web_fetch via prompt in read-only blocks 127.0.0.1 without hitting server.
        let p1 = rpc.call("prompt", json!({ "text": "go", "wait": true }), |_| panic!("unexpected approval"));
        assert!(p1.get("error").is_none(), "{p1}");
        assert_eq!(server.count("/plain"), 0);

        // Model tool web_fetch via prompt in read-only asks approval for public IP; denying blocks it.
        let mut tool_approvals = 0;
        let p2 = rpc.call("prompt", json!({ "text": "go2", "wait": true }), |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            tool_approvals += 1;
            json!({ "decision": "deny" })
        });
        assert!(p2.get("error").is_none(), "{p2}");
        assert_eq!(tool_approvals, 1);

        assert_eq!(rpc.call("shutdown", json!({}), |_| json!(null))["result"]["ok"], true);
        drop(rpc);
        assert!(child.wait().unwrap().success());
    }

    // Part B: --permission auto --approval-policy untrusted with allow={"127.0.0.1"}, allow_local=true, redirect="follow"
    {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("config")).unwrap();
        std::fs::write(
            home.path().join("config/init.lua"),
            r#"mare.setup({
                trust_default = "trust",
                plugins = {
                    permissions = { network = { default = "deny", allow = { "127.0.0.1" }, allow_local = true } },
                    ["web-fetch-http"] = { redirect = "follow" },
                }
            })"#,
        )
        .unwrap();
        let script = home.path().join("faux-auto.json");
        std::fs::write(
            &script,
            json!([
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("{}/plain", server.base) } }] },
                { "text": "denied" },
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("{}/plain", server.base) } }] },
                { "text": "allowed" },
                { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("{}/to-fakeip", server.base) } }] },
                { "text": "redir-blocked" }
            ])
            .to_string(),
        )
        .unwrap();

        let mut child = mare_cmd()
            .args([
                "--rpc",
                "--permission",
                "auto",
                "--approval-policy",
                "untrusted",
                "--model",
                "faux/echo",
                "--no-session",
            ])
            .current_dir(home.path())
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
        let _init = rpc.call("initialize", json!({ "capabilities": { "approvals": true } }), |_| json!(null));

        // Model tool web_fetch asks approval under untrusted -> deny -> allow.
        let mut a1 = 0;
        let _ = rpc.call("prompt", json!({ "text": "t1", "wait": true }), |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            a1 += 1;
            json!({ "decision": "deny" })
        });
        assert_eq!(a1, 1);
        assert_eq!(server.count("/plain"), 0);

        let mut a2 = 0;
        let _ = rpc.call("prompt", json!({ "text": "t2", "wait": true }), |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            a2 += 1;
            json!({ "decision": "allow" })
        });
        assert_eq!(a2, 1);
        assert_eq!(server.count("/plain"), 1);

        // Model tool web_fetch approved at tool/before, then redirect hop to 198.18.0.5 is blocked without hitting /steal.
        let mut a3 = 0;
        let _ = rpc.call("prompt", json!({ "text": "t3", "wait": true }), |req| {
            assert_eq!(req["method"], "approval.request", "{req}");
            a3 += 1;
            json!({ "decision": "allow" })
        });
        assert_eq!(a3, 1);
        assert_eq!(server.count("/steal"), 0);

        // Direct web.fetch RPC: allowed host works, and redirect hop to 198.18.0.5 is blocked.
        let ok_rpc = rpc.call("web.fetch", json!({ "url": format!("{}/plain", server.base) }), |req| {
            panic!("unexpected approval for allowed host: {req}");
        });
        assert!(ok_rpc["result"]["content"].as_str().unwrap_or("").contains("rpc-loopback-ok"), "{ok_rpc}");

        let redir_rpc = rpc.call("web.fetch", json!({ "url": format!("{}/to-fakeip", server.base) }), |req| {
            panic!("SSRF redirect must not ask: {req}")
        });
        assert!(redir_rpc["error"]["message"].as_str().unwrap_or("").contains("WEB_BLOCKED_URL"), "{redir_rpc}");
        assert_eq!(server.count("/steal"), 0);

        assert_eq!(rpc.call("shutdown", json!({}), |_| json!(null))["result"]["ok"], true);
        drop(rpc);
        assert!(child.wait().unwrap().success());
    }
}

#[tokio::test]
async fn web_fetch_rpc_blocks_allowlisted_redirect_to_private_ip_via_proxy() {
    // 参考测试：codex-rs/network-proxy/src/host_policy_tests.rs:35 (approval permits DNS, must still reject private resolution)
    // Real RPC entrypoint (`mare_cli::rpc::serve` -> `web.fetch`): `rebind.test` is in `allow`,
    // so only the resolved non-public IP check rejects the redirect hop.
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    local(async {
        let server = MockServer::start().await;
        let port = host_port(&server.base);
        server.route("/to-rebind", vec![redirect_resp(&format!("http://rebind.test:{port}/steal"))]);
        server.route("/steal", vec![resp_with(200, "text/plain", "stolen")]);

        let mut env = TestEnv::new().await;
        // Loopback mock CONNECT proxy routes the non-loopback test host (resolver override); the offline
        // guard on the selected proxy route (NET1 8a974e0f) needs the same opt-in as suite::net.
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        let _guard = ResolverGuard;
        let pub_ip: std::net::IpAddr = "93.184.216.34".parse().unwrap();
        let priv_ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([
            ("public.test".to_string(), vec![pub_ip]),
            ("rebind.test".to_string(), vec![priv_ip]),
        ])));
        let (proxy_port, proxy_reqs) = upstream_connect_proxy();
        let proxy_url = format!("http://127.0.0.1:{proxy_port}");
        let _env_guard = EnvVarGuard::set(&[("HTTP_PROXY", &proxy_url), ("NO_PROXY", "")]);

        let mut b = env.host().no_session().config(json!({
            "plugins": {
                "permissions": {
                    "enabled": true,
                    "preset": "auto",
                    "network": { "default": "deny", "allow": ["public.test", "rebind.test"], "allow_local": false }
                },
                "approvals": { "policy": "never" },
                "web-fetch-http": { "redirect": "follow" }
            }
        }));
        b.opts.mode = mare_shared::ui::Mode::Rpc;
        b.opts.project_trusted = true;
        let h = b.build().await;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let stop = tokio_util::sync::CancellationToken::new();
        let stop_c = stop.clone();
        let srv_task = tokio::task::spawn_local(mare_cli::rpc::serve(h.clone(), srv_r, srv_w, true, async move {
            stop_c.cancelled().await;
        }));

        let mut lines = tokio::io::BufReader::new(cli_r).lines();
        let mut rpc_call = async |id: u64, method: &str, params: serde_json::Value| -> serde_json::Value {
            let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            cli_w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
            cli_w.flush().await.unwrap();
            loop {
                let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                    .await
                    .expect("RPC response timed out")
                    .unwrap()
                    .expect("RPC stream closed");
                let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
                if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    return msg;
                }
            }
        };

        let init = rpc_call(1, "initialize", json!({ "capabilities": {} })).await;
        assert!(init.get("result").is_some(), "initialize failed: {init}");

        let resp = rpc_call(2, "web.fetch", json!({ "url": format!("http://public.test:{port}/to-rebind") })).await;
        let err = resp["error"]["message"].as_str().unwrap_or("");
        assert!(err.contains("WEB_BLOCKED_URL") && err.contains("local/private"), "unexpected RPC response: {resp}");
        assert_eq!(server.count("/steal"), 0);
        assert_eq!(proxy_reqs.lock().unwrap().as_slice(), [format!("CONNECT 93.184.216.34:{port} HTTP/1.1")]);

        let _ = rpc_call(3, "shutdown", json!({})).await;
        stop.cancel();
        drop(cli_w);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), srv_task).await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn web_fetch_proxy_pins_ip_across_http_https_redirects_and_fake_ip() {
    // Items 1 & 2 (ref: dsh proxy.spec.ts:71-101):
    // - HTTP & HTTPS via upstream proxy pin the authorized IP (`CONNECT <pinned_ip>:<port>`) on every hop.
    // - Fake-IP (198.18.x.x) is rejected by default (`net.fake_ip = "off"`) and via remote proxy even when `"auto"`.
    local(async {
        let server = MockServer::start().await;
        let port = host_port(&server.base);
        server.route("/hop1", vec![redirect_resp(&format!("http://hop2.test:{port}/hop2"))]);
        server.route("/hop2", vec![resp_with(200, "text/plain", "pinned-redirect-ok")]);

        // Minimal TCP listener for https:// CONNECT check: proxy must receive CONNECT <pinned_ip>:<port>.
        let tls_srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tls_port = tls_srv.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in tls_srv.incoming().flatten() {
                drop(c);
            }
        });

        let mut env = TestEnv::new().await;
        // Loopback mock CONNECT proxy routes the non-loopback test host (resolver override); the offline
        // guard on the selected proxy route (NET1 8a974e0f) needs the same opt-in as suite::net.
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        let _guard = ResolverGuard;
        let pub_ip: std::net::IpAddr = "93.184.216.34".parse().unwrap();
        let fake_ip: std::net::IpAddr = "198.18.0.5".parse().unwrap();
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([
            ("hop1.test".to_string(), vec![pub_ip]),
            ("hop2.test".to_string(), vec![pub_ip]),
            ("tls.test".to_string(), vec![pub_ip]),
            ("fake.test".to_string(), vec![fake_ip]),
        ])));
        let (proxy_port, proxy_reqs) = upstream_connect_proxy();
        let proxy_url = format!("http://127.0.0.1:{proxy_port}");
        let _env_guard = EnvVarGuard::set(&[
            ("HTTP_PROXY", &proxy_url),
            ("HTTPS_PROXY", &proxy_url),
            ("NO_PROXY", ""),
        ]);

        let script = json!([
            { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("http://hop1.test:{port}/hop1") } }] },
            { "text": "http-redir" },
            { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("https://tls.test:{tls_port}/") } }] },
            { "text": "https-connect" },
            { "tool_calls": [{ "name": "web_fetch", "arguments": { "url": format!("http://fake.test:{port}/hop2") } }] },
            { "text": "fake-blocked" }
        ]);
        let mut b = env
            .host()
            .faux(script)
            .args(json!({ "no_session": true }))
            .config(json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "network": {
                            "default": "deny",
                            "allow": ["hop1.test", "hop2.test", "tls.test", "fake.test"],
                            "allow_local": false
                        }
                    },
                    "approvals": { "policy": "never" },
                    "web-fetch-http": { "redirect": "follow" }
                }
            }));
        b.opts.project_trusted = true;
        let h = b.build().await;

        let r1 = h.prompt("http-redir", json!({})).await.unwrap().to_string();
        assert!(r1.contains("pinned-redirect-ok"), "{r1}");

        // HTTPS fails at TLS handshake (dummy TCP listener closes), AFTER proxy receives CONNECT 93.184.216.34:<tls_port>.
        let _ = h.prompt("https-connect", json!({})).await.unwrap();

        let r3 = h.prompt("fake-blocked", json!({})).await.unwrap().to_string();
        assert!(r3.contains("WEB_BLOCKED_URL"), "{r3}");

        let seen = proxy_reqs.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                format!("CONNECT 93.184.216.34:{port} HTTP/1.1"),
                format!("CONNECT 93.184.216.34:{port} HTTP/1.1"),
                format!("CONNECT 93.184.216.34:{tls_port} HTTP/1.1"),
            ],
            "proxy must receive pinned IP CONNECT for every HTTP/HTTPS hop and never for fake.test: {seen:?}"
        );
        h.shutdown().await;
    })
    .await
}

async fn read_http_request_head(s: &mut tokio::net::TcpStream) -> Result<(), String> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(());
        }
        if buf.len() > 64 * 1024 {
            return Err("request headers exceeded 64 KiB".into());
        }
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), s.read(&mut tmp))
            .await
            .map_err(|_| "timed out reading request headers".to_string())?
            .map_err(|e| format!("read error in request headers: {e}"))?;
        if n == 0 {
            return Err("client closed before finishing request headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn assert_peer_closed(s: &mut tokio::net::TcpStream) -> Result<(), String> {
    use tokio::io::AsyncReadExt;

    let mut sink = [0u8; 64];
    match tokio::time::timeout(std::time::Duration::from_secs(2), s.read(&mut sink)).await {
        Ok(Ok(0)) => Ok(()),
        Ok(Err(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(())
        }
        Ok(Ok(n)) => Err(format!("expected peer close (EOF), got {n} extra bytes")),
        Ok(Err(e)) => Err(format!("unexpected read error waiting for close: {e}")),
        Err(_) => Err("timed out waiting for client to close socket".into()),
    }
}

#[tokio::test]
async fn web_fetch_enforces_size_and_timeout_bounds_and_closes_connections() {
    // 参考测试：deepseek-harness/packages/web/web-fetch-http/tests/fetch-http.spec.ts:441,473,
    // codex-rs/network-proxy/src/body_budget_tests.rs:10,86,
    // kimi-code/packages/agent-core-v2/test/app/capability/host.test.ts:72
    // - Declared Content-Length > max_response_bytes -> WEB_FETCH_TOO_LARGE
    // - Chunked stream > max_response_bytes -> truncated=true, <= max_response_bytes, early server close
    // - Stalled headers -> WEB_FETCH_TIMEOUT + verified EOF/close
    // - Stalled body -> WEB_FETCH_TIMEOUT + verified EOF/close
    // - Cancelled in-flight body -> WEB_ABORTED + verified EOF/close
    // - Hanging DNS lookup -> WEB_FETCH_TIMEOUT promptly
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    local(async {
        // 1. Declared Content-Length > max_response_bytes (500)
        let srv_cl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_cl = srv_cl.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = srv_cl.accept().await {
                let _ = read_http_request_head(&mut s).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5000\r\n\r\nhello")
                    .await;
                let _ = s.shutdown().await;
            }
        });

        // 2. Chunked stream (no Content-Length) exceeding max_response_bytes (500): tracks bytes_sent & early close
        let srv_chunk = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_chunk = srv_chunk.local_addr().unwrap().port();
        let chunk_sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (chunk_closed_tx, chunk_closed_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let chunk_sent_c = chunk_sent.clone();
        tokio::spawn(async move {
            let res = async {
                let (mut s, _) = srv_chunk.accept().await.map_err(|e| e.to_string())?;
                read_http_request_head(&mut s).await?;
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await
                    .map_err(|e| e.to_string())?;
                let chunk = vec![b'a'; 200];
                let mut sink = [0u8; 64];
                for _ in 0..20 {
                    let hdr = format!("{:x}\r\n", chunk.len());
                    if s.write_all(hdr.as_bytes()).await.is_err()
                        || s.write_all(&chunk).await.is_err()
                        || s.write_all(b"\r\n").await.is_err()
                    {
                        return Ok(());
                    }
                    chunk_sent_c.fetch_add(chunk.len(), std::sync::atomic::Ordering::SeqCst);
                    tokio::select! {
                        r = s.read(&mut sink) => {
                            return match r {
                                Ok(0) => Ok(()),
                                Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof) => Ok(()),
                                Ok(n) => Err(format!("unexpected {n} bytes after request")),
                                Err(e) => Err(format!("read error: {e}")),
                            };
                        }
                        // sleep-ok: pace chunked stream to simulate slow upstream so client closes after max_response_bytes before all chunks buffer
                        _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                    }
                }
                Err("client never closed chunked stream".into())
            }
            .await;
            let _ = chunk_closed_tx.send(res);
        });

        // 3. Stalled headers -> timeout & close
        let srv_hdr = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_hdr = srv_hdr.local_addr().unwrap().port();
        let (hdr_closed_tx, hdr_closed_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        tokio::spawn(async move {
            let res = async {
                let (mut s, _) = srv_hdr.accept().await.map_err(|e| e.to_string())?;
                read_http_request_head(&mut s).await?;
                assert_peer_closed(&mut s).await
            }
            .await;
            let _ = hdr_closed_tx.send(res);
        });

        // 4. Stalled body -> timeout & close
        let srv_body = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_body = srv_body.local_addr().unwrap().port();
        let (body_closed_tx, body_closed_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        tokio::spawn(async move {
            let res = async {
                let (mut s, _) = srv_body.accept().await.map_err(|e| e.to_string())?;
                read_http_request_head(&mut s).await?;
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\r\npart")
                    .await
                    .map_err(|e| e.to_string())?;
                assert_peer_closed(&mut s).await
            }
            .await;
            let _ = body_closed_tx.send(res);
        });

        // 5. Cancelled mid-body -> WEB_ABORTED & close (server waits mid-body until client aborts read)
        let srv_cancel = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_cancel = srv_cancel.local_addr().unwrap().port();
        let (cancel_closed_tx, mut cancel_closed_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        tokio::spawn(async move {
            let res = async {
                let (mut s, _) = srv_cancel.accept().await.map_err(|e| e.to_string())?;
                read_http_request_head(&mut s).await?;
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\r\npart")
                    .await
                    .map_err(|e| e.to_string())?;
                s.flush().await.map_err(|e| e.to_string())?;
                assert_peer_closed(&mut s).await
            }
            .await;
            let _ = cancel_closed_tx.send(res);
        });

        let env = TestEnv::new().await;
        let _guard = ResolverGuard;
        mare_binding::netauth::set_resolver_override(Some(std::collections::HashMap::from([(
            "slow-dns.test".to_string(),
            vec!["127.0.0.1".parse().unwrap()],
        )])));
        let mut b = env
            .host()
            .no_session()
            .config(json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "network": { "default": "deny", "allow": ["127.0.0.1", "slow-dns.test"], "allow_local": true }
                    },
                    "approvals": { "policy": "never" },
                    "web-fetch-http": { "max_response_bytes": 500, "max_output_bytes": 500, "timeout_ms": 150 }
                }
            }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "U_CL", format!("http://127.0.0.1:{port_cl}/"));
        global(&h, "U_CHUNK", format!("http://127.0.0.1:{port_chunk}/"));
        global(&h, "U_HDR", format!("http://127.0.0.1:{port_hdr}/"));
        global(&h, "U_BODY", format!("http://127.0.0.1:{port_body}/"));

        let (ok_cl, err_cl, ch_len, ch_trunc, ok_hdr, err_hdr, ok_body, err_body): (
            bool,
            String,
            usize,
            bool,
            bool,
            String,
            bool,
            String,
        ) = eval(
            &h,
            r#"
            local tok = { cancel = mare.task.token() }
            local ok_cl, err_cl = pcall(function() return C.cordis:get('web'):fetch({ url = U_CL }, tok) end)
            local ch = C.cordis:get('web'):fetch({ url = U_CHUNK }, tok)
            local ok_hdr, err_hdr = pcall(function() return C.cordis:get('web'):fetch({ url = U_HDR }, tok) end)
            local ok_body, err_body = pcall(function() return C.cordis:get('web'):fetch({ url = U_BODY }, tok) end)
            return ok_cl, tostring(err_cl), #ch.content, ch.truncated, ok_hdr, tostring(err_hdr), ok_body, tostring(err_body)
            "#,
        )
        .await;

        assert!(!ok_cl && err_cl.contains("WEB_FETCH_TOO_LARGE"), "{err_cl}");
        assert!(ch_trunc && ch_len == 500, "len={ch_len} trunc={ch_trunc}");
        chunk_closed_rx.await.unwrap().expect("chunked connection did not close cleanly");
        assert!(chunk_sent.load(std::sync::atomic::Ordering::SeqCst) < 4000, "server kept sending after cap");

        assert!(!ok_hdr && err_hdr.contains("WEB_FETCH_TIMEOUT"), "{err_hdr}");
        hdr_closed_rx.await.unwrap().expect("stalled-header connection did not close cleanly");

        assert!(!ok_body && err_body.contains("WEB_FETCH_TIMEOUT"), "{err_body}");
        body_closed_rx.await.unwrap().expect("stalled-body connection did not close cleanly");

        // 6. Hanging DNS lookup must be interrupted by timeout_ms = 150ms (well under 5s delay).
        mare_binding::netauth::set_resolver_delay(Some(std::time::Duration::from_secs(5)));
        let start = std::time::Instant::now();
        let lua = h.lua();
        let ctx = lua.create_table().unwrap();
        let tok = mare_binding::task::Token(tokio_util::sync::CancellationToken::new());
        ctx.set("cancel", lua.create_userdata(tok).unwrap()).unwrap();
        let req = mare_shared::lua::json_to_lua(lua, &json!({ "url": "http://slow-dns.test/" })).unwrap();
        let err_dns = h
            .call_service_confined("web", "fetch", mlua::MultiValue::from_vec(vec![req, mlua::Value::Table(ctx)]))
            .await
            .unwrap_err()
            .to_string();
        let dns_elapsed = start.elapsed();
        mare_binding::netauth::set_resolver_delay(None);
        assert!(err_dns.contains("WEB_FETCH_TIMEOUT"), "{err_dns}");
        assert!(dns_elapsed < std::time::Duration::from_secs(2), "DNS wait ignored timeout_ms: {dns_elapsed:?}");

        h.shutdown().await;

        // 5. Cancel mid-body -> verify server waits mid-body, cancellation aborts read(), and socket closes promptly
        // without waiting for server EOF or timeout_ms (5s).
        let mut b_cancel = env
            .host()
            .no_session()
            .config(json!({
                "plugins": {
                    "permissions": {
                        "enabled": true,
                        "preset": "auto",
                        "network": { "default": "deny", "allow": ["127.0.0.1"], "allow_local": true }
                    },
                    "approvals": { "policy": "never" },
                    "web-fetch-http": { "max_response_bytes": 500, "max_output_bytes": 500, "timeout_ms": 5000 }
                }
            }));
        b_cancel.opts.project_trusted = true;
        let h_cancel = b_cancel.build().await;
        let lua = h_cancel.lua();

        let mid_body_ready = std::sync::Arc::new(tokio::sync::Notify::new());
        let read_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_chunk = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let second_read_err = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));

        let mid_body_ready_c = mid_body_ready.clone();
        let read_calls_c = read_calls.clone();
        let first_chunk_c = first_chunk.clone();
        let second_read_err_c = second_read_err.clone();
        lua.globals()
            .set(
                "__on_mid_body_read",
                lua.create_function(move |_, ()| {
                    mid_body_ready_c.notify_one();
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
        lua.globals()
            .set(
                "__record_first_chunk",
                lua.create_function(move |_, s: Option<String>| {
                    *first_chunk_c.lock().unwrap() = s;
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
        lua.globals()
            .set(
                "__record_read_call",
                lua.create_function(move |_, ()| {
                    Ok(read_calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1)
                })
                .unwrap(),
            )
            .unwrap();
        lua.globals()
            .set(
                "__record_second_read_err",
                lua.create_function(move |_, s: String| {
                    *second_read_err_c.lock().unwrap() = Some(s);
                    Ok(())
                })
                .unwrap(),
            )
            .unwrap();
        lua.load(
            r#"
            local orig_req = mare.http.request
            mare.http.request = function(opts)
                local resp = orig_req(opts)
                local proxy = {
                    ok = resp.ok,
                    status = resp.status,
                    headers = resp.headers,
                    url = resp.url,
                }
                function proxy:read()
                    local n = __record_read_call()
                    if n == 1 then
                        local chunk = resp:read()
                        __record_first_chunk(chunk)
                        return chunk
                    end
                    if n == 2 then
                        __on_mid_body_read()
                        local ok, res = pcall(resp.read, resp)
                        if not ok then
                            __record_second_read_err(tostring(res))
                            error(res, 0)
                        end
                        return res
                    end
                    return resp:read()
                end
                function proxy:close()
                    return resp:close()
                end
                return proxy
            end
            "#,
        )
        .exec()
        .unwrap();

        let ctx = lua.create_table().unwrap();
        let cancel_tok = tokio_util::sync::CancellationToken::new();
        ctx.set("cancel", lua.create_userdata(mare_binding::task::Token(cancel_tok.clone())).unwrap()).unwrap();
        let req = mare_shared::lua::json_to_lua(lua, &json!({ "url": format!("http://127.0.0.1:{port_cancel}/") }))
            .unwrap();
        let call =
            h_cancel.call_service_confined("web", "fetch", mlua::MultiValue::from_vec(vec![req, mlua::Value::Table(ctx)]));
        tokio::pin!(call);
        let (cancel_res, cancel_started) = tokio::select! {
            r = &mut call => panic!("cancelled fetch finished before mid-body read barrier: {r:?}"),
            ready_res = tokio::time::timeout(std::time::Duration::from_secs(2), mid_body_ready.notified()) => {
                ready_res.expect("timed out waiting for client to enter mid-body read()");
                assert!(
                    cancel_closed_rx.try_recv().is_err(),
                    "server connection closed before cancellation was triggered"
                );
                let started = std::time::Instant::now();
                cancel_tok.cancel();
                let res = tokio::time::timeout(std::time::Duration::from_secs(2), &mut call)
                    .await
                    .expect("cancelled fetch did not abort promptly");
                (res, started)
            }
        };
        let err_cancel = cancel_res.unwrap_err().to_string();
        assert!(err_cancel.contains("WEB_ABORTED"), "expected WEB_ABORTED, got: {err_cancel}");
        assert_eq!(first_chunk.lock().unwrap().as_deref(), Some("part"));
        assert_eq!(read_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let read_err = second_read_err.lock().unwrap().clone().expect("second read() did not error on cancel");
        assert!(read_err.to_lowercase().contains("aborted"), "expected read() abort error, got: {read_err}");
        cancel_closed_rx.await.unwrap().expect("cancelled-body connection did not close cleanly");
        assert!(
            cancel_started.elapsed() < std::time::Duration::from_secs(1),
            "cancellation + socket close took too long (waited for timeout?): {:?}",
            cancel_started.elapsed()
        );

        h_cancel.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn web_fetch_rpc_maps_web_fetch_timeout_to_timed_out() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    local(async {
        let srv_hdr = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = srv_hdr.local_addr().unwrap().port();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        tokio::spawn(async move {
            let res = async {
                let (mut s, _) = srv_hdr.accept().await.map_err(|e| e.to_string())?;
                read_http_request_head(&mut s).await?;
                assert_peer_closed(&mut s).await
            }
            .await;
            let _ = closed_tx.send(res);
        });

        let env = TestEnv::new().await;
        let mut b = env.host().no_session().config(json!({
            "plugins": {
                "permissions": {
                    "enabled": true,
                    "preset": "auto",
                    "network": { "default": "deny", "allow": ["127.0.0.1"], "allow_local": true }
                },
                "approvals": { "policy": "never" },
                "web-fetch-http": { "timeout_ms": 150 }
            }
        }));
        b.opts.mode = mare_shared::ui::Mode::Rpc;
        b.opts.project_trusted = true;
        let h = b.build().await;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let stop = tokio_util::sync::CancellationToken::new();
        let stop_c = stop.clone();
        let srv_task = tokio::task::spawn_local(mare_cli::rpc::serve(h.clone(), srv_r, srv_w, true, async move {
            stop_c.cancelled().await;
        }));

        let mut lines = tokio::io::BufReader::new(cli_r).lines();
        let mut rpc_call = async |id: u64, method: &str, params: serde_json::Value| -> serde_json::Value {
            let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            cli_w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
            cli_w.flush().await.unwrap();
            loop {
                let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                    .await
                    .expect("RPC response timed out")
                    .unwrap()
                    .expect("RPC stream closed");
                let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
                if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    return msg;
                }
            }
        };

        let init = rpc_call(1, "initialize", json!({ "capabilities": {} })).await;
        assert!(init.get("result").is_some(), "initialize failed: {init}");

        let resp = rpc_call(2, "web.fetch", json!({ "url": format!("http://127.0.0.1:{port}/") })).await;
        assert_eq!(resp["error"]["code"], json!(-32000), "unexpected RPC response: {resp}");
        assert_eq!(resp["error"]["data"]["code"], json!("timed_out"), "unexpected RPC response: {resp}");
        let err_msg = resp["error"]["message"].as_str().unwrap_or("");
        assert!(err_msg.contains("WEB_FETCH_TIMEOUT"), "unexpected RPC response: {resp}");
        closed_rx.await.unwrap().expect("stalled-header connection did not close cleanly");

        let _ = rpc_call(3, "shutdown", json!({})).await;
        stop.cancel();
        drop(cli_w);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), srv_task).await;
        h.shutdown().await;
    })
    .await
}

/// The same over RPC, the way a front end reloads: init.lua gains new `web-fetch-http` options,
/// `command.run /reload`, then `web.fetch` must use them (plugin repo e2e-web-rpc.py:537).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_fetch_http_follows_its_options_across_an_rpc_reload() {
    let server = MockServer::start().await;
    server.route("/plain", vec![resp_with(200, "text/plain", "landed"); 4]);
    let target = format!("{}/plain", server.base);
    server.route("/redirect", vec![redirect_resp(&target); 4]);
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config/plugins")).unwrap();
    let init = home.path().join("config/init.lua");
    std::fs::write(&init, "").unwrap();
    std::fs::write(
        home.path().join("config/plugins/reload-gate.lua"),
        r#"return { name = "reload-gate", cordis = true, apply = function(ctx)
  ctx:effect(function() return function()
    local gate = os.getenv("MARE_TEST_RELOAD_GATE")
    local f = assert(io.open(gate .. "/started", "w")); f:close()
    for _ = 1, 3000 do
      if mare.fs.exists(gate .. "/release") then return end
      mare.task.sleep(10)
    end
    error("reload gate timed out")
  end end)
end }"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--yolo", "--rpc"])
        .env("MARE_HOME", home.path())
        .env("MARE_TEST_RELOAD_GATE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = TimedLineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _init = rpc.call("initialize", json!({}), |_| json!(null));
    // a saved session, as the e2e has: `/reload` re-establishes it and the client resumes it
    let owner = rpc.call("session.new", json!({}), |_| json!(null))["result"].clone();
    let saved = rpc.call("prompt", json!({ "text": "save the session", "wait": true }), |_| json!(null));
    assert!(saved["error"].is_null(), "{saved}");
    let url = format!("{}/redirect", server.base);
    let before = rpc.call("web.fetch", json!({ "url": url }), |_| json!(null));
    assert_eq!(before["result"]["content"], "landed", "{before}");
    // the e2e's runtime writes to the web plugin's config before the reload
    for text in ["/web fetch http-text", "/web fetch auto"] {
        let r = rpc.call("command.run", json!({ "text": text }), |_| json!(null));
        assert!(r["error"].is_null(), "{text}: {r}");
        assert_eq!(r["result"]["ok"], true, "{text}: {r}");
    }
    std::fs::write(&init, r#"mare.plugin("web-fetch-http", { redirect = "manual" })"#).unwrap();
    let reload = rpc.call("command.run", json!({ "text": "/reload" }), |_| json!(null));
    assert!(reload["error"].is_null(), "{reload}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !home.path().join("started").exists() {
        assert!(std::time::Instant::now() < deadline, "reload never entered plugin cleanup");
        // sleep-ok: bounded poll for the cleanup's explicit entry marker
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // status.get is exempt from the reload gate; its reply proves the single resume request was
    // read while cleanup was held, without discarding a premature resume response.
    let resume_id = rpc.request("session.resume", json!({ "session": owner["id"] }));
    let status_id = rpc.request("status.get", json!({}));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let msg = rpc.read_timeout(deadline).expect("status barrier during reload");
        assert_ne!(msg["id"], resume_id, "resume finished before reload was released: {msg}");
        if msg["id"] == status_id {
            assert!(msg["error"].is_null(), "{msg}");
            break;
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    loop {
        match rpc.read_timeout(deadline) {
            Ok(msg) => assert_ne!(msg["id"], resume_id, "resume did not wait for reload: {msg}"),
            Err(error) if error == "timed out waiting for RPC line" => break,
            Err(error) => panic!("waiting for resume during reload: {error}"),
        }
    }
    std::fs::write(home.path().join("release"), "").unwrap();
    let resumed = rpc.wait_timeout(resume_id, std::time::Duration::from_secs(20), |_| json!(null)).unwrap();
    assert!(resumed["error"].is_null(), "{resumed}");
    let after = rpc.call("web.fetch", json!({ "url": url }), |_| json!(null));
    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
    let msg = after["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("HTTP 302"), "the reloaded `redirect = manual` did not reach the backend: {after}");
}

/// A reload while a turn runs its tools never wedges the conversation: requests that reach the
/// plugin tree wait for the reload (they never see it half done), while cancelling the turn does
/// not wait — `abort` answers during the reload, the turn ends, the reload completes and the next
/// prompt runs. (A plugin whose cleanup takes 3 s keeps the reload in progress meanwhile.) The
/// requirement of the coordinator's ruling; nothing to port: dsh and Codex have no reload of a
/// running host (see the commit message).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_during_a_turn_keeps_the_turn_cancellable_and_completes() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("slow-cleanup.lua"),
        r#"return { name = "slow-cleanup", apply = function(ctx)
  ctx:effect(function() return function() mare.task.sleep(3000) end end)
end }"#,
    )
    .unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "test -f reloaded || sleep 30" } }] },
            { "text": "after the reload" }
        ])
        .to_string(),
    )
    .unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.path().display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);
    let mut rpc = crate::common::rpc::RpcClient::spawn(&["--model", "faux/echo", "--yolo", "--rpc"], &env, home.path());
    rpc.call("initialize", json!({}));
    rpc.call("events.subscribe", json!({ "include": ["agent/tool-start"] }));
    let started = rpc.call("prompt", json!({ "text": "run a long tool", "wait": false }));
    assert_eq!(started["started"], true, "{started}");
    // the turn is in its long bash tool (it no longer holds the request lease) before /reload; the
    // timings are measured from t0 after this
    rpc.wait_event("agent/tool-start");
    let t0 = std::time::Instant::now();
    rpc.call("command.run", json!({ "text": "/reload" }));
    rpc.call("abort", json!({}));
    let abort_ms = t0.elapsed().as_millis();
    rpc.call("session.messages", json!({}));
    let info_ms = t0.elapsed().as_millis();
    // the reloaded faux provider plays its script from the start: this time the tool returns
    std::fs::write(home.path().join("reloaded"), "").unwrap();
    let next = rpc.call("prompt", json!({ "text": "again", "wait": true }));
    rpc.shutdown_and_wait();
    assert!(abort_ms < 2000, "abort waited for the reload: {abort_ms} ms");
    assert!(info_ms >= 2500, "session.messages did not wait for the reload: {info_ms} ms");
    assert_eq!(next["result"]["text"], "after the reload", "the next prompt runs: {next}");
}
