//! Public web provider registry: selection, disposal, inflight cancellation, tools, and RPC parity.
use std::io::BufReader;
use std::process::{Command, Stdio};

use serde_json::json;

use crate::common::*;

#[tokio::test]
async fn web_service_contract_runs_in_child_headless_and_rpc_hosts() {
    local(async {
        for mode in [mare_shared::ui::Mode::Child, mare_shared::ui::Mode::Print, mare_shared::ui::Mode::Rpc] {
            let env = TestEnv::new().await;
            let mut builder = env.host().no_session();
            builder.opts.mode = mode;
            let h = builder.build().await;
            expose(&h);
            let (value, removed): (String, bool) = eval(
                &h,
                r#"
                local dispose = C.web:register_fetch({
                    id = "contract",
                    fetch = function(request, context)
                        assert(context.cancel and not context.cancel:is_cancelled())
                        return { requested_url = request.url, content = mare.mode }
                    end,
                })
                local result = C.web:fetch({ url = "https://example.test" }, { cancel = mare.task.token() })
                dispose(); dispose()
                return result.content, C.web:selection("fetch").reason == "unavailable"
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
            local dispose = C.web:register_search({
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
            local r = C.web:search({ queries = { "a", "b", "a" } }, { cancel = mare.task.token() })
            assert(#queries == 2 and #r.sources == 3 and r.truncated)
            assert(r.sources[1].url == "a1" and r.sources[2].url == "b1" and r.sources[3].url == "shared")
            local ok, err = pcall(function() C.web:search({ queries = { "slow", "fail" } }, { cancel = mare.task.token() }) end)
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
 name="web-probe", inject={"web","tools"}, apply=function(ctx)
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
        let h = env.host().user_plugins().no_session().build().await;
        expose(&h);
        let ok: bool = eval(
            &h,
            r#"
            local checks={}
            C:emit("doctor",checks)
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
        let id: String = eval(&h, "return assert(W:selection(nil, 'fetch').id)").await;
        assert_eq!(id, "chosen");
        h.kernel.reload(Some("web-choice")).await.unwrap();
        let (count, search): (usize, String) =
            eval(&h, "return #W:providers(nil, 'fetch'), W:selection(nil, 'search').reason").await;
        assert_eq!(count, 2);
        assert_eq!(search, "disabled");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn web_remote_backend_refused_inside_sandbox_execution() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (ok, err): (bool, String) = eval(
            &h,
            r#"
            C.web:register_fetch({
                id = "remote",
                unconfined = true,
                fetch = function() error("must not run inside sandbox") end,
            })
            return mare.exec.run({ sandbox = { level = "workspace-write", network = false } }, function()
                local ok, err = pcall(function() return C.web:fetch({ url = "https://example.test" }, { cancel = mare.task.token() }) end)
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
    let mut child = Command::new(mare_bin())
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
