use super::*;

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
                local tok = mare.task.token()
                local result = C.cordis:get('web'):fetch("https://example.test", { cancel = function() return tok end })
                dispose(); dispose()
                return result.content, C.cordis:get('web'):list_providers("fetch").reason == "unavailable"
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
            local tok = mare.task.token()
            local opts = { cancel = function() return tok end }
            local r = C.cordis:get('web'):search({ "a", "b", "a" }, opts)
            assert(#queries == 2 and #r.sources == 3 and r.truncated)
            assert(r.sources[1].url == "a1" and r.sources[2].url == "b1" and r.sources[3].url == "shared")
            local ok, err = pcall(function() C.cordis:get('web'):search({ "slow", "fail" }, opts) end)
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
    assert(ctx.web:list_providers("fetch").reason=="unavailable")
    local events=0
    ctx:on("web/providers-changed",function() events=events+1 end)
    local dispose=ctx.web:register_fetch({id="one",fetch=function(req) return {requested_url=req.url,content="one"} end})
    assert(not pcall(function() ctx.web:register_fetch({id="one",fetch=function() end}) end))
    local tok=mare.task.token()
    local opts={cancel=function() return tok end}
    assert(ctx.web:fetch("test",opts).content=="one")
    local second=ctx.web:register_fetch({id="two",fetch=function() return {} end})
    local amb=ctx.web:list_providers("fetch")
    assert(amb.reason=="ambiguous")
    assert(not amb.data[1].selected and not amb.data[2].selected)
    assert(not pcall(function() ctx.web:fetch("test",opts) end))
    second();second()
    local list1=ctx.web:list_providers("fetch").data
    assert(#list1==1 and list1[1].id=="one" and list1[1].selected)
    dispose()
    local ready_tx,ready_rx=mare.task.channel()
    local slow_dispose=ctx.web:register_fetch({id="slow",fetch=function(_,call)
     ready_tx:send(true);call.cancel:wait();error("backend cancelled during removal")
    end})
    local hold_tx, hold_rx = mare.task.channel()
    local winner, message=mare.task.select(function()
     local ok,err=pcall(function() ctx.web:fetch("test",opts) end)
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
  local function selected_id(res)
   for _,p in ipairs(res.data) do if p.selected then return p.id end end
  end
  assert(ctx.web:list_providers("fetch").reason=="configured_missing")
  local ready=false
  ctx.web:register_fetch({id="chosen",available=function() return ready end,fetch=function() return {content="chosen"} end})
  ctx.web:register_fetch({id="other",fetch=function() return {content="wrong"} end})
  assert(ctx.web:list_providers("fetch").reason=="configured_unavailable")
  ready=true
  assert(selected_id(ctx.web:list_providers("fetch"))=="chosen")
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
        let id: String = eval(&h, "for _,p in ipairs(W:list_providers('fetch').data) do if p.selected then return p.id end end error('none selected')").await;
        assert_eq!(id, "chosen");
        h.kernel.reload(Some("web-choice")).await.unwrap();
        let (count, search): (usize, String) =
            eval(&h, "return #W:list_providers('fetch').data, W:list_providers('search').reason").await;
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
                local tok = mare.task.token()
                local ok, err = pcall(function() return C.cordis:get('web'):fetch("https://example.test", { cancel = function() return tok end }) end)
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
    for m in ["web.list_providers", "web.search", "web.fetch", "web.register", "web.unregister"] {
        assert!(methods.iter().any(|v| v == m), "missing {m}: {methods:?}");
    }
    assert_eq!(init["result"]["capabilities"]["callbacks"]["web"], true);

    assert_eq!(
        rpc.call("web.list_providers", json!({ "kind": "fetch" }), |_| json!(null))["result"],
        json!({ "data": [], "reason": "unavailable" })
    );

    assert_eq!(
        rpc.call("web.register", json!({ "kind": "fetch", "id": "rpc-fetch" }), |_| json!(null))["result"]["ok"],
        true
    );
    assert_eq!(
        rpc.call("web.register", json!({ "kind": "search", "id": "rpc-search" }), |_| json!(null))["result"]["ok"],
        true
    );

    let providers = rpc.call("web.list_providers", json!({ "kind": "fetch" }), |_| json!(null))["result"].clone();
    assert_eq!(
        providers,
        json!({ "data": [{ "id": "rpc-fetch", "available": true, "unconfined": true, "selected": true }] })
    );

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
    assert_eq!(cancel_reply["error"]["data"]["code"], json!("cancelled"), "{cancel_reply}");

    assert_eq!(
        rpc.call("web.unregister", json!({ "kind": "fetch", "id": "rpc-fetch" }), |_| json!(null))["result"]["ok"],
        true
    );
    assert_eq!(
        rpc.call("web.list_providers", json!({ "kind": "fetch" }), |_| json!(null))["result"]["data"],
        json!([])
    );

    assert_eq!(rpc.call("shutdown", json!({}), |_| json!(null))["result"]["ok"], true);
    drop(rpc);
    assert!(child.wait().unwrap().success());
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
            local listed = C.cordis:get('web'):list_providers("fetch")
            local sel_id = listed.reason
            for _, p in ipairs(listed.data) do if p.selected then sel_id = p.id end end
            local tok = mare.task.token()
            local opts = { cancel = function() return tok end }
            local plain = C.cordis:get('web'):fetch(BASE .. "/plain", opts)
            local html = C.cordis:get('web'):fetch(BASE .. "/html", opts)
            local ok_bin, err_bin = pcall(function() return C.cordis:get('web'):fetch(BASE .. "/binary", opts) end)
            assert(not ok_bin)
            local ok_nf, err_nf = pcall(function() return C.cordis:get('web'):fetch(BASE .. "/not-found", opts) end)
            assert(not ok_nf)
            local long = C.cordis:get('web'):fetch(BASE .. "/long", opts)
            return tostring(sel_id), plain.content, html.content, tostring(err_bin), tostring(err_nf), #long.content, long.truncated == true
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
                local tok = mare.task.token()
                local opts = { cancel = function() return tok end }
                local ok1, err1 = mare.exec.run(
                    { sandbox = { level = "workspace-write", network = { allow = { "127.0.0.1" } } } },
                    function()
                        return pcall(function()
                            return C.cordis:get('web'):fetch(BASE .. "/plain", opts)
                        end)
                    end
                )
                local ok2, err2 = mare.exec.run(
                    { sandbox = { level = "workspace-write", network = { allow = { "198.18.0.5" } } } },
                    function()
                        return pcall(function()
                            return C.cordis:get('web'):fetch("http://198.18.0.5/plain", opts)
                        end)
                    end
                )
                local ok3, res3 = mare.exec.run(
                    { sandbox = { level = "workspace-write", network = { allow = { "127.0.0.1" }, allow_local = true } } },
                    function()
                        return pcall(function()
                            return C.cordis:get('web'):fetch(BASE .. "/plain", opts)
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
    let providers = rpc.call("web.list_providers", json!({ "kind": "fetch" }), |_| json!(null))["result"].clone();
    assert_eq!(
        providers,
        json!({ "data": [{ "id": "http-text", "available": true, "unconfined": false, "selected": true }] })
    );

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

#[test]
fn web_contract_validates_params_wraps_list_providers_and_maps_error_codes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { model = \"faux/echo\" }\n").unwrap();

    let mut child = mare_cmd()
        .args(["--yolo", "--no-session", "--rpc"])
        .env("MARE_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = c.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in ["web.list_providers", "web.search", "web.fetch"] {
        assert!(methods.iter().any(|v| v == m), "missing {m}: {methods:?}");
    }
    for old in ["web.providers", "web.selection"] {
        assert!(!methods.iter().any(|v| v == old), "removed {old} must not be advertised: {methods:?}");
        let err = c.call(old, json!({ "kind": "fetch" }), |_| json!(null));
        assert_eq!(err["error"]["code"], json!(-32601), "{old} must return method_not_found: {err}");
    }

    let providers = c.call("web.list_providers", json!({ "kind": "fetch" }), |_| json!(null));
    let data = providers["result"]["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{providers}");
    assert_eq!(data[0]["id"], json!("http-text"));
    assert_eq!(data[0]["selected"], json!(true));
    assert_eq!(data[0]["available"], json!(true));

    let bad_fetch = c.call("web.fetch", json!({ "url": "https://example.test", "extra": 1 }), |_| json!(null));
    assert_eq!(bad_fetch["error"]["data"]["code"], json!("invalid_arguments"), "{bad_fetch}");

    let bad_timeout = c.call("web.fetch", json!({ "url": "https://example.test", "timeout_ms": 0 }), |_| json!(null));
    assert_eq!(bad_timeout["error"]["data"]["code"], json!("invalid_arguments"), "{bad_timeout}");

    let empty_queries = c.call("web.search", json!({ "queries": [] }), |_| json!(null));
    assert_eq!(empty_queries["error"]["data"]["code"], json!("invalid_arguments"), "{empty_queries}");

    let missing_search = c.call("web.search", json!({ "queries": ["hello"] }), |_| json!(null));
    assert_eq!(missing_search["error"]["data"]["code"], json!("unavailable"), "{missing_search}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();

    std::fs::write(
        home.join("config/init.lua"),
        "mare.setup { model = \"faux/echo\", peer = { allow = { \"web.*\" } } }\n",
    )
    .unwrap();
    let mut peer_child = mare_cmd()
        .args(["--peer", "--yolo", "--no-session", "--rpc"])
        .env("MARE_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut peer = LineRpc::new(BufReader::new(peer_child.stdout.take().unwrap()), peer_child.stdin.take().unwrap());
    peer.call("initialize", json!({ "capabilities": { "web": true } }), |_| json!(null));
    let reg = peer.call("web.register", json!({ "kind": "fetch", "id": "peer-owned" }), |_| json!(null));
    assert!(reg["error"].is_null(), "permitted peer must be allowed to web.register: {reg}");
    let listed = peer.call("web.list_providers", json!({ "kind": "fetch" }), |_| json!(null));
    assert!(
        listed["result"]["data"].as_array().is_some_and(|d| d.iter().any(|p| p["id"] == "peer-owned")),
        "peer registration missing from web.list_providers: {listed}"
    );
    peer.call("web.unregister", json!({ "kind": "fetch", "id": "peer-owned" }), |_| json!(null));
    peer.call("shutdown", json!({}), |_| json!(null));
    let _ = peer_child.wait();
}
