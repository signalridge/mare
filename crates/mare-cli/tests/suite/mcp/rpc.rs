//! RPC methods (`mcp.servers/list/connect/reconnect/resources/read/prompts/get`),
//! `mcp.elicitation` callback forwarding, and public Lua API contracts (`schema_error`, `is_current`).

use super::*;
use std::process::Stdio;

fn write_rpc_init(home: &std::path::Path, servers_lua: &str) {
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        format!(
            r#"
mare.setup {{ model = "faux/echo" }}
mare.plugin("mcp", {{ servers = {servers_lua} }})
"#
        ),
    )
    .unwrap();
}

#[test]
fn rpc_mcp_methods_cover_servers_list_connect_reconnect_resources_read_prompts_get() {
    let home = tempfile::tempdir().unwrap();
    let rich_log = home.path().join("rich.log");
    let lazy_log = home.path().join("lazy.log");
    let rich_cfg = json!({ "log": rich_log, "rich": true, "tools": ["echo"] }).to_string();
    let lazy_cfg = json!({ "log": lazy_log, "tools": ["echo", "other"] }).to_string();
    let bin = serde_json::to_string(fake_mcp_bin()).unwrap();
    write_rpc_init(
        home.path(),
        &format!(
            r#"{{
  rich = {{ command = {bin}, args = {{ "scripted", {} }}, tier = "direct", required = true }},
  lazy = {{ command = {bin}, args = {{ "scripted", {} }}, tier = "deferred" }}
}}"#,
            serde_json::to_string(&rich_cfg).unwrap(),
            serde_json::to_string(&lazy_cfg).unwrap()
        ),
    );
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--no-session"]).env("MARE_HOME", home.path()).current_dir(home.path()).stderr(Stdio::null());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);
    let init = rpc.call_raw("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }), |_| json!(null));
    let methods: Vec<&str> =
        init["result"]["capabilities"]["methods"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    for m in [
        "mcp.list_servers",
        "mcp.list_tools",
        "mcp.connect",
        "mcp.reconnect",
        "mcp.list_resources",
        "mcp.read_resource",
        "mcp.list_prompts",
        "mcp.get_prompt",
    ] {
        assert!(methods.contains(&m), "missing {m} in {methods:?}");
    }

    // Subscribe to MCP readiness events before checking `mcp.list_servers` so a direct server still
    // in `connecting` right after `initialize` settles via its `mcp/ready` event instead of racing.
    let sub =
        rpc.call_raw("events.subscribe", json!({ "scope": "all", "include": ["mcp/ready", "mcp/error"] }), |_| {
            json!(null)
        });
    assert!(sub.get("error").is_none(), "events.subscribe failed: {sub}");

    let mut servers_res = rpc.call_raw("mcp.list_servers", json!({}), |_| json!(null));
    let rich_state = |res: &Value| {
        res["result"]["data"]
            .as_array()
            .and_then(|rows| rows.iter().find(|s| s["name"] == "rich"))
            .and_then(|s| s["state"].as_str())
            .map(str::to_owned)
    };
    if rich_state(&servers_res).as_deref() == Some("connecting") {
        let deadline =
            std::time::Instant::now() + mare_cli::testkit::scaled_test_timeout(std::time::Duration::from_secs(15));
        loop {
            let msg = rpc
                .read_deadline(deadline)
                .unwrap_or_else(|e| panic!("timed out waiting for `rich` mcp/ready event: {e}"));
            if msg.get("method").and_then(Value::as_str) != Some("event") {
                continue;
            }
            if msg["params"]["data"]["server"].as_str() != Some("rich") {
                continue;
            }
            match msg["params"]["type"].as_str() {
                Some("mcp/ready") => break,
                Some("mcp/error") => panic!("rich MCP server failed while connecting: {msg}"),
                _ => {}
            }
        }
        servers_res = rpc.call_raw("mcp.list_servers", json!({}), |_| json!(null));
    }
    let rows = servers_res["result"]["data"].as_array().unwrap();
    let by_name: std::collections::HashMap<&str, &Value> =
        rows.iter().map(|s| (s["name"].as_str().unwrap(), s)).collect();
    assert_eq!(by_name["rich"]["state"], "connected", "{servers_res}");
    assert_eq!(by_name["lazy"]["state"], "idle", "{servers_res}");
    assert_eq!(by_name["lazy"]["tools"], 0, "{servers_res}");

    let conn_res = rpc.call_raw("mcp.connect", json!({ "server": "lazy" }), |_| json!(null));
    assert_eq!(conn_res["result"]["state"], "connected", "{conn_res}");
    assert_eq!(conn_res["result"]["tools"], 2, "{conn_res}");

    let list_res = rpc.call_raw("mcp.list_tools", json!({ "server": "lazy" }), |_| json!(null));
    let tool_names: Vec<&str> =
        list_res["result"]["data"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(tool_names, vec!["echo", "other"], "{list_res}");

    let res_list = rpc.call_raw("mcp.list_resources", json!({ "server": "rich" }), |_| json!(null));
    assert_eq!(res_list["result"]["data"][0]["uri"], "mem://a", "{res_list}");
    assert_eq!(res_list["result"]["resource_templates"][0]["uriTemplate"], "mem://{x}", "{res_list}");

    let read_res = rpc.call_raw("mcp.read_resource", json!({ "server": "rich", "uri": "mem://hi" }), |_| json!(null));
    assert_eq!(read_res["result"]["contents"][0]["text"], "body of mem://hi", "{read_res}");

    let prompts_res = rpc.call_raw("mcp.list_prompts", json!({ "server": "rich" }), |_| json!(null));
    assert_eq!(prompts_res["result"]["data"][0]["name"], "greet", "{prompts_res}");

    let get_res = rpc.call_raw(
        "mcp.get_prompt",
        json!({ "server": "rich", "name": "greet", "arguments": { "who": "Ada" } }),
        |_| json!(null),
    );
    assert_eq!(get_res["result"]["messages"][0]["content"]["text"], "Hello Ada", "{get_res}");

    let reconn_res = rpc.call_raw("mcp.reconnect", json!({ "server": "rich" }), |_| json!(null));
    assert_eq!(reconn_res["result"]["state"], "connected", "{reconn_res}");

    let missing_res = rpc.call_raw("mcp.connect", json!({ "server": "no_such" }), |_| json!(null));
    assert!(missing_res.get("error").is_some(), "{missing_res}");
    assert_eq!(missing_res["error"]["data"]["code"], "mcp.unknown_server", "{missing_res}");

    rpc.shutdown_and_wait();
}

/// A server whose `cwd` is missing at startup reports the problem, and `mcp.reconnect` once the
/// directory exists re-checks the spec and connects without a `/reload`.
#[test]
fn rpc_mcp_reconnect_rechecks_a_cwd_created_after_startup() {
    let home = tempfile::tempdir().unwrap();
    let late = home.path().join("late");
    let bin = serde_json::to_string(fake_mcp_bin()).unwrap();
    let cwd = serde_json::to_string(&late).unwrap();
    write_rpc_init(
        home.path(),
        &format!(r#"{{ s = {{ command = {bin}, args = {{ "simple" }}, cwd = {cwd}, tier = "direct" }} }}"#),
    );
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--no-session"]).env("MARE_HOME", home.path()).current_dir(home.path()).stderr(Stdio::null());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);
    let init = rpc.call_raw("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");

    let blocked = rpc.call_raw("mcp.reconnect", json!({ "server": "s" }), |_| json!(null));
    assert_eq!(blocked["error"]["data"]["code"], "mcp.connect_failed", "{blocked}");
    assert!(
        blocked["error"]["message"].as_str().unwrap_or("").contains("cwd is not an existing directory"),
        "{blocked}"
    );

    std::fs::create_dir_all(&late).unwrap();
    let res = rpc.call_raw("mcp.reconnect", json!({ "server": "s" }), |_| json!(null));
    assert_eq!(res["result"]["state"], "connected", "{res}");
    assert_eq!(res["result"]["tools"], 1, "{res}");

    rpc.shutdown_and_wait();
}

#[test]
fn rpc_mcp_elicitation_capability_handles_form_url_and_abort_cancel() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            {"tool_calls":[{"name":"mcp__human__elicit", "arguments":{}}]},
            {"text":"form done"},
            {"tool_calls":[{"name":"mcp__human__elicit_url", "arguments":{}}]},
            {"text":"url done"},
            {"tool_calls":[{"name":"mcp__human__elicit_slow", "arguments":{}}]},
            {"text":"never"}
        ])
        .to_string(),
    )
    .unwrap();
    let log = home.path().join("mcp.log");
    let cfg = json!({"log": log, "tools": ["elicit", "elicit_url", "elicit_slow"]}).to_string();
    let bin = serde_json::to_string(fake_mcp_bin()).unwrap();
    write_rpc_init(
        home.path(),
        &format!(
            r#"{{ human = {{ command = {bin}, args = {{ "scripted", {} }}, tier = "direct", required = true }} }}"#,
            serde_json::to_string(&cfg).unwrap()
        ),
    );
    let mut cmd = mare_cmd();
    cmd.args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stderr(Stdio::null());
    let mut rpc = RpcClient::spawn_cmd(&mut cmd);

    // Enable capabilities.elicitation without capabilities.ui: both form and url route via mcp.elicitation.
    let init = rpc.call_raw(
        "initialize",
        json!({"protocol_version": "3.0", "capabilities":{"elicitation":true,"approvals":true}}),
        |_| json!(null),
    );
    assert_eq!(init["result"]["capabilities"]["callbacks"]["elicitation"], true, "{init}");
    let sid = init["result"]["session"]["session_id"].as_str().unwrap().to_string();

    // 1. Form mode elicitation -> accept with content
    let mut form_reqs = vec![];
    let form_started = rpc.call_raw("agent.prompt", json!({"session_id": sid, "input": "form"}), |_| json!(null));
    let form_res =
        rpc.call_raw("agent.wait", json!({"session_id": sid, "turn_id": form_started["result"]["turn_id"]}), |m| {
            if m.get("method").and_then(Value::as_str) == Some("mcp.elicitation") {
                form_reqs.push(m["params"].clone());
                json!({"action":"accept","content":{"name":"Ada"}})
            } else {
                json!(null)
            }
        });
    assert_eq!(form_res["result"]["text"], "form done", "{form_res}");
    let tool =
        form_res["result"]["messages"].as_array().unwrap().iter().find(|msg| msg["role"] == "tool_result").unwrap();
    assert_eq!(tool["content"][0]["text"], "accept", "{tool}");
    assert_eq!(form_reqs.len(), 1);
    assert_eq!(form_reqs[0]["server"], "human");
    assert_eq!(form_reqs[0]["mode"], "form");
    assert_eq!(form_reqs[0]["message"], "Your name?");
    assert_eq!(form_reqs[0]["requested_schema"]["required"][0], "name");

    // 2. URL mode elicitation -> decline
    let mut url_reqs = vec![];
    let url_started = rpc.call_raw("agent.prompt", json!({"session_id": sid, "input": "url"}), |_| json!(null));
    let url_res =
        rpc.call_raw("agent.wait", json!({"session_id": sid, "turn_id": url_started["result"]["turn_id"]}), |m| {
            if m.get("method").and_then(Value::as_str) == Some("mcp.elicitation") {
                url_reqs.push(m["params"].clone());
                json!({"action":"decline"})
            } else {
                json!(null)
            }
        });
    assert_eq!(url_res["result"]["text"], "url done", "{url_res}");
    let tool =
        url_res["result"]["messages"].as_array().unwrap().iter().find(|msg| msg["role"] == "tool_result").unwrap();
    assert_eq!(tool["content"][0]["text"], "decline", "{tool}");
    assert_eq!(url_reqs.len(), 1);
    assert_eq!(url_reqs[0]["mode"], "url");
    assert_eq!(url_reqs[0]["url"], "https://example.test/auth");
    assert_eq!(url_reqs[0]["elicitation_id"], "elicit-url-1");

    // 3. Abort while mcp.elicitation is pending sends $/cancel_request for its request id
    let p_id = rpc.request("agent.prompt", json!({"session_id": sid, "input": "slow"}));
    let mut turn4_id = None;
    let elicit_id = loop {
        let m = rpc.read();
        if m["id"] == p_id {
            turn4_id = Some(m["result"]["turn_id"].clone());
        } else if m.get("method").and_then(Value::as_str) == Some("mcp.elicitation") {
            break m["id"].clone();
        }
    };
    let a_id = rpc.request("agent.cancel", json!({"session_id": sid, "turn_id": turn4_id}));
    let (mut saw_cancel, mut saw_abort_done, mut wait_id) = (false, false, None::<u64>);
    if let Some(tid) = turn4_id.clone() {
        wait_id = Some(rpc.request("agent.wait", json!({"session_id": sid, "turn_id": tid})));
    }
    let mut saw_wait_done = false;
    while !(saw_cancel && saw_abort_done && saw_wait_done) {
        let m = rpc.read();
        if m.get("method").and_then(Value::as_str) == Some("$/cancel_request") && m["params"]["id"] == elicit_id {
            saw_cancel = true;
        } else if m["id"] == p_id {
            let tid = m["result"]["turn_id"].clone();
            if wait_id.is_none() {
                wait_id = Some(rpc.request("agent.wait", json!({"session_id": sid, "turn_id": tid})));
            }
        } else if m["id"] == a_id {
            saw_abort_done = true;
        } else if wait_id.is_some_and(|w| m["id"] == w) {
            saw_wait_done = true;
        }
    }
    rpc.shutdown_and_wait();
}

#[tokio::test]
async fn mcp_client_exposes_public_schema_error_and_is_current() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "public-fields");
        let entry = fake.entry(json!({ "tools": ["echo", "huge"], "invalid_large": true }));
        let cfg = servers(json!({ "fake": with(entry, json!({ "tier": "direct", "required": true })) }));
        let h = env.host().builtins(&["mcp"]).config(cfg).no_session().build().await;
        expose(&h);
        wait_until(15, "mcp__fake__echo to register", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return T:get('mcp__fake__echo') ~= nil").await }
        })
        .await;
        global(
            &h,
            "SPEC",
            mare_shared::lua::json_to_lua(
                h.lua(),
                &fake.entry(json!({ "tools": ["echo", "huge"], "invalid_large": true })),
            )
            .unwrap(),
        );
        let (has_schema_err, no_legacy_err, is_current_ok): (bool, bool, bool) = eval(
            &h,
            r#"local c = mare.mcp.connect(SPEC)
               local tools = c:tools()
               c:close()
               local err_field, legacy_field = false, false
               for _, t in ipairs(tools) do
                   if t.name == "huge" then
                       err_field = type(t.schema_error) == "string"
                       legacy_field = t.__mare_schema_error ~= nil
                   end
               end
               local d = T:get("mcp__fake__echo")
               return err_field, legacy_field, type(d.is_current) == "function" and d.is_current() == true"#,
        )
        .await;
        assert!(has_schema_err, "expected public t.schema_error on unrepresentable schema");
        assert!(!no_legacy_err, "t.__mare_schema_error must no longer be exposed");
        assert!(is_current_ok, "expected public d.is_current() returning true");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[test]
fn rpc_mcp_peer_access_and_error_contracts() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    let rich_log = root.path().join("rich.log");
    let lazy_log = root.path().join("lazy.log");
    let rich_cfg = json!({ "log": rich_log, "rich": true, "tools": ["echo"] }).to_string();
    let lazy_cfg = json!({ "log": lazy_log, "tools": ["echo", "other"] }).to_string();
    let bin = serde_json::to_string(fake_mcp_bin()).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        format!(
            r#"
mare.setup {{ model = "faux/echo", peer = {{ allow = {{ "mcp.list_servers", "mcp.list_tools", "mcp.list_resources", "mcp.read_resource", "mcp.list_prompts", "mcp.get_prompt", "mcp.connect", "mcp.reconnect" }} }} }}
mare.plugin("mcp", {{ servers = {{
  rich = {{ command = {bin}, args = {{ "scripted", {} }}, tier = "direct", required = true }},
  lazy = {{ command = {bin}, args = {{ "scripted", {} }}, tier = "deferred" }},
  broken = {{ command = "/nonexistent/mare-mcp-server", tier = "deferred" }}
}} }})
"#,
            serde_json::to_string(&rich_cfg).unwrap(),
            serde_json::to_string(&lazy_cfg).unwrap()
        ),
    )
    .unwrap();

    let env = std::collections::BTreeMap::from([("MARE_HOME".to_string(), home.display().to_string())]);
    let mut client = crate::common::rpc::RpcClient::spawn(
        &["--rpc", "--peer", "--model", "faux/echo", "--no-session"],
        &env,
        root.path(),
    );
    let init = client.call("initialize", json!({ "protocol_version": "3.0", "capabilities": {} }));

    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    let peer_init = peer.call("initialize", json!({ "protocol_version": init["protocol_version"] }));
    let peer_methods = peer_init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in [
        "mcp.list_servers",
        "mcp.list_tools",
        "mcp.list_resources",
        "mcp.read_resource",
        "mcp.list_prompts",
        "mcp.get_prompt",
    ] {
        assert!(peer_methods.iter().any(|v| v == m), "peer should see {m}: {peer_methods:?}");
    }
    for m in ["mcp.connect", "mcp.reconnect"] {
        assert!(!peer_methods.iter().any(|v| v == m), "peer must not see {m}: {peer_methods:?}");
    }
    for legacy in ["mcp.servers", "mcp.list", "mcp.resources", "mcp.read", "mcp.prompts", "mcp.get"] {
        let resp = peer.call(legacy, json!({}));
        assert_eq!(resp["error"]["code"], -32601, "legacy {legacy} must be gone: {resp}");
    }

    let conn_denied = peer.call("mcp.connect", json!({ "server": "lazy" }));
    assert_eq!(conn_denied["error"]["data"]["code"], "denied", "{conn_denied}");
    let reconn_denied = peer.call("mcp.reconnect", json!({ "server": "rich" }));
    assert_eq!(reconn_denied["error"]["data"]["code"], "denied", "{reconn_denied}");

    let servers = peer.call("mcp.list_servers", json!({}));
    assert!(servers.get("error").is_none(), "{servers}");
    assert!(servers["result"]["data"].is_array(), "{servers}");

    let conn_ok = client.call("mcp.connect", json!({ "server": "lazy" }));
    assert_eq!(conn_ok["name"], "lazy", "{conn_ok}");
    assert_eq!(conn_ok["state"], "connected", "{conn_ok}");
    assert!(conn_ok.get("ok").is_none(), "connect returns ServerStatus directly, no ok flag: {conn_ok}");

    let unknown_err = client.call_err("mcp.connect", json!({ "server": "no_such" }));
    assert_eq!(unknown_err["data"]["code"], "mcp.unknown_server", "{unknown_err}");

    let fail_err = client.call_err("mcp.connect", json!({ "server": "broken" }));
    assert_eq!(fail_err["data"]["code"], "mcp.connect_failed", "{fail_err}");

    let tools = peer.call("mcp.list_tools", json!({ "server": "lazy" }));
    assert!(tools.get("error").is_none(), "{tools}");
    let tool_names: Vec<&str> =
        tools["result"]["data"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(tool_names, vec!["echo", "other"], "{tools}");

    let resources = peer.call("mcp.list_resources", json!({ "server": "rich" }));
    assert_eq!(resources["result"]["data"][0]["uri"], "mem://a", "{resources}");
    assert_eq!(resources["result"]["resource_templates"][0]["uriTemplate"], "mem://{x}", "{resources}");

    let read = peer.call("mcp.read_resource", json!({ "server": "rich", "uri": "mem://hi" }));
    assert_eq!(read["result"]["contents"][0]["text"], "body of mem://hi", "{read}");

    let prompts = peer.call("mcp.list_prompts", json!({ "server": "rich" }));
    assert_eq!(prompts["result"]["data"][0]["name"], "greet", "{prompts}");

    let got = peer.call("mcp.get_prompt", json!({ "server": "rich", "name": "greet", "arguments": { "who": "Ada" } }));
    assert_eq!(got["result"]["messages"][0]["content"]["text"], "Hello Ada", "{got}");

    drop(peer);
    client.shutdown_and_wait();
}

#[test]
fn repro_278_mcp_startup_approval_no_responder_and_delayed_attach() {
    // 1. No-responder RPC startup: unapproved project MCP emits non-interactive diagnostic,
    //    clears approval_pending, and never starts the server or blocks turns.
    {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let log = home.path().join("mcp-no-resp.log");
        let stderr_path = home.path().join("rpc-no-resp.stderr");
        let cfg = json!({ "log": log, "tools": ["echo"] }).to_string();
        let mcp_json = json!({
            "mcpServers": {
                "proj": {
                    "command": fake_mcp_bin(),
                    "args": ["scripted", cfg],
                    "tier": "direct",
                    "required": true
                }
            }
        });
        std::fs::write(workspace.join(".mcp.json"), mcp_json.to_string()).unwrap();

        let script = home.path().join("faux-no-resp.json");
        std::fs::write(&script, json!([{"text": "headless ok"}]).to_string()).unwrap();

        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let mut cmd = mare_cmd();
        cmd.args(["--rpc", "--trust", "--yolo", "--model", "faux/echo", "--no-session"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .current_dir(&workspace)
            .stderr(Stdio::from(stderr_file));
        let mut rpc = RpcClient::spawn_cmd(&mut cmd);
        let init = rpc.call_raw("initialize", json!({"protocol_version": "3.0", "capabilities": {}}), |_| json!(null));
        let sid = init["result"]["session"]["session_id"].as_str().unwrap().to_string();

        // Trigger a prompt immediately (agent/start clears approval_pending and emits warning without 3s polling).
        let started = rpc.call_raw("agent.prompt", json!({"session_id": sid, "input": "hi"}), |_| json!(null));
        let waited =
            rpc.call_raw("agent.wait", json!({"session_id": sid, "turn_id": started["result"]["turn_id"]}), |_| {
                json!(null)
            });
        let err_msg = waited["result"]["error"]["message"].as_str().unwrap_or("");
        assert!(
            err_msg.contains("required MCP server proj is not available"),
            "expected unapproved required MCP refusal without hanging, got: {waited}"
        );

        let list = rpc.call("mcp.list_servers", json!({}));
        let srv = list["data"].as_array().unwrap().iter().find(|s| s["name"] == "proj").unwrap();
        assert_eq!(srv["state"], "needs_approval", "unapproved server must stay in needs_approval: {srv}");
        assert!(
            !log.exists() || !std::fs::read_to_string(&log).unwrap().contains("start\n"),
            "unapproved server must not start"
        );
        rpc.shutdown_and_wait();

        let err_log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        assert!(
            err_log.contains("MCP servers not approved yet (not started): proj"),
            "expected non-interactive startup diagnostic on stderr, got: {err_log}"
        );
    }

    // 2. Delayed ui.attach in RPC mode: ui/ready triggers built-in mcp/startup.lua approval dialog
    //    without polling, and approving via ui.select starts the server.
    {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let log = home.path().join("mcp-delayed.log");
        let cfg = json!({ "log": log, "tools": ["echo"] }).to_string();
        let mcp_json = json!({
            "mcpServers": {
                "proj": {
                    "command": fake_mcp_bin(),
                    "args": ["scripted", cfg],
                    "tier": "direct",
                    "required": true
                }
            }
        });
        std::fs::write(workspace.join(".mcp.json"), mcp_json.to_string()).unwrap();

        let script = home.path().join("faux-delayed.json");
        std::fs::write(&script, json!([{"text": "approved ok"}]).to_string()).unwrap();

        let mut cmd = mare_cmd();
        cmd.args(["--rpc", "--trust", "--yolo", "--model", "faux/echo", "--no-session"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .current_dir(&workspace)
            .stderr(Stdio::null());
        let mut rpc = RpcClient::spawn_cmd(&mut cmd);
        let init = rpc.call_raw("initialize", json!({"protocol_version": "3.0", "capabilities": {}}), |_| json!(null));
        let sid = init["result"]["session"]["session_id"].as_str().unwrap().to_string();
        assert!(!log.exists() || !std::fs::read_to_string(&log).unwrap().contains("start\n"));

        // Delayed attach: emits ui/ready -> mcp/startup.lua prompts via ui.select.
        let attach = rpc.call_raw("ui.attach", json!({"session_id": sid, "responder": true}), |_| json!(null));
        assert!(attach.get("error").is_none(), "{attach}");

        let mut approval_prompts = Vec::new();
        let started = rpc.call_raw("agent.prompt", json!({"session_id": sid, "input": "hi"}), |m| {
            if m.get("method").and_then(Value::as_str) == Some("ui.select") {
                approval_prompts.push(m["params"]["title"].as_str().unwrap_or("").to_string());
                json!({ "index": 0 })
            } else {
                json!(null)
            }
        });
        let waited =
            rpc.call_raw("agent.wait", json!({"session_id": sid, "turn_id": started["result"]["turn_id"]}), |m| {
                if m.get("method").and_then(Value::as_str) == Some("ui.select") {
                    approval_prompts.push(m["params"]["title"].as_str().unwrap_or("").to_string());
                    json!({ "index": 0 })
                } else {
                    json!(null)
                }
            });
        assert_eq!(waited["result"]["text"], "approved ok", "{waited}");
        assert!(
            approval_prompts.iter().any(|t| t.contains("Start the MCP server proj")),
            "expected built-in MCP startup ui.select prompt after ui/ready, got: {approval_prompts:?}"
        );
        let log_text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(log_text.contains("start"), "expected approved MCP server to start, log={log_text}");
        rpc.shutdown_and_wait();
    }

    // 3. Same-process transition: headless diagnostic fires first across two unapproved servers
    //    (optional `opt` + required `req`), then UI responder attaches; submitting a prompt while
    //    `opt`'s modal is open waits instead of rejecting `req`, and succeeds once both are approved.
    {
        fn next_ui_select(rpc: &mut RpcClient) -> Value {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for ui.select");
                if let Some(msg) = rpc.read_timeout(rem)
                    && msg.get("method").and_then(Value::as_str) == Some("ui.select")
                {
                    return msg;
                }
            }
        }

        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let log_opt = home.path().join("mcp-opt.log");
        let log_req = home.path().join("mcp-req.log");
        let stderr_path = home.path().join("rpc-transition.stderr");
        let cfg_opt = json!({ "log": log_opt, "tools": ["echo_opt"] }).to_string();
        let cfg_req = json!({ "log": log_req, "tools": ["echo_req"] }).to_string();
        let mcp_json = json!({
            "mcpServers": {
                "opt": {
                    "command": fake_mcp_bin(),
                    "args": ["scripted", cfg_opt],
                    "tier": "direct",
                    "required": false
                },
                "req": {
                    "command": fake_mcp_bin(),
                    "args": ["scripted", cfg_req],
                    "tier": "direct",
                    "required": true
                }
            }
        });
        std::fs::write(workspace.join(".mcp.json"), mcp_json.to_string()).unwrap();

        let script = home.path().join("faux-transition.json");
        std::fs::write(&script, json!([{"text": "approved ok"}]).to_string()).unwrap();

        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let mut cmd = mare_cmd();
        cmd.args(["--rpc", "--trust", "--yolo", "--model", "faux/echo", "--no-session"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .current_dir(&workspace)
            .stderr(Stdio::from(stderr_file));
        let mut rpc = RpcClient::spawn_cmd(&mut cmd);
        let init = rpc.call_raw("initialize", json!({"protocol_version": "3.0", "capabilities": {}}), |_| json!(null));
        let sid = init["result"]["session"]["session_id"].as_str().unwrap().to_string();

        // Wait for non-interactive diagnostic to fire and clear approval_pending on both servers.
        let diag_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let err_log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            if err_log.contains("MCP servers not approved yet (not started): opt, req") {
                break;
            }
            assert!(
                std::time::Instant::now() < diag_deadline,
                "expected non-interactive diagnostic for opt, req; got stderr: {err_log}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let list = rpc.call("mcp.list_servers", json!({}));
        let arr = list["data"].as_array().unwrap();
        for name in ["opt", "req"] {
            let srv = arr.iter().find(|s| s["name"] == name).unwrap();
            assert_eq!(srv["state"], "needs_approval", "{name}: {srv}");
        }

        // Attach UI responder in the same process: ui/ready restores approval_pending on ALL waiting servers.
        let attach = rpc.call_holding("ui.attach", json!({"session_id": sid, "responder": true}));
        assert!(attach.get("error").is_none(), "{attach}");

        // Receive `opt`'s ui.select modal and keep it unanswered while submitting a prompt.
        let select_opt = next_ui_select(&mut rpc);
        assert!(
            select_opt["params"]["title"].as_str().unwrap_or("").contains("Start the MCP server opt"),
            "expected opt approval prompt first, got: {select_opt}"
        );

        let started = rpc.call_holding("agent.prompt", json!({"session_id": sid, "input": "hi"}));
        let turn_id = started["result"]["turn_id"].as_str().expect("turn_id").to_string();
        let wait_id = rpc.request("agent.wait", json!({"session_id": sid, "turn_id": turn_id}));
        let held = rpc.wait_holding_timeout(wait_id, std::time::Duration::from_millis(250));
        assert!(
            held.is_err(),
            "readiness must wait for pending `req` approval while `opt` modal is open, got early result: {held:?}"
        );

        // Approve `opt`, then `req`.
        rpc.send(json!({ "jsonrpc": "2.0", "id": select_opt["id"], "result": { "index": 0 } }));
        let select_req = next_ui_select(&mut rpc);
        assert!(
            select_req["params"]["title"].as_str().unwrap_or("").contains("Start the MCP server req"),
            "expected req approval prompt second, got: {select_req}"
        );
        rpc.send(json!({ "jsonrpc": "2.0", "id": select_req["id"], "result": { "index": 0 } }));

        let waited = rpc.wait_holding(wait_id);
        assert_eq!(waited["result"]["text"], "approved ok", "{waited}");
        for (name, log) in [("opt", &log_opt), ("req", &log_req)] {
            let log_text = std::fs::read_to_string(log).unwrap_or_default();
            assert!(log_text.contains("start"), "expected approved {name} server to start, log={log_text}");
        }
        rpc.shutdown_and_wait();
    }
}
