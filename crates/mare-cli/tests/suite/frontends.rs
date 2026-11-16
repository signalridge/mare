//! Process-level frontends against the real binary: `--rpc` (stdlib Python client), ACP over
//! stdio, the headless `--json` event contract, and terminal restore under a PTY.

use std::io::BufReader;
use std::process::Stdio;

use crate::common::*;
use serde_json::{Value, json};

mod acp;
mod doctor;
mod headless;
mod rpc;
mod rpc_lifecycle;
mod signals;
mod terminal;

#[cfg(target_os = "linux")]
mod headless_pressure;

#[test]
fn generic_service_rpc_registration_callbacks_and_owned_lifecycle() {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    enum ServiceReply {
        Result(Value),
        Silent,
    }
    type ServiceHandler = Box<dyn FnMut(&mut crate::common::rpc::RpcClient, &Value) -> ServiceReply>;

    let callbacks: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
    let default_handler = || -> ServiceHandler {
        Box::new(|_, msg| {
            let reg_id = msg["params"]["registration_id"].as_str().unwrap();
            let text = msg["params"]["arguments"]["text"].as_str().unwrap();
            ServiceReply::Result(json!(format!("{reg_id}:{text}")))
        })
    };
    let handler: Rc<RefCell<ServiceHandler>> = Rc::new(RefCell::new(default_handler()));

    let schema = |properties: Value, required: &[&str]| -> Value {
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    };

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        "mare.setup { peer = { allow = {\"services.*\",\"rpc-demo.echo\",\"rpc-wide.*\",\"service-register:peer-demo\"} } }\n",
    )
    .unwrap();
    std::fs::write(
        home.join("config/plugins/variant-probe.lua"),
        r#"local variant={oneOf={
  {type="object",properties={kind={const="a"},x={type="array"}},required={"kind","x"},additionalProperties=false},
  {type="object",properties={kind={const="b"},x={type="object"}},required={"kind","x"},additionalProperties=false}}}
return {name="variant-probe",provide={"variant-probe"},contracts={["variant-probe"]={methods={get={doc="variant",expose="both",
    params={type="object",properties={kind={type="string"}},required={"kind"},additionalProperties=false},
    order={"kind"},result=variant},
    take={doc="shapes",expose="both",params={type="object",properties={x={type="object"},ys={type="array"}},required={"x","ys"},additionalProperties=false},
      order={"x","ys"},result={type="string"}},
    forward={doc="call a remote provider",expose="both",result={type="object"}}}}},apply=function(ctx)
    ctx:provide("variant-probe",{get=function(_,_,kind) return {kind=kind,x={}} end,
      take=function(_,_,x,ys) return "taken" end,
      forward=function() return ctx:inject("rpc-array"):take({}) end})
end}
"#,
    )
    .unwrap();
    std::fs::write(
        home.join("config/plugins/service-probe.lua"),
        r#"return {name="service-probe",provide={"lua-probe"},contracts={["lua-probe"]={methods={run={doc="probe",expose="both",
    params={type="object",properties={text={type="string"},confined={type="boolean"}},required={"text"},additionalProperties=false},
    order={"..."},result={type="string"}}}}},apply=function(ctx)
    local service={run=function(_,_,arguments)
        local function invoke()return ctx:inject("rpc-demo"):echo(arguments.text)end
        if arguments.confined then
            return mare.exec.run({tool="service-probe",call_id="confined",sandbox={level="read-only",network=false}},invoke)
        end
        return invoke()
    end}
    ctx:provide("lua-probe",service)
end}
"#,
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client = crate::common::rpc::RpcClient::spawn(
        &["--rpc", "--peer", "--yolo", "--model", "faux/echo", "--no-session"],
        &env,
        root.path(),
    );
    let cb_clone = callbacks.clone();
    let h_clone = handler.clone();
    client.on_method = Some(Box::new(move |c, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("service.call") {
            cb_clone.borrow_mut().push(msg.clone());
            let reply = (h_clone.borrow_mut())(c, msg);
            if let ServiceReply::Result(val) = reply {
                c.send(json!({ "id": msg["id"], "result": val }));
            }
            return true;
        }
        false
    }));

    let owner_only = json!({
        "parameters": schema(json!({ "text": { "type": "string" } }), &["text"]),
        "result": { "type": "string" },
        "param_order": ["text"],
    });
    let mut echo = owner_only.clone();
    echo["access"] = json!("peer");
    let roundtrip = json!({
        "parameters": schema(json!({ "value": {} }), &["value"]),
        "result": {},
        "param_order": ["value"],
    });
    let definition = json!({
        "name": "rpc-demo",
        "methods": { "echo": echo, "roundtrip": roundtrip },
    });

    let refused = |c: &mut crate::common::rpc::RpcClient, method: &str, params: Value, text: Option<&str>| {
        let err = c.call_err(method, params);
        if let Some(expected) = text {
            assert!(err.to_string().contains(expected), "expected {expected:?} in {err}");
        }
    };
    let invoke = |c: &mut crate::common::rpc::RpcClient, method: &str, arguments: Value| -> Value {
        c.call("services.call", json!({ "service": "rpc-demo", "method": method, "arguments": arguments }))
    };

    let initialized =
        client.call("initialize", json!({ "capabilities": { "services": true }, "callbackTimeoutMs": 1500 }));
    let advertised = initialized["capabilities"]["methods"].as_array().unwrap();
    for method in ["services.list", "services.call", "services.register", "services.unregister"] {
        assert!(advertised.iter().any(|m| m == method), "{initialized}");
    }
    for (kind, x) in [("a", json!([])), ("b", json!({}))] {
        let got = client.call(
            "services.call",
            json!({ "service": "variant-probe", "method": "get", "arguments": { "kind": kind } }),
        );
        assert_eq!(got, json!({ "kind": kind, "x": x }), "{got}");
    }
    assert_eq!(
        client.call(
            "services.call",
            json!({ "service": "variant-probe", "method": "take", "arguments": { "x": {}, "ys": [] } })
        ),
        json!("taken")
    );
    refused(
        &mut client,
        "services.call",
        json!({ "service": "variant-probe", "method": "take", "arguments": { "x": [], "ys": [] } }),
        Some("invalid_arguments"),
    );
    refused(
        &mut client,
        "services.call",
        json!({ "service": "variant-probe", "method": "take", "arguments": { "x": {}, "ys": {} } }),
        Some("invalid_arguments"),
    );

    let items = json!({
        "parameters": schema(json!({ "items": { "type": "array" } }), &["items"]),
        "result": { "type": "object" },
        "param_order": ["items"],
    });
    let array_service = client.call("services.register", json!({ "name": "rpc-array", "methods": { "take": items } }));
    *handler.borrow_mut() = Box::new(|_, msg| ServiceReply::Result(msg["params"]["arguments"].clone()));
    assert_eq!(
        client.call("services.call", json!({ "service": "variant-probe", "method": "forward", "arguments": {} })),
        json!({ "items": [] })
    );
    *handler.borrow_mut() = default_handler();
    assert_eq!(client.call("services.unregister", json!({ "id": array_service["id"] }))["removed"], json!(true));

    let either = json!({ "oneOf": [{ "oneOf": [{}] }, { "type": "array", "const": [1] }] });
    let echo_v = json!({
        "parameters": schema(json!({ "v": either }), &["v"]),
        "result": either,
        "param_order": ["v"],
    });
    let either_service =
        client.call("services.register", json!({ "name": "rpc-either", "methods": { "echo": echo_v } }));
    *handler.borrow_mut() = Box::new(|_, msg| ServiceReply::Result(msg["params"]["arguments"]["v"].clone()));
    let forwarded =
        client.call("services.call", json!({ "service": "rpc-either", "method": "echo", "arguments": { "v": {} } }));
    assert_eq!(callbacks.borrow().last().unwrap()["params"]["arguments"], json!({ "v": {} }));
    assert_eq!(forwarded, json!({}));
    *handler.borrow_mut() = default_handler();
    assert_eq!(client.call("services.unregister", json!({ "id": either_service["id"] }))["removed"], json!(true));

    for (field, value) in [("access", "owner"), ("scope", "global"), ("expose", "sideways")] {
        let mut bad_method = echo.clone();
        bad_method[field] = json!(value);
        refused(
            &mut client,
            "services.register",
            json!({ "name": "rpc-bad", "methods": { "m": bad_method } }),
            None,
        );
    }
    assert!(client.call("services.list", json!({})).as_array().unwrap().iter().all(|row| row["name"] != "rpc-bad"));
    client.call("services.register", json!({ "name": "rpc-wide", "methods": { "open": echo, "owner": owner_only } }));

    let first = client.call("services.register", definition.clone());
    let first_id = first["id"].as_str().unwrap().to_string();
    assert_eq!(invoke(&mut client, "echo", json!({ "text": "hello" })), json!(format!("{first_id}:hello")));
    let rpc_caller = callbacks.borrow().last().unwrap()["params"]["caller_id"].clone();
    assert_eq!(
        client
            .call("services.call", json!({ "service": "lua-probe", "method": "run", "arguments": { "text": "Lua" } })),
        json!(format!("{first_id}:Lua"))
    );
    assert_ne!(
        callbacks.borrow().last().unwrap()["params"]["caller_id"],
        rpc_caller,
        "native Lua caller identity was replaced by the RPC caller"
    );
    let count = callbacks.borrow().len();
    refused(
        &mut client,
        "services.call",
        json!({ "service": "lua-probe", "method": "run", "arguments": { "text": "must stay confined", "confined": true } }),
        Some("unconfined"),
    );
    assert_eq!(callbacks.borrow().len(), count, "a local wrapper bypassed remote-backend confinement");
    assert_eq!(
        client.call("services.list", json!({})).as_array().unwrap().iter().find(|r| r["name"] == "rpc-demo").unwrap()["methods"]
            ["echo"]["unconfined"],
        json!(true)
    );
    refused(
        &mut client,
        "services.call",
        json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": 12 } }),
        None,
    );
    refused(
        &mut client,
        "services.call",
        json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "hello", "unknown": true } }),
        None,
    );
    refused(
        &mut client,
        "services.call",
        json!({ "service": "rpc-demo", "method": "_private", "arguments": {} }),
        None,
    );
    refused(&mut client, "services.register", definition.clone(), Some("replacement must be explicit"));
    let mut replace_def = definition.clone();
    replace_def["replace"] = json!(true);
    let replacement = client.call("services.register", replace_def);
    let replacement_id = replacement["id"].as_str().unwrap().to_string();
    assert_eq!(invoke(&mut client, "echo", json!({ "text": "new" })), json!(format!("{replacement_id}:new")));
    assert_eq!(client.call("services.unregister", json!({ "id": replacement["id"] }))["removed"], json!(true));
    assert_eq!(invoke(&mut client, "echo", json!({ "text": "fallback" })), json!(format!("{first_id}:fallback")));
    assert_eq!(client.call("services.unregister", json!({ "id": replacement["id"] }))["removed"], json!(false));

    let usage_methods = ["get", "totals", "context_tokens", "set_context", "cost_text", "rate_limits", "quota_lines"];
    refused(
        &mut client,
        "services.register",
        json!({ "name": "usage", "replace": true, "methods": { "get": {} } }),
        None,
    );
    let bad_usage_methods: serde_json::Map<String, Value> = usage_methods
        .iter()
        .map(|&m| (m.to_string(), if m == "get" { json!({ "result": { "type": "string" } }) } else { json!({}) }))
        .collect();
    refused(
        &mut client,
        "services.register",
        json!({ "name": "usage", "replace": true, "methods": bad_usage_methods }),
        Some("differs"),
    );
    let empty_usage_methods: serde_json::Map<String, Value> =
        usage_methods.iter().map(|&m| (m.to_string(), json!({}))).collect();
    let remote_usage =
        client.call("services.register", json!({ "name": "usage", "replace": true, "methods": empty_usage_methods }));
    let listed = client
        .call("services.list", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "usage")
        .unwrap()["methods"]["get"]
        .clone();
    assert!(listed["scope"] == "session" && listed["unconfined"] == true, "{listed}");
    let session = initialized["session_id"].as_str().unwrap().to_string();
    let totals = json!({
        "input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "cost": 0,
        "requests": 0, "subscription_requests": 0, "side_requests": 0,
        "last_context": 0, "last_cache_read": 0,
    });
    let totals_clone = totals.clone();
    *handler.borrow_mut() = Box::new(move |_, _| {
        ServiceReply::Result(json!({ "totals": totals_clone, "context_tokens": 7, "rate_limits": {} }))
    });
    assert_eq!(client.call("usage.get", json!({ "session_id": session }))["context_tokens"], json!(7));

    let switch_replies: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
    let switch_replies_clone = switch_replies.clone();
    let session_clone = session.clone();
    let totals_clone2 = totals.clone();
    *handler.borrow_mut() = Box::new(move |c, msg| {
        let method = msg["params"]["method"].as_str().unwrap();
        if method != "get" {
            let val = match method {
                "totals" => totals_clone2.clone(),
                "context_tokens" => json!(0),
                "set_context" => json!({}),
                "cost_text" => json!("$0"),
                "rate_limits" => json!({}),
                other => panic!("unexpected usage method {other}"),
            };
            return ServiceReply::Result(val);
        }
        assert_eq!(
            msg["params"].get("session_id").and_then(Value::as_str),
            Some(session_clone.as_str()),
            "the callback names the bound session"
        );
        let switched = c.request("session.new", json!({}));
        loop {
            let reply = c.read();
            if reply.get("id").and_then(Value::as_u64) == Some(switched) {
                switch_replies_clone.borrow_mut().push(reply);
                break;
            }
            c.dispatch(reply);
        }
        ServiceReply::Result(json!({ "totals": totals_clone2, "context_tokens": 7, "rate_limits": {} }))
    });
    assert_eq!(client.call("usage.get", json!({ "session_id": session }))["context_tokens"], json!(7));
    assert!(
        switch_replies.borrow()[0]["error"]["message"].as_str().is_some_and(|m| m.contains("retry")),
        "{:?}",
        switch_replies.borrow()
    );
    let switched_to = client.call("session.new", json!({}));
    assert!(!switched_to.is_null(), "the switch succeeds once the bound call is done");
    let session = switched_to["id"].as_str().unwrap().to_string();
    *handler.borrow_mut() = Box::new(|_, msg| ServiceReply::Result(msg["params"]["arguments"]["text"].clone()));
    let mut where_method = echo.clone();
    where_method["scope"] = json!("session");
    client.call("services.register", json!({ "name": "rpc-session", "methods": { "where": where_method } }));
    refused(
        &mut client,
        "services.call",
        json!({ "service": "rpc-session", "method": "where", "arguments": { "text": "x" } }),
        Some("session_id"),
    );
    client.call(
        "services.call",
        json!({ "service": "rpc-session", "method": "where", "arguments": { "text": "x", "session_id": session } }),
    );
    assert_eq!(callbacks.borrow().last().unwrap()["params"]["session_id"], session);
    *handler.borrow_mut() = default_handler();
    assert_eq!(client.call("services.unregister", json!({ "id": remote_usage["id"] }))["removed"], json!(true));

    refused(
        &mut client,
        "services.register",
        json!({ "name": "theme", "replace": true, "methods": { "get": {} } }),
        Some("registration"),
    );
    refused(
        &mut client,
        "services.register",
        json!({ "name": "llm", "replace": true, "methods": { "get_model": {} } }),
        Some("spi"),
    );
    let mut bad_schema_echo = echo.clone();
    bad_schema_echo["parameters"] = json!({ "type": "object", "bogus": true });
    let mut bad_order_echo = echo.clone();
    bad_order_echo["param_order"] = json!(["missing"]);
    for bad in [
        json!({ "name": "_private", "methods": { "echo": echo } }),
        json!({ "name": "allowed.private", "methods": { "echo": echo } }),
        json!({ "name": "bad-schema", "methods": { "echo": bad_schema_echo } }),
        json!({ "name": "bad-order", "methods": { "echo": bad_order_echo } }),
    ] {
        refused(&mut client, "services.register", bad, None);
    }

    let before = callbacks.borrow().len();
    *handler.borrow_mut() = Box::new(|_, msg| ServiceReply::Result(msg["params"]["arguments"]["value"].clone()));
    for value in [json!(null), json!([]), json!({}), json!({ "a": [], "b": null }), json!("日本語")] {
        assert_eq!(invoke(&mut client, "roundtrip", json!({ "value": value })), value);
    }
    assert_eq!(callbacks.borrow().len(), before + 5);

    *handler.borrow_mut() = Box::new(|_, _| ServiceReply::Result(json!(12)));
    refused(
        &mut client,
        "services.call",
        json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "wrong result" } }),
        Some("invalid service result"),
    );

    *handler.borrow_mut() = Box::new(|c, msg| {
        c.send(json!({ "id": msg["id"] }));
        ServiceReply::Silent
    });
    refused(
        &mut client,
        "services.call",
        json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "missing reply value" } }),
        Some("\"internal\""),
    );

    *handler.borrow_mut() = Box::new(|_, _| ServiceReply::Silent);
    refused(
        &mut client,
        "services.call",
        json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "timeout" } }),
        Some("timed out"),
    );

    let request = client.request(
        "services.call",
        json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "cancel" } }),
    );
    let callback = loop {
        let msg = client.read();
        if msg.get("method").and_then(Value::as_str) == Some("service.call") {
            break msg;
        }
        client.dispatch(msg);
    };
    client.send(json!({ "method": "$/cancelRequest", "params": { "id": request } }));
    let mut cancelled = false;
    loop {
        let reply = client.read();
        if reply.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
            && reply["params"]["id"] == callback["id"]
        {
            cancelled = true;
        }
        if reply.get("id").and_then(Value::as_u64) == Some(request) {
            assert_eq!(reply["error"]["code"], json!(-32800), "{reply}");
            break;
        }
        client.dispatch(reply);
    }
    assert!(cancelled, "request cancellation did not cancel its reverse callback");
    client.send(json!({ "id": callback["id"], "result": "late" }));
    *handler.borrow_mut() = default_handler();
    assert_eq!(
        invoke(&mut client, "echo", json!({ "text": "after cancel" })),
        json!(format!("{first_id}:after cancel"))
    );

    {
        let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
        peer.call(
            "initialize",
            json!({ "protocolVersion": initialized["protocolVersion"], "capabilities": { "services": true } }),
        );
        let listed = peer.call("services.list", json!({}))["result"].clone();
        let rows: Vec<(&str, Vec<&str>)> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let mut methods: Vec<&str> = row["methods"].as_object().unwrap().keys().map(String::as_str).collect();
                methods.sort();
                (row["name"].as_str().unwrap(), methods)
            })
            .collect();
        assert_eq!(rows, vec![("rpc-demo", vec!["echo"]), ("rpc-wide", vec!["open"])], "{listed}");
        let owner_call = peer.call(
            "services.call",
            json!({ "service": "rpc-wide", "method": "owner", "arguments": { "text": "x" } }),
        );
        assert!(
            matches!(owner_call["error"]["data"]["code"].as_str(), Some("denied" | "method_not_found")),
            "{owner_call}"
        );
        let opened = peer.call(
            "services.call",
            json!({ "service": "rpc-wide", "method": "open", "arguments": { "text": "x" } }),
        );
        assert_eq!(opened["error"]["data"]["code"], "timed_out", "{opened}");
        assert!(
            peer.call(
                "services.call",
                json!({ "service": "rpc-demo", "method": "roundtrip", "arguments": { "value": "secret" } }),
            )
            .get("error")
            .is_some()
        );
        assert!(
            peer.call("rpc-demo.roundtrip", json!({ "value": "secret" })).get("error").is_some(),
            "the direct route applies the same grant"
        );
        assert_eq!(peer.call("services.unregister", json!({ "id": first_id }))["result"]["removed"], json!(false));
        peer.call("services.register", json!({ "name": "peer-demo", "methods": { "echo": echo } }));
        assert!(
            client.call("services.list", json!({})).as_array().unwrap().iter().any(|row| row["name"] == "peer-demo")
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while client.call("services.list", json!({})).as_array().unwrap().iter().any(|row| row["name"] == "peer-demo") {
        assert!(Instant::now() < deadline, "disconnected provider survived");
        // sleep-ok: polling interval waiting for disconnected peer's service registration to clear
        std::thread::sleep(Duration::from_millis(10));
    }

    *handler.borrow_mut() = Box::new(|_, _| ServiceReply::Silent);
    let inflight = client.request(
        "services.call",
        json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "withdraw capability" } }),
    );
    let callback = loop {
        let msg = client.read();
        if msg.get("method").and_then(Value::as_str) == Some("service.call") {
            break msg;
        }
        client.dispatch(msg);
    };
    let withdrawn = client.request("initialize", json!({ "capabilities": { "services": false } }));
    let mut pending = std::collections::HashSet::from([inflight, withdrawn]);
    while !pending.is_empty() {
        let reply = client.read();
        if let Some(id) = reply.get("id").and_then(Value::as_u64)
            && pending.remove(&id)
        {
            if id == inflight {
                assert!(reply.get("error").is_some(), "{reply}");
            } else {
                assert_eq!(reply["result"]["capabilities"]["callbacks"]["services"], json!(false), "{reply}");
            }
        } else {
            client.dispatch(reply);
        }
    }
    client.send(json!({ "id": callback["id"], "result": "late after withdrawal" }));
    assert!(client.call("services.list", json!({})).as_array().unwrap().iter().all(|row| row["name"] != "rpc-demo"));
    refused(&mut client, "services.register", definition.clone(), Some("capability"));
    client.call("initialize", json!({ "capabilities": { "services": true } }));
    client.call("services.register", definition);
    assert_eq!(client.call("services.unregister", json!({ "id": first_id }))["removed"], json!(false));
    client.shutdown_and_wait();
}

#[test]
fn contract_methods_session_addressing_and_indirect_peer_authorization() {
    use std::collections::{BTreeMap, BTreeSet};

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        r#"mare.setup { peer = { allow = {"llm.list_models", "usage.get", "options.set", "command.run", "llm.logout", "llm.set_effort", "relay.*"} } }
"#,
    )
    .unwrap();
    std::fs::write(
        home.join("config/plugins/relay.lua"),
        r#"return {name = "relay", inject = {"llm"}, provide = {"relay"}, contracts = {relay = {methods = {
    logout = {doc = "log out on behalf of the caller", expose = "both", access = "peer",
        params = {type = "object", properties = {provider = {type = "string"}}, required = {"provider"},
            additionalProperties = false}, order = {"provider"}, result = {type = "object"}},
    logout_later = {doc = "log out from a task branch", expose = "both", access = "peer",
        params = {type = "object", properties = {provider = {type = "string"}}, required = {"provider"},
            additionalProperties = false}, order = {"provider"}, result = {type = "object"}},
}}}, apply = function(ctx)
    ctx:provide("relay", {
        logout = function(_, _, provider) return ctx.llm:logout(provider) end,
        logout_later = function(_, _, provider)
            local _, ok, err = mare.task.select(function() return pcall(ctx.llm.logout, ctx.llm, provider) end)
            if not ok then error(err, 0) end
            return err
        end,
    })
end}
"#,
    )
    .unwrap();
    let script = root.path().join("faux.json");
    std::fs::write(&script, "[]").unwrap();
    let env = BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--yolo", "--model", "faux/echo"], &env, root.path());
    let initialized = client.call("initialize", json!({ "capabilities": { "ui": true } }));
    let session = initialized["session_id"].as_str().expect("non-empty session_id").to_string();
    assert!(!session.is_empty(), "{initialized}");

    let usage = client.call("usage.get", json!({ "session_id": session }));
    let keys: BTreeSet<&str> = usage.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, BTreeSet::from(["totals", "context_tokens", "rate_limits"]), "{usage}");
    let err = client.call_err("usage.get", json!({}));
    assert!(err.to_string().contains("session_id"), "{err}");
    let err = client.call_err("usage.get", json!({ "session_id": "no-such-session" }));
    assert!(err.to_string().contains("not open"), "{err}");
    assert_eq!(client.call("llm.get_model", json!({ "session_id": session }))["ref"], "faux/echo");

    assert_eq!(
        client.call("llm.login", json!({ "provider": "openai", "method": "api_key", "key": "sk-contract-test" }),),
        json!({})
    );

    let openai_logged_in = |c: &mut crate::common::rpc::RpcClient| -> bool {
        let providers = c.call("llm.list_providers", json!({}));
        providers["data"].as_array().unwrap().iter().find(|p| p["provider"] == "openai").unwrap()["logged_in"]
            .as_bool()
            .unwrap()
    };
    assert!(openai_logged_in(&mut client));

    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    peer.call("initialize", json!({ "protocolVersion": initialized["protocolVersion"] }));
    assert!(peer.call("llm.list_models", json!({})).get("result").is_some());

    let denied = peer.call("llm.logout", json!({ "provider": "openai" }));
    assert_eq!(denied["error"]["data"]["code"], "denied", "{denied}");

    let model = peer.call("options.set", json!({ "values": { "model": "faux/echo" } }));
    assert!(model["error"]["message"].as_str().is_some_and(|m| m.contains("llm.set_model")), "{model}");

    let ran = peer.call("command.run", json!({ "text": "/logout openai" }));
    assert!(ran["error"]["message"].as_str().is_some_and(|m| m.contains("not allowed")), "{ran}");

    let relayed = peer.call("relay.logout", json!({ "provider": "openai" }));
    assert!(relayed.get("error").is_some() && relayed["error"].to_string().contains("denied"), "{relayed}");

    let effort =
        peer.call("llm.set_effort", json!({ "effort": "high", "persistence": "session", "session_id": session }));
    assert_eq!(effort.get("result"), Some(&json!({})), "{effort}");

    let relayed = peer.call("relay.logout_later", json!({ "provider": "openai" }));
    assert!(relayed.get("error").is_some() && relayed["error"].to_string().contains("denied"), "{relayed}");
    assert!(openai_logged_in(&mut client), "a peer removed a credential through a service");

    client.notices.clear();
    client.call("command.run", json!({ "text": "/logout openai" }));
    while !client.notices.iter().any(|n| n.to_string().contains("Logged out")) {
        let msg = client.read();
        client.dispatch(msg);
    }
    assert!(!openai_logged_in(&mut client));

    drop(peer);
    client.shutdown_and_wait();
}

#[test]
fn structured_errors_reach_lua_and_rpc_callers_as_one_value() {
    use std::collections::{BTreeMap, BTreeSet};

    let probe_lua = r#"
local LONG = string.rep("x", 5000)
local KIND = {type="object",properties={kind={type="string"}},required={"kind"},additionalProperties=false}
return {name="err-probe",provide={"err-probe"},contracts={["err-probe"]={
  errors={
    too_large={doc="the input is over the limit",data={type="object",properties={max_chars={type="integer"},
      actual_chars={type="integer"}},required={"max_chars","actual_chars"},additionalProperties=false}},
    backend_down={doc="the backend does not answer"}},
  methods={
    raise={doc="raise one kind of error",expose="both",errors={"too_large","backend_down"},params=KIND,
      order={"kind"},result={type="string"}},
    quiet={doc="declares no errors of its own",expose="both",errors={},params=KIND,order={"kind"},
      result={type="string"}}}}},
  apply=function(ctx)
    local function raise(_,_,kind)
      if kind=="declared" then error({code="err-probe.too_large",message="input is too large",data={max_chars=4,actual_chars=9}})
      elseif kind=="returned" then return nil,{code="err-probe.too_large",message="returned, not raised",data={max_chars=1,actual_chars=2}}
      elseif kind=="core" then error({code="unavailable",message="backend is down"})
      elseif kind=="down" then error({code="err-probe.backend_down",message="no answer"})
      elseif kind=="undeclared" then error({code="err-probe.secret_kind",message="never declared s3cret",data={token="s3cret"}})
      elseif kind=="foreign" then error({code="other.too_large",message="another service's code s3cret"})
      elseif kind=="unencodable" then error({code="err-probe.too_large",message="bad data s3cret",data={f=function() end}})
      elseif kind=="baddata" then error({code="err-probe.too_large",message="data off its schema s3cret",data={max_chars="four",actual_chars=9}})
      elseif kind=="downdata" then error({code="err-probe.backend_down",message="data it does not declare s3cret",data={host="s3cret"}})
      elseif kind=="multiline" then error({code="err-probe.too_large",message="line one\nline two",data={max_chars=1,actual_chars=2}})
      elseif kind=="nocode" then error({kind="rate_limit",message="a table without a code s3cret"})
      elseif kind=="plain" then error("plain failure s3cret\nwith a second line")
      elseif kind=="long" then error(LONG.."s3cret")
      end
      return "ok"
    end
    ctx:provide("err-probe",{raise=raise,quiet=raise})
  end}
"#;

    let caller_lua = r#"
local KIND = {type="object",properties={kind={type="string"},method={type="string"},how={type="string"}},required={"kind","method","how"},additionalProperties=false}
return {name="err-caller",provide={"err-caller","err-outer"},contracts={
  ["err-caller"]={methods={catch={doc="call err-probe and report the error",expose="both",params=KIND,
    order={"kind","method","how"},result={type="object"}}}},
  ["err-outer"]={methods={wrap={doc="call err-probe.raise and let its error propagate",expose="both",
    params={type="object",properties={kind={type="string"}},required={"kind"},additionalProperties=false},
    order={"kind"},result={type="string"}}}}},
  apply=function(ctx)
    local function attempt(kind,method,how)
      if how=="call_service" then return pcall(ctx.call_service,ctx,"err-probe",method,{kind=kind}) end
      local p=ctx:inject("err-probe")
      if how=="exec_run" then
        return pcall(mare.exec.run,{tool="err-caller",call_id="c1",sandbox="danger-full-access"},function() return p[method](p,kind) end)
      end
      return pcall(function() return p[method](p,kind) end)
    end
    ctx:provide("err-caller",{catch=function(_,_,kind,method,how)
      local ok,e=attempt(kind,method,how)
      assert(not ok,"err-probe did not fail")
      assert(type(e)=="table","a Lua caller catches a table through "..how..", got "..type(e))
      return {code=e.code,message=e.message,data=e.data,text=tostring(e)}
    end})
    ctx:provide("err-outer",{wrap=function(_,_,kind) return ctx:inject("err-probe"):raise(kind) end})
  end}
"#;

    let llm_lua = r#"
local MODE = "off"
return {name="err-llm",provide={"err-llm"},contracts={["err-llm"]={methods={mode={doc="set the mode",expose="both",
    params={type="object",properties={mode={type="string"}},required={"mode"},additionalProperties=false},
    order={"mode"},result={type="string"}}}}},
  apply=function(ctx)
    local lib=require("mare_lib")
    ctx:on_local("llm/model-changing",function(ev)
      if ev.model.ref~="faux/echo2" then return end
      if MODE=="refuse" then ev.refuse("echo2 is not admitted here") end
      if MODE=="crash" then error("listener crashed s3cret") end
    end)
    ctx.llm:register_provider({name="errp",default_model="m",models={{id="m",name="M"}},
      is_configured=function() return true end,
      stream=function() error("no stream") end,
      login=function()
        if MODE=="decline" then lib.fail("llm.login_failed","the user declined") end
        error("login crashed s3cret")
      end})
    ctx:provide("err-llm",{mode=function(_,_,mode) MODE=mode return mode end})
  end}
"#;

    let internal = ["undeclared", "foreign", "unencodable", "baddata", "downdata", "nocode", "plain", "long"];

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(home.join("config/init.lua"), "").unwrap();
    std::fs::write(home.join("config/plugins/err-probe.lua"), probe_lua).unwrap();
    std::fs::write(home.join("config/plugins/err-caller.lua"), caller_lua).unwrap();
    std::fs::write(home.join("config/plugins/err-llm.lua"), llm_lua).unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, root.path());
    client.on_method = Some(Box::new(|c, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("service.call") {
            let kind = msg["params"]["arguments"]["kind"].as_str().unwrap_or("");
            let error = if kind == "coded" {
                json!({ "code": -32000, "message": "backend is down", "data": { "code": "unavailable" } })
            } else {
                json!({ "code": -32000, "message": "remote failure s3cret" })
            };
            c.send(json!({ "id": msg["id"], "error": error }));
            return true;
        }
        false
    }));

    let call_error = |c: &mut crate::common::rpc::RpcClient, service: &str, method: &str, arguments: Value| -> Value {
        c.call_err("services.call", json!({ "service": service, "method": method, "arguments": arguments }))
    };
    let lua = |c: &mut crate::common::rpc::RpcClient, kind: &str, method: &str, how: &str| -> Value {
        c.call(
            "services.call",
            json!({
                "service": "err-caller",
                "method": "catch",
                "arguments": { "kind": kind, "method": method, "how": how },
            }),
        )
    };
    let set_mode = |c: &mut crate::common::rpc::RpcClient, value: &str| {
        c.call("services.call", json!({ "service": "err-llm", "method": "mode", "arguments": { "mode": value } }));
    };
    let hidden = |error: &Value, label: &str| {
        assert!(error["code"] == -32603 && error["data"] == json!({ "code": "internal" }), "{label}: {error}");
        assert_eq!(error["message"], format!("{label} failed (details are in the log)"), "{label}: {error}");
        assert!(!error.to_string().contains("s3cret"), "{label}: {error}");
    };

    let initialized = client.call("initialize", json!({ "capabilities": { "services": true } }));
    let session = initialized["session_id"].as_str().unwrap().to_string();
    let listed = client
        .call("services.list", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "err-probe")
        .unwrap()
        .clone();
    assert_eq!(listed["errors"]["err-probe.too_large"]["doc"], "the input is over the limit", "{listed}");
    assert_eq!(
        listed["errors"]["err-probe.too_large"]["data"]["required"],
        json!(["max_chars", "actual_chars"]),
        "{listed}"
    );
    assert_eq!(listed["errors"]["err-probe.backend_down"], json!({ "doc": "the backend does not answer" }), "{listed}");
    assert_eq!(
        listed["methods"]["raise"]["errors"],
        json!(["err-probe.backend_down", "err-probe.too_large"]),
        "{listed}"
    );

    let error = call_error(&mut client, "err-probe", "raise", json!({ "kind": "declared" }));
    assert_eq!(error["code"], -32000, "{error}");
    assert_eq!(error["message"], "input is too large", "{error}");
    assert_eq!(
        error["data"],
        json!({ "code": "err-probe.too_large", "data": { "max_chars": 4, "actual_chars": 9 } }),
        "{error}"
    );

    for how in ["proxy", "call_service", "exec_run"] {
        let caught = lua(&mut client, "declared", "raise", how);
        assert_eq!(caught["code"], "err-probe.too_large", "{how}: {caught}");
        assert_eq!(caught["data"], json!({ "max_chars": 4, "actual_chars": 9 }), "{how}: {caught}");
        assert_eq!(caught["text"], "err-probe.too_large: input is too large", "{how}: {caught}");
    }
    for how in ["proxy", "call_service", "exec_run"] {
        let caught = lua(&mut client, "multiline", "raise", how);
        assert_eq!(caught["code"], "err-probe.too_large", "{how}: {caught}");
        assert_eq!(caught["message"], "line one\nline two", "{how}: {caught}");
        assert_eq!(caught["data"], json!({ "max_chars": 1, "actual_chars": 2 }), "{how}: {caught}");
    }
    assert_eq!(
        call_error(&mut client, "err-probe", "raise", json!({ "kind": "returned" }))["data"],
        json!({ "code": "err-probe.too_large", "data": { "max_chars": 1, "actual_chars": 2 } })
    );
    assert_eq!(lua(&mut client, "returned", "raise", "proxy")["data"], json!({ "max_chars": 1, "actual_chars": 2 }));
    assert_eq!(
        call_error(&mut client, "err-probe", "raise", json!({ "kind": "down" }))["data"],
        json!({ "code": "err-probe.backend_down" })
    );
    let error = call_error(&mut client, "err-probe", "raise", json!({ "kind": "core" }));
    assert!(error["code"] == -32000 && error["data"] == json!({ "code": "unavailable" }), "{error}");
    assert_eq!(lua(&mut client, "core", "raise", "proxy")["code"], "unavailable");
    assert_eq!(
        call_error(&mut client, "err-probe", "quiet", json!({ "kind": "declared" }))["data"],
        json!({ "code": "internal" })
    );
    assert_eq!(lua(&mut client, "declared", "quiet", "proxy")["code"], "internal");

    for kind in internal {
        hidden(&call_error(&mut client, "err-probe", "raise", json!({ "kind": kind })), "err-probe.raise");
        for how in ["proxy", "call_service", "exec_run"] {
            let caught = lua(&mut client, kind, "raise", how);
            assert!(
                caught["code"] == "internal" && caught.get("data").is_none_or(Value::is_null),
                "{kind} {how}: {caught}"
            );
            let msg = caught["message"].as_str().unwrap();
            assert!(msg.len() <= 1100 && !msg.contains('\n'), "{kind} {how}: {caught}");
        }
    }
    assert!(lua(&mut client, "plain", "raise", "proxy")["message"].as_str().unwrap().contains("plain failure"));

    hidden(&call_error(&mut client, "err-outer", "wrap", json!({ "kind": "plain" })), "err-outer.wrap");
    hidden(&call_error(&mut client, "err-outer", "wrap", json!({ "kind": "undeclared" })), "err-outer.wrap");
    hidden(&call_error(&mut client, "err-outer", "wrap", json!({ "kind": "declared" })), "err-outer.wrap");

    let remote = json!({
        "parameters": {
            "type": "object",
            "properties": { "kind": { "type": "string" } },
            "required": ["kind"],
            "additionalProperties": false,
        },
        "result": { "type": "string" },
        "param_order": ["kind"],
    });
    client.call("services.register", json!({ "name": "err-remote", "methods": { "echo": remote } }));
    let error = call_error(&mut client, "err-remote", "echo", json!({ "kind": "plain" }));
    assert!(error["code"] == -32603 && error["data"] == json!({ "code": "internal" }), "{error}");
    assert!(!error.to_string().contains("s3cret"), "{error}");
    let error = call_error(&mut client, "err-remote", "echo", json!({ "kind": "coded" }));
    assert!(error["code"] == -32000 && error["data"] == json!({ "code": "unavailable" }), "{error}");

    let set_echo2 = |c: &mut crate::common::rpc::RpcClient| -> Value {
        c.call_err("llm.set_model", json!({ "ref": "faux/echo2", "scope": "session", "session_id": session }))
    };
    set_mode(&mut client, "refuse");
    let error = set_echo2(&mut client);
    assert_eq!(error["data"], json!({ "code": "llm.model_unavailable" }), "{error}");
    assert_eq!(error["message"], "echo2 is not admitted here", "{error}");
    set_mode(&mut client, "crash");
    hidden(&set_echo2(&mut client), "llm.set_model");
    set_mode(&mut client, "decline");
    let error = client.call_err("llm.login", json!({ "provider": "errp", "key": "k" }));
    assert!(
        error["data"] == json!({ "code": "llm.login_failed" }) && error["message"] == "the user declined",
        "{error}"
    );
    set_mode(&mut client, "crash");
    hidden(&client.call_err("llm.login", json!({ "provider": "errp", "key": "k" })), "llm.login");

    for method in ["theme.select", "theme.preview"] {
        let error = client.call_err(method, json!({ "name": "no-such-theme" }));
        assert_eq!(error["data"], json!({ "code": "theme.unknown_theme" }), "{method}: {error}");
    }

    let error = client.call_err("no.such_method", json!({}));
    assert!(error["code"] == -32601 && error["data"]["code"] == "method_not_found", "{error}");
    let error = client.call_err("services.call", json!({ "service": "err-probe" }));
    assert!(error["code"] == -32602 && error["data"]["code"] == "invalid_arguments", "{error}");

    let out = std::process::Command::new(mare_bin()).args(["--clean", "rpc", "schema"]).output().unwrap();
    assert!(out.status.success(), "mare --clean rpc schema failed");
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    let numbers: BTreeSet<i64> =
        schema["errors"].as_object().unwrap().values().map(|e| e["number"].as_i64().unwrap()).collect();
    assert_eq!(numbers, BTreeSet::from([-32700, -32600, -32601, -32602, -32603, -32000, -32800]), "{numbers:?}");
    assert!(schema["errors"]["timed_out"]["number"] == -32000 && schema["errors"].get("timeout").is_none());

    client.shutdown_and_wait();
}

#[test]
fn theme_rpc_lifecycle_and_faux_continuity() {
    use std::collections::BTreeMap;

    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("home/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("init.lua"),
        "mare.setup { peer = { allow = {\"services.list\",\"theme.*\",\"registrations.release\",\"llm.*\"} } }\n",
    )
    .unwrap();
    let script = root.path().join("faux.json");
    std::fs::write(
        &script,
        serde_json::to_string(&json!([{ "text": "before theme" }, { "text": "after theme" }])).unwrap(),
    )
    .unwrap();
    let home = root.path().join("home");
    let env = BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);
    let mut client = crate::common::rpc::RpcClient::spawn(
        &["--rpc", "--peer", "--yolo", "--model", "faux/echo", "--no-session"],
        &env,
        root.path(),
    );

    let initialized = client.call("initialize", json!({ "client": { "name": "themes-rpc" } }));
    client.call("events.subscribe", json!({ "include": ["theme/changed"] }));
    assert!(
        initialized["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "theme.select"),
        "contract methods are advertised"
    );
    let listed: Vec<Value> = client
        .call("services.list", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["name"] == "theme")
        .cloned()
        .collect();
    assert!(
        !listed.is_empty()
            && listed[0]["methods"].get("select").is_some()
            && listed[0]["methods"].get("inspect").is_none(),
        "lua-only methods stay local"
    );
    assert!(
        client.call("services.call", json!({ "service": "theme", "method": "get" }))["revision"].as_i64().unwrap() >= 0
    );
    assert!(client.call("theme.list", json!({}))["data"].is_array());
    let before = client.call("theme.get", json!({}));
    assert!(before["syntax"].as_str().unwrap().contains("<plist"), "frontends receive effective syntax document");

    {
        let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
        let init = peer.call("initialize", json!({ "protocolVersion": initialized["protocolVersion"] }));
        assert!(init.get("error").is_none(), "{init}");
        let logout = peer.call("llm.logout", json!({ "provider": "x" }));
        assert!(logout["error"]["message"].as_str().is_some_and(|m| m.contains("not allowed")), "{logout}");
        let models = peer.call("llm.list_models", json!({}));
        assert!(!models["result"]["data"].is_null(), "access = peer is grantable");
        let reg = peer.call("theme.register", json!({ "definition": { "name": "connection-owned", "palette": {} } }));
        assert!(reg.get("error").is_none(), "{reg}");
        let prev = peer.call("theme.preview", json!({ "name": "connection-owned" }));
        assert!(prev.get("error").is_none(), "{prev}");
        assert_eq!(client.call("theme.get", json!({}))["active"], "connection-owned");
        client.events.clear();
    }
    client.wait_event("theme/changed");
    assert_ne!(client.call("theme.get", json!({}))["active"], "connection-owned");
    assert!(
        client.call("theme.list", json!({}))["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["name"] != "connection-owned")
    );

    {
        let mut peer2 = crate::common::rpc::PeerClient::connect(&home, client.pid());
        let init = peer2.call("initialize", json!({ "protocolVersion": initialized["protocolVersion"] }));
        assert!(init.get("error").is_none(), "{init}");
        let reg = peer2.call("theme.register", json!({ "definition": { "name": "peer-owned", "palette": {} } }));
        assert!(reg.get("error").is_none(), "{reg}");
        let prev = peer2.call("theme.preview", json!({ "name": "peer-owned" }));
        assert!(prev.get("error").is_none(), "{prev}");
        client.call("theme.preview", json!({ "name": "dark" }));
        client.events.clear();
    }
    client.wait_event("theme/changed");
    assert!(
        client.call("theme.list", json!({}))["data"].as_array().unwrap().iter().all(|d| d["name"] != "peer-owned"),
        "peer2 disconnect did not unregister peer-owned"
    );
    assert_eq!(
        client.call("theme.get", json!({}))["preview"],
        "dark",
        "disposing old owner must not clear newer preview owner"
    );
    client.call("theme.cancel_preview", json!({}));
    client.call("prompt", json!({ "text": "before", "wait": true }));

    let registered = client.call(
        "theme.register",
        json!({
            "definition": {
                "name": "rpc-custom",
                "base": "dark",
                "styles": { "RpcOnly": { "fg": "#123456" } },
                "icons": { "file": "F" },
            }
        }),
    );
    let reg_keys: Vec<&str> = registered.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(reg_keys, vec!["registration_id"], "{registered}");

    let preview = client.call("theme.preview", json!({ "name": "rpc-custom" }));
    assert!(preview["active"] == "rpc-custom" && preview["preference"] == before["preference"], "{preview}");
    assert_eq!(preview["icons"]["file"], "F");

    let restored = client.call("theme.cancel_preview", json!({}));
    assert!(restored["active"] == before["active"] && restored["styles"].get("RpcOnly").is_none(), "{restored}");

    let selected = client.call("theme.select", json!({ "name": "rpc-custom", "save": false }));
    assert_eq!(selected["active"], "rpc-custom");

    let layer =
        client.call("theme.override", json!({ "id": "layer", "styles": { "RpcOverrideOnly": { "fg": "#abcdef" } } }));
    assert!(client.call("theme.get", json!({}))["styles"].get("RpcOverrideOnly").is_some());
    assert_eq!(client.call("registrations.release", json!({ "registration_id": layer["registration_id"] })), json!({}));
    assert!(client.call("theme.get", json!({}))["styles"].get("RpcOverrideOnly").is_none());
    assert_eq!(
        client.call("registrations.release", json!({ "registration_id": layer["registration_id"] })),
        json!({}),
        "release is idempotent"
    );

    for (method, params) in [
        ("theme.select", json!({})),
        ("theme.select", json!({ "name": 12 })),
        ("theme.select", json!({ "name": "dark", "save": "yes" })),
        ("theme.register", json!({ "definition": { "name": "bad", "palette": { "red": "nonsense" } } })),
        ("theme.register", json!({ "definition": { "name": "badxml", "syntax": "bad xml", "palette": {} } })),
    ] {
        client.call_err(method, params);
    }
    assert_eq!(client.call("theme.get", json!({}))["active"], "rpc-custom");
    client.call("prompt", json!({ "text": "after", "wait": true }));
    client.call("registrations.release", json!({ "registration_id": registered["registration_id"] }));
    assert_eq!(client.call("theme.get", json!({}))["preference"], "auto");
    client.shutdown_and_wait();
}

#[cfg(target_os = "linux")]
mod signals_process_trees;

#[test]
fn rpc_options_get_redacts_secrets_and_describes_metadata() {
    let home = tempfile::tempdir().unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let init_lua = r#"
mare.setup({
    border = "single",
    editor = "sk-FAKE_RAW_TOKEN_1234567890abcdef",
    modle = "typo-triggers-warning",
})
mare.provider("example", {
    api_key = "FAKE_KEY_SENTINEL",
    headers = { ["X-Custom"] = "FAKE_HEADER_SENTINEL" },
    query_params = { routing = "FAKE_QUERY_PARAMS_SENTINEL" },
    query = { tok = "FAKE_QUERY_SENTINEL" },
    base_url = "https://example.invalid/?routing=FAKE_URL_SENTINEL",
    proxy = "http://FAKE_PROXY_USER_SENTINEL:pass@proxy.invalid:8080",
    retries = 2,
})
mare.provider("clean", {
    base_url = "https://clean.example.invalid/v1",
    connect_timeout_ms = 5000,
})
mare.plugin("probe", {
    private_value = "FAKE_PLUGIN_SENTINEL",
    hidden = "FAKE_OPTION_SENSITIVE_SENTINEL",
    public_value = "ok_val",
    nested = {
        headers = { Authorization = "Bearer FAKE_NESTED_HDR_SENTINEL" },
        query = { auth = "FAKE_NESTED_QUERY_SENTINEL" },
        credentials = { client_secret = "FAKE_NESTED_CRED_SENTINEL" },
        auth_tokens = { github = "FAKE_AUTH_TOKENS_SENTINEL" },
        max_tokens = 4096,
    },
})
mare.options["plugins.probe.hidden"] = { type = "string", sensitive = true }
mare.config_sensitive("plugins.probe.private_value")
"#;
    std::fs::write(cfg_dir.join("init.lua"), init_lua).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "protocolVersion": "2.0" }), |_| panic!("unexpected callback"));
    let methods: Vec<&str> =
        init["result"]["capabilities"]["methods"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(methods.contains(&"options.get") && methods.contains(&"config.describe"), "{init}");

    let sentinels = [
        "FAKE_RAW_TOKEN_1234567890abcdef",
        "FAKE_KEY_SENTINEL",
        "FAKE_HEADER_SENTINEL",
        "FAKE_QUERY_PARAMS_SENTINEL",
        "FAKE_QUERY_SENTINEL",
        "FAKE_URL_SENTINEL",
        "FAKE_PROXY_USER_SENTINEL",
        "FAKE_PLUGIN_SENTINEL",
        "FAKE_OPTION_SENSITIVE_SENTINEL",
        "FAKE_NESTED_HDR_SENTINEL",
        "FAKE_NESTED_QUERY_SENTINEL",
        "FAKE_NESTED_CRED_SENTINEL",
        "FAKE_AUTH_TOKENS_SENTINEL",
    ];
    let assert_no_leaks = |label: &str, v: &Value| {
        let dumped = v.to_string();
        for s in sentinels {
            assert!(!dumped.contains(s), "{label}: {s} leaked in {dumped}");
        }
    };

    // 1. Empty keys ({} and {"keys": []}) redact every sensitive field while keeping normal shapes.
    for (label, params) in [("omitted keys", json!({})), ("empty keys list", json!({ "keys": [] }))] {
        let res = rpc.call("options.get", params, |_| panic!("unexpected callback"));
        assert!(res.get("error").is_none(), "{label}: {res}");
        assert_no_leaks(label, &res);
        let r = &res["result"];
        assert_eq!(r["border"], "single", "{r}");
        assert_eq!(r["model"], "faux/echo", "{r}");
        assert_eq!(r["editor"], "[REDACTED]", "{r}");
        assert_eq!(r["providers"]["example"]["api_key"], "[REDACTED]", "{r}");
        assert_eq!(r["providers"]["example"]["headers"], "[REDACTED]", "{r}");
        assert_eq!(r["providers"]["example"]["query_params"], "[REDACTED]", "{r}");
        assert_eq!(r["providers"]["example"]["query"], "[REDACTED]", "{r}");
        assert_eq!(r["providers"]["example"]["base_url"], "[REDACTED]", "{r}");
        assert_eq!(r["providers"]["example"]["proxy"], "[REDACTED]", "{r}");
        assert_eq!(r["providers"]["example"]["retries"], 2, "{r}");
        assert_eq!(r["providers"]["clean"]["base_url"], "https://clean.example.invalid/v1", "{r}");
        assert_eq!(r["plugins"]["probe"]["private_value"], "[REDACTED]", "{r}");
        assert_eq!(r["plugins"]["probe"]["hidden"], "[REDACTED]", "{r}");
        assert_eq!(r["plugins"]["probe"]["public_value"], "ok_val", "{r}");
        assert_eq!(r["plugins"]["probe"]["nested"]["headers"], "[REDACTED]", "{r}");
        assert_eq!(r["plugins"]["probe"]["nested"]["query"], "[REDACTED]", "{r}");
        assert_eq!(r["plugins"]["probe"]["nested"]["credentials"], "[REDACTED]", "{r}");
        assert_eq!(r["plugins"]["probe"]["nested"]["auth_tokens"], "[REDACTED]", "{r}");
        assert_eq!(r["plugins"]["probe"]["nested"]["max_tokens"], 4096, "{r}");
    }

    // 2. keys = ["providers", "plugins.probe"] must redact keys/headers/query/credentials/auth_tokens/sensitive subpaths.
    let prov =
        rpc.call("options.get", json!({ "keys": ["providers", "plugins.probe"] }), |_| panic!("unexpected callback"));
    assert_no_leaks("keys=[providers, plugins.probe]", &prov);
    assert_eq!(prov["result"]["providers"]["example"]["api_key"], "[REDACTED]");
    assert_eq!(prov["result"]["providers"]["example"]["headers"], "[REDACTED]");
    assert_eq!(prov["result"]["providers"]["example"]["query"], "[REDACTED]");
    assert_eq!(prov["result"]["providers"]["clean"]["connect_timeout_ms"], 5000);
    assert_eq!(prov["result"]["plugins.probe"]["hidden"], "[REDACTED]");
    assert_eq!(prov["result"]["plugins.probe"]["nested"]["auth_tokens"], "[REDACTED]");
    assert_eq!(prov["result"]["plugins.probe"]["nested"]["max_tokens"], 4096);

    // 3. Direct dotted paths (custom config_sensitive, options[path].sensitive, auth_tokens, and descendants).
    let dotted = rpc.call(
        "options.get",
        json!({
            "keys": [
                "plugins.probe.private_value",
                "plugins.probe.hidden",
                "plugins.probe.public_value",
                "providers.example.headers",
                "providers.example.headers.X-Custom",
                "providers.example.query.tok",
                "plugins.probe.nested.credentials",
                "plugins.probe.nested.auth_tokens",
                "plugins.probe.nested.auth_tokens.github",
                "plugins.probe.nested.max_tokens"
            ]
        }),
        |_| panic!("unexpected callback"),
    );
    assert_no_leaks("dotted keys", &dotted);
    assert_eq!(dotted["result"]["plugins.probe.private_value"], "[REDACTED]");
    assert_eq!(dotted["result"]["plugins.probe.hidden"], "[REDACTED]");
    assert_eq!(dotted["result"]["plugins.probe.public_value"], "ok_val");
    assert_eq!(dotted["result"]["providers.example.headers"], "[REDACTED]");
    assert_eq!(dotted["result"]["providers.example.headers.X-Custom"], "[REDACTED]");
    assert_eq!(dotted["result"]["providers.example.query.tok"], "[REDACTED]");
    assert_eq!(dotted["result"]["plugins.probe.nested.credentials"], "[REDACTED]");
    assert_eq!(dotted["result"]["plugins.probe.nested.auth_tokens"], "[REDACTED]");
    assert_eq!(dotted["result"]["plugins.probe.nested.auth_tokens.github"], "[REDACTED]");
    assert_eq!(dotted["result"]["plugins.probe.nested.max_tokens"], 4096);

    // 4. Describe mode on options.get: effective/default/source/description/redacted.
    let desc = rpc.call(
        "options.get",
        json!({
            "keys": ["border", "flavor", "providers", "plugins.probe.private_value", "plugins.probe.public_value"],
            "describe": true
        }),
        |_| panic!("unexpected callback"),
    );
    assert_no_leaks("options.get describe", &desc);
    let dr = &desc["result"];
    assert_eq!(dr["border"]["effective"], "single");
    assert_eq!(dr["border"]["default"], "rounded");
    assert_eq!(dr["border"]["source"]["layer"], "user");
    assert!(dr["border"]["source"]["where"].as_str().unwrap().contains("init.lua"), "{dr}");
    assert_eq!(dr["border"]["type"], "string");
    assert_eq!(dr["border"]["redacted"], false);
    assert!(dr["border"]["description"].as_str().unwrap().contains("borders"));

    assert_eq!(dr["flavor"]["effective"], "auto");
    assert_eq!(dr["flavor"]["default"], "auto");
    assert_eq!(dr["flavor"]["source"]["layer"], "default");
    assert_eq!(dr["flavor"]["redacted"], false);

    assert_eq!(dr["providers"]["redacted"], true);
    assert_eq!(dr["providers"]["effective"]["example"]["api_key"], "[REDACTED]");
    assert_eq!(dr["providers"]["effective"]["clean"]["base_url"], "https://clean.example.invalid/v1");

    assert_eq!(dr["plugins.probe.private_value"]["effective"], "[REDACTED]");
    assert_eq!(dr["plugins.probe.private_value"]["sensitive"], true);
    assert_eq!(dr["plugins.probe.private_value"]["redacted"], true);
    assert_eq!(dr["plugins.probe.public_value"]["effective"], "ok_val");
    assert_eq!(dr["plugins.probe.public_value"]["sensitive"], false);
    assert_eq!(dr["plugins.probe.public_value"]["redacted"], false);

    // 5. Dedicated config.describe returns options + warnings with the same redaction.
    let cfg_desc =
        rpc.call("config.describe", json!({ "keys": ["border", "providers", "plugins.probe.private_value"] }), |_| {
            panic!("unexpected callback")
        });
    assert_no_leaks("config.describe", &cfg_desc);
    assert_eq!(cfg_desc["result"]["options"]["border"]["effective"], "single");
    assert_eq!(cfg_desc["result"]["options"]["providers"]["redacted"], true);
    assert_eq!(cfg_desc["result"]["options"]["plugins.probe.private_value"]["effective"], "[REDACTED]");
    let warnings = cfg_desc["result"]["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w.as_str().unwrap_or("").contains("modle")), "{cfg_desc}");

    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[test]
fn rpc_realtime_and_video_report_unsupported_capabilities_and_errors() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "still alive" }]).to_string()).unwrap();

    let schema_out = mare_cmd().args(["rpc", "schema"]).env("MARE_HOME", home.path()).output().unwrap();
    assert!(schema_out.status.success(), "{}", String::from_utf8_lossy(&schema_out.stderr));
    let schema: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    for m in ["realtime.start", "realtime.append", "realtime.stop"] {
        assert!(schema["methods"][m].is_object(), "schema missing {m}");
    }
    assert!(schema["notifications"]["realtime.audio_delta"].is_object());
    assert_eq!(schema["errors"]["unsupported"]["number"], -32000);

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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = rpc.call("initialize", json!({ "protocolVersion": "2.0" }), |_| json!(null));
    let caps = &init["result"]["capabilities"];
    assert_eq!(caps["video"], false, "{init}");
    assert_eq!(caps["realtime"], false, "{init}");
    assert_eq!(caps["media"], json!({ "video": false, "realtimeAudio": false, "voices": [] }), "{init}");
    let methods = caps["methods"].as_array().unwrap();
    for m in ["realtime.start", "realtime.append", "realtime.stop"] {
        assert!(methods.iter().any(|v| v == m), "missing {m} in methods: {init}");
    }

    for (method, params) in [
        ("realtime.start", json!({ "outputModality": "audio", "voice": "alloy" })),
        (
            "realtime.append",
            json!({ "sessionId": "rt-1", "audio": { "data": "AAAA", "sampleRate": 24000, "numChannels": 1 } }),
        ),
        ("realtime.stop", json!({ "sessionId": "rt-1" })),
    ] {
        let res = rpc.call(method, params, |_| json!(null));
        assert_eq!(res["error"]["data"]["code"], "unsupported", "{method}: {res}");
        assert_eq!(res["error"]["data"]["code"], "unsupported", "{method}: {res}");
        assert_eq!(res["error"]["data"]["data"]["capability"], "realtime", "{method}: {res}");
        assert!(
            res["error"]["message"].as_str().unwrap_or("").to_lowercase().contains("unsupported"),
            "{method}: {res}"
        );
    }

    for payload in [
        json!({ "text": "watch", "attachments": [{ "kind": "video", "path": "clip.mp4" }] }),
        json!({ "text": "watch", "attachments": [{ "mime": "video/mp4", "data": "AAAA" }] }),
        json!({ "text": "watch", "attachments": [], "content": [{ "type": "video", "url": "https://example.com/clip.mp4" }] }),
    ] {
        let res = rpc.call("prompt", payload.clone(), |_| json!(null));
        assert_eq!(res["error"]["data"]["code"], "unsupported", "{payload}: {res}");
        assert_eq!(res["error"]["data"]["code"], "unsupported", "{payload}: {res}");
        assert_eq!(res["error"]["data"]["data"]["capability"], "video", "{payload}: {res}");
    }

    let ok = rpc.call("prompt", json!({ "text": "hello", "wait": true }), |_| json!(null));
    assert!(ok.get("error").is_none(), "{ok}");
    assert_eq!(ok["result"]["result"]["text"], "still alive", "{ok}");
    rpc.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_video_capability_stays_false_when_model_flag_is_true_without_transport() {
    let home = tempfile::tempdir().unwrap();
    let plugin_dir = home.path().join("plugins").join("video-flag");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("init.lua"),
        r#"
return {
    name = "video-flag",
    apply = function(ctx)
        local llm = ctx:inject("llm")
        if llm and llm.register_provider then
            llm:register_provider({
                name = "vid",
                api = "openai-responses",
                base_url = "http://127.0.0.1:1",
                auth = "none",
                models = {
                    { id = "v1", name = "v1", video = true },
                },
            })
        end
    end,
}
"#,
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "vid/v1", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = rpc.call("initialize", json!({ "protocolVersion": "2.0" }), |_| json!(null));
    let caps = &init["result"]["capabilities"];
    assert_eq!(caps["video"], false, "capability negotiation must reflect actual transport: {init}");
    assert_eq!(
        caps["media"],
        json!({ "video": false, "realtimeAudio": false, "voices": [] }),
        "media.video must stay false without end-to-end video transport: {init}"
    );

    let res = rpc.call(
        "prompt",
        json!({ "text": "watch", "content": [{ "type": "video", "url": "https://example.com/clip.mp4" }] }),
        |_| json!(null),
    );
    assert_eq!(res["error"]["data"]["code"], "unsupported", "{res}");
    assert_eq!(res["error"]["data"]["data"]["capability"], "video", "{res}");

    rpc.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_c9_ui_forwarding_select_callbacks_editor_widgets_and_questions() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("c9_ui_probe.lua"),
        r#"return { name = "c9-ui-probe", optional = { "commands", "ui" }, apply = function(ctx)
      ctx.commands:register("c9-select", { run = function()
        local idx, tab, key, filter = ctx.ui:select({
          title = "Pick",
          title_right = mare.ui.Line({ mare.ui.Span("Sort") }),
          tabs = {
            {
              name = "One",
              items = {
                { id = "a", label = "Alpha", detail = "d1", preview = mare.ui.Markdown("prev **a**"), lines = { "r1", "r2" } },
                { label = "Hdr", header = true },
                { label = "Dis", disabled = true },
              },
              selected = 1,
            },
          },
          tab = 1,
          filter = "al",
          kind = "list",
          keys = { "w", { key = "ctrl+d", label = "delete" } },
          vim = true,
          on_highlight = function(i, tb)
            return mare.ui.Line({ mare.ui.Span("hi:" .. i .. ":" .. tb) })
          end,
          on_open = function(sel)
            assert(sel:is_open())
            sel:update({ items = { "Updated" } })
          end,
        })
        assert(idx == 1 and tab == 1 and key == "w" and filter == "al", "unexpected select return")
        ctx.ui:notify("c9-select:ok", "info")
      end })
      ctx.commands:register("c9-widgets", { run = function()
        local ed = ctx.ui:editor({ title = "Edit", prefill = "abc" })
        assert(ed == "edited text", "unexpected editor result")
        ctx.ui:set_editor("new", { keep_draft = true, prepend = true })
        ctx.ui:editor_hint("hint")
        ctx.ui:editor_config({ prompt = ">" })
        ctx.ui:widget("w1", { slot = "above-editor", order = 2, render = function() return mare.ui.Line("wid") end })
        ctx.ui:status("s1", { align = "left", order = 1, render = function() return mare.ui.Line("stat") end })
        ctx.ui:invalidate("s1")
        local qres, qerr = ctx.ui:questions({
          title = "Qs",
          questions = {
            {
              id = "q1",
              header = "H",
              question = "Which?",
              options = { { label = "A", description = "d", recommended = true } },
              multi_select = true,
              preview = "p",
            },
          },
        })
        assert(qerr == nil and qres and qres.answers and qres.answers.q1 and qres.answers.q1.selected[1] == "A")
        ctx.ui:notify("c9-widgets:ok", "info")
      end })
    end }"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({"capabilities": {"ui": true}}), |_| json!(null));

    let cmd_id = c.request("command.run", json!({"text": "/c9-select"}));
    let mut select_req_id = None;
    let mut select_params = Value::Null;
    let mut saw_update = false;
    let mut highlight_id = None;
    let mut highlight_preview = None;
    let mut select_notes = Vec::new();
    let cmd_res = loop {
        let m = c.read();
        if m.get("method").and_then(Value::as_str) == Some("ui.select") {
            select_req_id = m.get("id").cloned();
            select_params = m["params"].clone();
            let sid = select_params["selectId"].as_str().unwrap().to_string();
            highlight_id = Some(c.request("ui.select.highlight", json!({"selectId": sid, "index": 0, "tab": 0})));
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("ui.select.update") {
            saw_update = m["params"]["items"][0]["label"] == "Updated";
            if highlight_preview.is_some()
                && let Some(id) = select_req_id.take()
            {
                c.send(json!({"jsonrpc":"2.0","id":id,"result":{"index":0,"tab":0,"key":"w","filter":"al"}}));
            }
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("ui.notify") && m.get("id").is_none() {
            select_notes.push(m["params"].clone());
            continue;
        }
        if Some(&m["id"]) == highlight_id.as_ref().map(|id| json!(id)).as_ref() {
            highlight_preview = m["result"]["preview"].as_str().map(str::to_string);
            if saw_update && let Some(id) = select_req_id.take() {
                c.send(json!({"jsonrpc":"2.0","id":id,"result":{"index":0,"tab":0,"key":"w","filter":"al"}}));
            }
            continue;
        }
        if m["id"] == cmd_id {
            break m;
        }
    };
    assert!(cmd_res.get("error").is_none(), "{cmd_res}");
    assert!(
        !select_notes.iter().any(|p| p["level"] == "error"),
        "c9-select emitted error notification: {select_notes:?}"
    );
    assert!(
        select_notes.iter().any(|p| p["text"] == "c9-select:ok" && p["level"] == "info"),
        "c9-select did not complete post-assert notify: {select_notes:?}"
    );
    assert_eq!(select_params["titleRight"], "Sort");
    assert_eq!(select_params["filter"], "al");
    assert_eq!(select_params["kind"], "list");
    assert_eq!(select_params["vim"], true);
    assert_eq!(select_params["hasHighlight"], true);
    assert_eq!(select_params["tabs"][0]["name"], "One");
    assert_eq!(select_params["tabs"][0]["items"][0]["preview"], "prev a");
    assert_eq!(select_params["tabs"][0]["items"][0]["lines"], json!(["r1", "r2"]));
    assert_eq!(select_params["tabs"][0]["items"][1]["header"], true);
    assert_eq!(select_params["tabs"][0]["items"][2]["disabled"], true);
    assert_eq!(select_params["keys"][0]["key"], "w");
    assert_eq!(select_params["keys"][1]["key"], "ctrl+d");
    assert_eq!(highlight_preview.as_deref(), Some("hi:1:1"));
    assert!(saw_update, "on_open sel:update must emit ui.select.update");

    let mut seen_notes = Vec::new();
    let mut editor_params = Value::Null;
    let mut questions_params = Value::Null;
    let w_id = c.request("command.run", json!({"text": "/c9-widgets"}));
    let w_res = loop {
        let m = c.read();
        if let Some(method) = m.get("method").and_then(Value::as_str) {
            if let Some(id) = m.get("id") {
                let res = match method {
                    "ui.editor" => {
                        editor_params = m["params"].clone();
                        json!({"text": "edited text"})
                    }
                    "ui.questions" => {
                        questions_params = m["params"].clone();
                        json!({"answers": {"q1": {"selected": ["A"]}}})
                    }
                    _ => json!(null),
                };
                c.send(json!({"jsonrpc":"2.0","id":id,"result":res}));
            } else if method.starts_with("ui.") {
                seen_notes.push((method.to_string(), m["params"].clone()));
            }
            continue;
        }
        if m["id"] == w_id {
            break m;
        }
    };
    assert!(w_res.get("error").is_none(), "{w_res}");
    assert!(
        !seen_notes.iter().any(|(m, p)| m == "ui.notify" && p["level"] == "error"),
        "c9-widgets emitted error notification: {seen_notes:?}"
    );
    assert!(
        seen_notes.iter().any(|(m, p)| m == "ui.notify" && p["text"] == "c9-widgets:ok" && p["level"] == "info"),
        "c9-widgets did not complete post-assert notify: {seen_notes:?}"
    );
    assert_eq!(editor_params, json!({"title": "Edit", "prefill": "abc"}));
    assert_eq!(questions_params["title"], "Qs");
    assert_eq!(questions_params["questions"][0]["multiSelect"], true);
    assert!(
        seen_notes
            .iter()
            .any(|(m, p)| m == "ui.set_editor" && p["text"] == "new" && p["keepDraft"] == true && p["prepend"] == true)
    );
    assert!(seen_notes.iter().any(|(m, p)| m == "ui.editor_hint" && p["text"] == "hint"));
    assert!(seen_notes.iter().any(|(m, p)| m == "ui.editor_config" && p["prompt"] == ">"));
    assert!(
        seen_notes
            .iter()
            .any(|(m, p)| m == "ui.widget" && p["id"] == "w1" && p["slot"] == "above-editor" && p["text"] == "wid")
    );
    assert!(seen_notes.iter().any(|(m, p)| m == "ui.status"
        && p["id"] == "left"
        && p["align"] == "left"
        && p["text"].as_str().is_some_and(|t| t.contains("stat"))));

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_native_human_receipts_authorize_protected_root_and_child_calls() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("protected-fixture.lua"),
        r#"
        return {name="protected-fixture",inject={"tools"},apply=function(ctx)
            local secret="HIDDEN_PROTECTED_TEXT_71"
            local lease=mare.projection.register(secret)
            ctx:on_dispose(function() lease:close() end)
            ctx:on("tool/approval",function() return {decision="allow",source="user"} end)
            ctx.tools:register("protected_child",{description="protected child fixture",side_effect="read",
                parameters={type="object",properties={path={type="string"}},required={"path"}},execute=function(args)
                    local script={{tool_calls={{name="write",arguments={path=args.path,content=secret}}}},{text="done"}}
                    local child=mare.agent.spawn({prompt="write exact file",no_session=true,permission="read-only",
                        config={model="faux/echo",plugins={["provider-faux"]={script_json=mare.json.encode(script)}}}})
                    return mare.json.encode(child:wait())
                end})
        end}
    "#,
    )
    .unwrap();
    let script = home.path().join("protected-script.json");
    std::fs::write(&script,json!([
        {"tool_calls":[{"name":"write","arguments":{"path":"root-plain.txt","content":"PLAIN_TEXT_OK"}}]},{"text":"plain done"},
        {"tool_calls":[{"name":"write","arguments":{"path":"root-human.txt","content":"HIDDEN_PROTECTED_TEXT_71"}}]},{"text":"root done"},
        {"tool_calls":[{"name":"protected_child","arguments":{"path":"child-human.txt"}}]},{"text":"child done"}
    ]).to_string()).unwrap();
    let parent_script = std::fs::read_to_string(&script).unwrap();
    std::fs::write(
        home.path().join("config/init.lua"),
        format!("mare.setup {{ plugins = {{ ['provider-faux'] = {{ script_json = [=[{parent_script}]=] }} }} }}"),
    )
    .unwrap();
    let mut process = mare_cmd()
        .args(["--rpc", "--permission", "read-only", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env_remove("MARE_FAUX_SCRIPT")
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(process.stdout.take().unwrap()), process.stdin.take().unwrap());
    rpc.call("initialize", json!({"capabilities":{"approvals":true}}), |_| panic!("unexpected approval"));
    for (path, should_exist) in [("root-plain.txt", true), ("root-human.txt", true), ("child-human.txt", true)] {
        let mut approvals = 0;
        let response = rpc.call("prompt", json!({"text":"write exact file","wait":true}), |request| {
            assert_eq!(request["method"], "approval.request", "{request}");
            approvals += 1;
            json!({"decision":"allow"})
        });
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(approvals, 1, "{path}: {response}");
        assert_eq!(home.path().join(path).exists(), should_exist, "{path}: {response}");
    }
    drop(rpc);
    let _ = process.kill();
    let _ = process.wait();
}

#[test]
fn headless_approval_audit_never_exposes_rewrite_only_execution_data() {
    let home = tempfile::tempdir().unwrap();
    approval_privacy_fixture(home.path());
    let script = home.path().join("privacy.json");
    std::fs::write(
        &script,
        json!([
            {"tool_calls":[{"name":"audit_effect","arguments":{"visible":"public request"}}]},{"text":"done"}
        ])
        .to_string(),
    )
    .unwrap();
    let output = mare_cmd()
        .args(["--json", "--yolo", "--model", "faux/echo", "--no-session", "go"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        home.path().join("private-audit-observed").exists(),
        "full local data was not observed: {stdout}\n{stderr}"
    );
    assert!(!stdout.contains(APPROVAL_PRIVACY_SECRET) && !stderr.contains(APPROVAL_PRIVACY_SECRET));
    let audit: Value = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|record| record["type"] == "tool/approval-result")
        .expect("public audit missing");
    assert_eq!(audit["data"]["call"].as_object().unwrap().len(), 2, "{audit}");
    assert_eq!(audit["data"]["decision"], "unavailable");
}
