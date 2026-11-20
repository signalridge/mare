//! RPC methods (`mcp.servers/list/connect/reconnect/resources/read/prompts/get`),
//! `mcp.elicitation` callback forwarding, and public Lua API contracts (`schema_error`, `is_current`).

use super::*;
use std::io::{BufRead, BufReader, Write};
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
    let mut child = mare_cmd()
        .args(["--rpc", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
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

    let servers_res = rpc.call("mcp.list_servers", json!({}), |_| json!(null));
    let rows = servers_res["result"]["data"].as_array().unwrap();
    let by_name: std::collections::HashMap<&str, &Value> =
        rows.iter().map(|s| (s["name"].as_str().unwrap(), s)).collect();
    assert_eq!(by_name["rich"]["state"], "connected", "{servers_res}");
    assert_eq!(by_name["lazy"]["state"], "idle", "{servers_res}");
    assert_eq!(by_name["lazy"]["tools"], 0, "{servers_res}");

    let conn_res = rpc.call("mcp.connect", json!({ "server": "lazy" }), |_| json!(null));
    assert_eq!(conn_res["result"]["state"], "connected", "{conn_res}");
    assert_eq!(conn_res["result"]["tools"], 2, "{conn_res}");

    let list_res = rpc.call("mcp.list_tools", json!({ "server": "lazy" }), |_| json!(null));
    let tool_names: Vec<&str> =
        list_res["result"]["data"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(tool_names, vec!["echo", "other"], "{list_res}");

    let res_list = rpc.call("mcp.list_resources", json!({ "server": "rich" }), |_| json!(null));
    assert_eq!(res_list["result"]["data"][0]["uri"], "mem://a", "{res_list}");
    assert_eq!(res_list["result"]["resource_templates"][0]["uriTemplate"], "mem://{x}", "{res_list}");

    let read_res = rpc.call("mcp.read_resource", json!({ "server": "rich", "uri": "mem://hi" }), |_| json!(null));
    assert_eq!(read_res["result"]["contents"][0]["text"], "body of mem://hi", "{read_res}");

    let prompts_res = rpc.call("mcp.list_prompts", json!({ "server": "rich" }), |_| json!(null));
    assert_eq!(prompts_res["result"]["data"][0]["name"], "greet", "{prompts_res}");

    let get_res =
        rpc.call("mcp.get_prompt", json!({ "server": "rich", "name": "greet", "arguments": { "who": "Ada" } }), |_| {
            json!(null)
        });
    assert_eq!(get_res["result"]["messages"][0]["content"]["text"], "Hello Ada", "{get_res}");

    let reconn_res = rpc.call("mcp.reconnect", json!({ "server": "rich" }), |_| json!(null));
    assert_eq!(reconn_res["result"]["state"], "connected", "{reconn_res}");

    let missing_res = rpc.call("mcp.connect", json!({ "server": "no_such" }), |_| json!(null));
    assert!(missing_res.get("error").is_some(), "{missing_res}");
    assert_eq!(missing_res["error"]["data"]["code"], "mcp.unknown_server", "{missing_res}");

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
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
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let send = |w: &mut std::process::ChildStdin, v: Value| {
        writeln!(w, "{v}").unwrap();
        w.flush().unwrap();
    };
    let read_msg = |r: &mut BufReader<std::process::ChildStdout>| -> Value {
        let mut line = String::new();
        assert!(r.read_line(&mut line).unwrap() > 0, "unexpected RPC EOF");
        serde_json::from_str(&line).unwrap()
    };

    // Enable capabilities.elicitation without capabilities.ui: both form and url route via mcp.elicitation.
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"elicitation":true,"approvals":true}}}),
    );
    let sid = loop {
        let m = read_msg(&mut stdout);
        if m["id"] == 1 {
            assert_eq!(m["result"]["capabilities"]["callbacks"]["elicitation"], true, "{m}");
            break m["result"]["session_id"].as_str().unwrap().to_string();
        }
    };

    // 1. Form mode elicitation -> accept with content
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":2,"method":"agent.prompt","params":{"session_id":sid,"input":"form"}}),
    );
    let mut form_reqs = vec![];
    let mut wait2_sent = false;
    loop {
        let m = read_msg(&mut stdout);
        if m.get("method").and_then(Value::as_str) == Some("mcp.elicitation") {
            form_reqs.push(m["params"].clone());
            send(
                &mut stdin,
                json!({"jsonrpc":"2.0","id":m["id"],"result":{"action":"accept","content":{"name":"Ada"}}}),
            );
        } else if m["id"] == 2 {
            let turn2_id = m["result"]["turn_id"].clone();
            if !wait2_sent {
                wait2_sent = true;
                send(
                    &mut stdin,
                    json!({"jsonrpc":"2.0","id":20,"method":"agent.wait","params":{"session_id":sid,"turn_id":turn2_id}}),
                );
            }
        } else if m["id"] == 20 {
            assert_eq!(m["result"]["text"], "form done", "{m}");
            let tool =
                m["result"]["messages"].as_array().unwrap().iter().find(|msg| msg["role"] == "tool_result").unwrap();
            assert_eq!(tool["content"][0]["text"], "accept", "{tool}");
            break;
        }
    }
    assert_eq!(form_reqs.len(), 1);
    assert_eq!(form_reqs[0]["server"], "human");
    assert_eq!(form_reqs[0]["mode"], "form");
    assert_eq!(form_reqs[0]["message"], "Your name?");
    assert_eq!(form_reqs[0]["requestedSchema"]["required"][0], "name");

    // 2. URL mode elicitation -> decline
    send(&mut stdin, json!({"jsonrpc":"2.0","id":3,"method":"agent.prompt","params":{"session_id":sid,"input":"url"}}));
    let mut url_reqs = vec![];
    loop {
        let m = read_msg(&mut stdout);
        if m.get("method").and_then(Value::as_str) == Some("mcp.elicitation") {
            url_reqs.push(m["params"].clone());
            send(&mut stdin, json!({"jsonrpc":"2.0","id":m["id"],"result":{"action":"decline"}}));
        } else if m["id"] == 3 {
            send(
                &mut stdin,
                json!({"jsonrpc":"2.0","id":30,"method":"agent.wait","params":{"session_id":sid,"turn_id":m["result"]["turn_id"]}}),
            );
        } else if m["id"] == 30 {
            assert_eq!(m["result"]["text"], "url done", "{m}");
            let tool =
                m["result"]["messages"].as_array().unwrap().iter().find(|msg| msg["role"] == "tool_result").unwrap();
            assert_eq!(tool["content"][0]["text"], "decline", "{tool}");
            break;
        }
    }
    assert_eq!(url_reqs.len(), 1);
    assert_eq!(url_reqs[0]["mode"], "url");
    assert_eq!(url_reqs[0]["url"], "https://example.test/auth");
    assert_eq!(url_reqs[0]["elicitationId"], "elicit-url-1");

    // 3. Abort while mcp.elicitation is pending sends $/cancelRequest for its request id
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":4,"method":"agent.prompt","params":{"session_id":sid,"input":"slow"}}),
    );
    let mut turn4_id = None;
    let elicit_id = loop {
        let m = read_msg(&mut stdout);
        if m["id"] == 4 {
            turn4_id = Some(m["result"]["turn_id"].clone());
        } else if m.get("method").and_then(Value::as_str) == Some("mcp.elicitation") {
            break m["id"].clone();
        }
    };
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":5,"method":"agent.cancel","params":{"session_id":sid,"turn_id":turn4_id}}),
    );
    let (mut saw_cancel, mut saw_abort_done, mut saw_wait_done) = (false, false, false);
    let mut wait4_sent = false;
    while !(saw_cancel && saw_abort_done && saw_wait_done) {
        let m = read_msg(&mut stdout);
        if m.get("method").and_then(Value::as_str) == Some("$/cancelRequest") && m["params"]["id"] == elicit_id {
            saw_cancel = true;
        } else if m["id"] == 4 {
            turn4_id = Some(m["result"]["turn_id"].clone());
        } else if m["id"] == 5 {
            saw_abort_done = true;
            if !wait4_sent {
                wait4_sent = true;
                send(
                    &mut stdin,
                    json!({"jsonrpc":"2.0","id":40,"method":"agent.wait","params":{"session_id":sid,"turn_id":turn4_id}}),
                );
            }
        } else if m["id"] == 40 {
            saw_wait_done = true;
        }
    }
    send(&mut stdin, json!({"jsonrpc":"2.0","id":6,"method":"shutdown","params":{}}));
    loop {
        if read_msg(&mut stdout)["id"] == 6 {
            break;
        }
    }
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn mcp_client_exposes_public_schema_error_and_is_current() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "public-fields");
        let entry = fake.entry(json!({ "tools": ["echo", "huge"], "invalid_large": true }));
        let cfg = servers(json!({ "fake": with(entry, json!({ "tier": "direct", "required": true })) }));
        let h = env.host().config(cfg).no_session().build().await;
        expose(&h);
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
    let init = client.call("initialize", json!({ "capabilities": {} }));

    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    let peer_init = peer.call("initialize", json!({ "protocolVersion": init["protocolVersion"] }));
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
