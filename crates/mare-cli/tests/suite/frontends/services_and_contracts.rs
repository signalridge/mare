use super::*;

#[test]
fn generic_service_rpc_registration_callbacks_and_owned_lifecycle() {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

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
        "mare.setup { peer = { allow = {\"services.list\",\"services.call\",\"services.unregister\",\"rpc-demo.echo\",\"rpc-wide.open\"} } }\n",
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
      order={"x","ys"},result={type="string"}}}}},apply=function(ctx)
    local Probe=require("cordis").class("Probe",mare.Service)
    function Probe:constructor(c) Probe.super.constructor(self,c,"variant-probe") end
    function Probe:get(kind) return {kind=kind,x={}} end
    function Probe:take(x,ys) return "taken" end
    ctx:plugin(Probe)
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
        refused(&mut client, "services.register", json!({ "name": "rpc-bad", "methods": { "m": bad_method } }), None);
    }
    assert!(client.call("services.list", json!({})).as_array().unwrap().iter().all(|row| row["name"] != "rpc-bad"));
    client.call("services.register", json!({ "name": "rpc-wide", "methods": { "open": echo, "owner": owner_only } }));

    let first = client.call("services.register", definition.clone());
    let mut first_id = first["id"].as_str().unwrap().to_string();
    assert_eq!(invoke(&mut client, "echo", json!({ "text": "hello" })), json!(format!("{first_id}:hello")));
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
    {
        // the cordis tree has one slot per service and no fallback (SPEC 3.2): the replacement
        // withdrew the connection's first provision, so nothing provides rpc-demo now
        refused(
            &mut client,
            "services.call",
            json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "fallback" } }),
            Some("rpc-demo.echo"),
        );
        first_id = client.call("services.register", definition.clone())["id"].as_str().unwrap().to_string();
    }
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
    // one slot per service on the cordis tree (SPEC 3.2): a remote backend cannot take the built-in
    // usage service while it runs (the built-in must be turned off first)
    let empty: serde_json::Map<String, Value> = usage_methods.iter().map(|&m| (m.to_string(), json!({}))).collect();
    refused(
        &mut client,
        "services.register",
        json!({ "name": "usage", "replace": true, "methods": empty }),
        Some("already_provided"),
    );
    let switched_to = client.call("session.create", json!({}));
    let session = switched_to["session_id"].as_str().unwrap().to_string();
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
        // `status.get` is in the peer default contract grant, so a peer sees it alongside `allow`ed remote ops.
        assert_eq!(
            rows,
            vec![("rpc-demo", vec!["echo"]), ("rpc-wide", vec!["open"]), ("status", vec!["get"])],
            "{listed}"
        );
        let owner_call = peer
            .call("services.call", json!({ "service": "rpc-wide", "method": "owner", "arguments": { "text": "x" } }));
        assert!(
            matches!(owner_call["error"]["data"]["code"].as_str(), Some("denied" | "method_not_found")),
            "{owner_call}"
        );
        let opened = peer
            .call("services.call", json!({ "service": "rpc-wide", "method": "open", "arguments": { "text": "x" } }));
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
        let peer_reg = peer.call("services.register", json!({ "name": "peer-demo", "methods": { "echo": echo } }));
        assert_eq!(peer_reg["error"]["code"], json!(-32601), "services.register must be primary-only: {peer_reg}");
        assert!(
            client.call("services.list", json!({})).as_array().unwrap().iter().all(|row| row["name"] != "peer-demo")
        );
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

/// A Lua provider calls a service a client registered over RPC: the empty Lua table reaches the
/// client as an array (the contract's schema says array); the Lua caller keeps its own identity
/// (not the RPC caller's); and a confined Lua wrapper cannot reach an unconfined remote backend.
/// Split out of the generic registration test above, where these ran through the variant-probe
/// plugin's `forward` method and the service-probe plugin's `run`.
#[test]
fn a_native_lua_provider_calls_a_service_a_client_registered() {
    use std::collections::BTreeMap;

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.plugin('status', { enabled = false })").unwrap();
    std::fs::write(
        home.join("config/plugins/remote-callers.lua"),
        r#"return {name="remote-callers",provide={"forward-probe","lua-probe","status"},contracts={
  ["forward-probe"]={methods={forward={doc="call a remote provider",expose="both",result={type="object"}}}},
  ["lua-probe"]={methods={run={doc="probe",expose="both",
    params={type="object",properties={text={type="string"},confined={type="boolean"}},required={"text"},additionalProperties=false},
    order={"..."},result={type="string"}},
    from_row={doc="call the remote service from the row context",expose="both",
    params={type="object",properties={text={type="string"}},required={"text"},additionalProperties=false},
    order={"text"},result={type="string"}}}}},apply=function(ctx)
    local Forward=require("cordis").class("Forward",mare.Service)
    function Forward:constructor(c) Forward.super.constructor(self,c,"forward-probe") end
    function Forward:forward() return ctx:get("rpc-array"):take({}) end
    ctx:plugin(Forward)
    local Probe=require("cordis").class("Probe",mare.Service)
    function Probe:constructor(c) Probe.super.constructor(self,c,"lua-probe") self.child_ctx=c end
    function Probe:run(arguments)
        local function invoke()return self.child_ctx:get("rpc-demo"):echo(arguments.text)end
        if arguments.confined then
            return mare.exec.run({tool="service-probe",call_id="confined",sandbox={level="read-only",network=false}},invoke)
        end
        return invoke()
    end
    function Probe:from_row(text) return ctx:get("rpc-demo"):echo(text) end
    ctx:plugin(Probe)
    local Status=require("cordis").class("Status",mare.Service)
    function Status:constructor(c) Status.super.constructor(self,c,"status") end
    -- Exercise an RPC service read from the root context.
    function Status:get()
        local root=self.ctx[require("cordis").Context.root]
        local rpc=root:get("rpc-demo")
        return {state="idle",message=rpc and rpc:echo("root") or "",session={},cwd="",pid=0,seq=0}
    end
    ctx:plugin(Status)
end}
"#,
    )
    .unwrap();
    // a remote service called while the caller's apply runs: its row's owner is the caller already
    std::fs::write(
        home.join("config/plugins/apply-caller.lua"),
        r#"return {name="apply-caller",inject={"rpc-demo","commands"},apply=function(ctx)
    ctx["rpc-demo"]:echo("apply")
    ctx.commands:register("apply-again",{run=function() ctx["rpc-demo"]:echo("apply-again") end})
end}
"#,
    )
    .unwrap();
    std::fs::write(
        home.join("config/plugins/other-apply-caller.lua"),
        r#"return {name="other-apply-caller",inject={"rpc-demo"},apply=function(ctx)
    ctx["rpc-demo"]:echo("other-apply")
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
        &["--rpc", "--yolo", "--model", "faux/echo", "--no-session"],
        &env,
        root.path(),
    );
    let callbacks: std::rc::Rc<std::cell::RefCell<Vec<Value>>> = Default::default();
    let seen = callbacks.clone();
    client.on_method = Some(Box::new(move |c, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("service.call") {
            seen.borrow_mut().push(msg.clone());
            let args = &msg["params"]["arguments"];
            let result = match args.get("text").and_then(Value::as_str) {
                Some(text) => json!(format!("{}:{text}", msg["params"]["registration_id"].as_str().unwrap())),
                None => args.clone(),
            };
            c.send(json!({ "id": msg["id"], "result": result }));
            return true;
        }
        false
    }));
    client.call("initialize", json!({ "capabilities": { "services": true }, "callbackTimeoutMs": 1500 }));
    let items = json!({
        "parameters": {
            "type": "object",
            "properties": { "items": { "type": "array" } },
            "required": ["items"],
            "additionalProperties": false,
        },
        "result": { "type": "object" },
        "param_order": ["items"],
    });
    let array_service = client.call("services.register", json!({ "name": "rpc-array", "methods": { "take": items } }));
    assert_eq!(
        client.call("services.call", json!({ "service": "forward-probe", "method": "forward", "arguments": {} })),
        json!({ "items": [] })
    );
    let forward_caller = callbacks.borrow().last().unwrap()["params"]["caller_id"].clone();
    assert!(forward_caller.as_str().is_some_and(|id| !id.is_empty()), "forward caller: {forward_caller}");
    assert_eq!(client.call("services.unregister", json!({ "id": array_service["id"] }))["removed"], json!(true));

    let echo = json!({
        "parameters": {
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"],
            "additionalProperties": false,
        },
        "result": { "type": "string" },
        "param_order": ["text"],
        "access": "peer",
    });
    let services_before = client.call("services.list", json!({}));
    // Refusing another owner's provision leaves the visible services unchanged, even on retries.
    let forward = json!({});
    for _ in 0..3 {
        let err = client.call_err(
            "services.register",
            json!({ "name": "forward-probe", "replace": true, "methods": { "forward": forward.clone() } }),
        );
        assert!(err.to_string().contains("already_provided"), "{err}");
    }
    assert_eq!(
        client.call("services.list", json!({})),
        services_before,
        "a refused registration changed the visible services"
    );
    // a method named `constructor` would be the provider class's constructor (the class machinery
    // reads it): refused as a method name, like any name that is not one
    let ctor = client
        .call_err("services.register", json!({ "name": "ctor-probe", "methods": { "constructor": items.clone() } }));
    assert!(ctor.to_string().contains("invalid service method"), "{ctor}");
    let first = client.call("services.register", json!({ "name": "rpc-demo", "methods": { "echo": echo } }));
    let first_id = first["id"].as_str().unwrap().to_string();
    client.call("services.call", json!({ "service": "rpc-demo", "method": "echo", "arguments": { "text": "hello" } }));
    let caller_for = |text: &str| {
        let messages = callbacks.borrow();
        let callback = messages
            .iter()
            .find(|message| message["params"]["arguments"]["text"] == text)
            .unwrap_or_else(|| panic!("missing service callback for {text}"));
        callback["params"]["caller_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| panic!("service callback for {text} has no caller id: {callback}"))
            .to_string()
    };
    let rpc_caller = caller_for("hello");
    let apply_caller = caller_for("apply");
    let other_caller = caller_for("other-apply");
    client.call("commands.run", json!({ "line": "/apply-again" }));
    assert_eq!(caller_for("apply-again"), apply_caller, "the same plugin must keep its owner after apply");
    client
        .call("services.call", json!({ "service": "lua-probe", "method": "from_row", "arguments": { "text": "row" } }));
    let row_caller = caller_for("row");
    assert_eq!(
        client
            .call("services.call", json!({ "service": "lua-probe", "method": "run", "arguments": { "text": "Lua" } })),
        json!(format!("{first_id}:Lua"))
    );
    assert_eq!(caller_for("Lua"), row_caller, "the child service must use its parent row's owner");
    assert_ne!(apply_caller, other_caller, "different plugins must have different owners");
    assert_ne!(apply_caller, row_caller, "apply-caller and remote-callers must have different owners");
    assert_ne!(other_caller, row_caller, "other-apply-caller and remote-callers must have different owners");
    assert_ne!(apply_caller, rpc_caller, "apply-caller must differ from the connection");
    assert_ne!(other_caller, rpc_caller, "other-apply-caller must differ from the connection");
    assert_ne!(row_caller, rpc_caller, "native Lua caller identity was replaced by the RPC caller");
    let count = callbacks.borrow().len();
    let err = client.call_err(
        "services.call",
        json!({ "service": "lua-probe", "method": "run", "arguments": { "text": "must stay confined", "confined": true } }),
    );
    assert!(err.to_string().contains("unconfined"), "expected \"unconfined\" in {err}");
    assert_eq!(callbacks.borrow().len(), count, "a local wrapper bypassed remote-backend confinement");
    // status.get calls its service from the host's root context: there is no caller, and the
    // lookup must terminate even though the root's parent context is its own.
    assert_eq!(client.call("status.get", json!({}))["message"], json!(format!("{first_id}:root")));
    assert!(callbacks.borrow().last().unwrap()["params"]["caller_id"].is_null(), "the host is no caller");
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
        r#"mare.setup { peer = { allow = {"llm.list_models", "usage.get", "options.set", "commands.run", "llm.logout", "llm.set_effort", "relay.logout", "relay.logout_later"} } }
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
    local Relay = require("cordis").class("Relay", mare.Service)
    function Relay:constructor(c) Relay.super.constructor(self, c, "relay") end
    function Relay:logout(provider) return ctx.llm:logout(provider) end
    function Relay:logout_later(provider)
        local _, ok, err = mare.task.select(function() return pcall(ctx.llm.logout, ctx.llm, provider) end)
        if not ok then error(err, 0) end
        return err
    end
    ctx:plugin(Relay)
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
    assert_eq!(model["error"]["code"], json!(-32601), "options.set must be primary-only: {model}");

    let ran = peer.call("commands.run", json!({ "line": "/logout openai" }));
    assert!(ran["error"]["message"].as_str().is_some_and(|m| m.contains("not allowed")), "{ran}");

    let relayed = peer.call("relay.logout", json!({ "provider": "openai" }));
    assert!(relayed.get("error").is_some() && relayed["error"].to_string().contains("denied"), "{relayed}");

    let effort = peer.call("llm.set_effort", json!({ "effort": "high", "target": "session", "session_id": session }));
    assert_eq!(effort.get("result"), Some(&json!({})), "{effort}");

    let relayed = peer.call("relay.logout_later", json!({ "provider": "openai" }));
    assert!(relayed.get("error").is_some() && relayed["error"].to_string().contains("denied"), "{relayed}");
    assert!(openai_logged_in(&mut client), "a peer removed a credential through a service");

    client.notices.clear();
    client.call("commands.run", json!({ "line": "/logout openai" }));
    while !client.notices.iter().any(|n| n.to_string().contains("Logged out")) {
        let msg = client.read();
        client.dispatch(msg);
    }
    assert!(!openai_logged_in(&mut client));

    drop(peer);
    client.shutdown_and_wait();
}

/// `services.call` on a mare.Service's typed JSON method: the bridge calls the method with its
/// arguments after self (no caller argument), on the service as the connection reads it, so
/// `self.ctx` is the connection's fiber, not the provider (CK-3).
#[test]
fn services_call_reaches_a_mare_service_method_as_the_connection() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        r#"mare.setup { peer = { allow = {"hooks.subscribe", "services.call", "svc-probe.echo"} } }"#,
    )
    .unwrap();
    std::fs::write(
        home.join("config/plugins/svc-probe.lua"),
        r#"return {name="svc-probe",provide={"svc-probe"},contracts={["svc-probe"]={errors={refused={doc="refused"}},
    methods={echo={doc="echo",expose="both",access="peer",errors={"refused"},
    params={type="object",properties={text={type="string"}},required={"text"},additionalProperties=false},
    order={"text"},result={type="object"}}}}},apply=function(ctx)
    local lib = require("mare_lib")
    local Probe = require("cordis").class("Probe", mare.Service)
    function Probe:constructor(c) Probe.super.constructor(self, c, "svc-probe") end
    function Probe:echo(text)
        if text == "refuse" then lib.fail("svc-probe.refused", "refused on purpose") end
        return {text=text, caller=lib.caller_name(self.ctx) or ""}
    end
    ctx:plugin(Probe)
end}
"#,
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client = crate::common::rpc::RpcClient::spawn(
        &["--rpc", "--peer", "--yolo", "--model", "faux/echo", "--no-session"],
        &env,
        root.path(),
    );
    let initialized = client.call("initialize", json!({ "capabilities": { "services": true, "callbacks": true } }));
    let hook = json!({ "event": "status/changed", "callbacks": ["handle"] });
    let primary_hook = client.call("hooks.subscribe", hook.clone());
    assert!(primary_hook["registration_id"].is_string(), "{primary_hook}");
    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    let peer_init = peer.call(
        "initialize",
        json!({ "protocolVersion": initialized["protocolVersion"],
        "capabilities": { "services": true, "callbacks": true } }),
    );
    assert!(peer_init["error"].is_null(), "{peer_init}");
    let peer_hook = peer.call("hooks.subscribe", hook);
    assert_eq!(peer_hook["error"]["data"]["code"], "denied", "hooks.subscribe must be primary-only: {peer_hook}");
    let args = json!({ "service": "svc-probe", "method": "echo", "arguments": { "text": "hi" } });
    let value = client.call("services.call", args.clone());
    assert_eq!(value["text"], json!("hi"), "{value}");
    let primary_caller = value["caller"].as_str().unwrap().to_string();
    assert!(primary_caller.starts_with("rpc:"), "primary connection: {value}");
    let value = peer.call("services.call", args);
    assert!(value["error"].is_null(), "{value}");
    assert_eq!(value["result"]["text"], json!("hi"), "{value}");
    let peer_caller = value["result"]["caller"].as_str().unwrap().to_string();
    assert!(peer_caller.starts_with("rpc:"), "peer connection: {value}");
    assert_ne!(primary_caller, peer_caller);
    // a declared code raised inside the method keeps its code through the service's guard
    let err = client.call_err(
        "services.call",
        json!({ "service": "svc-probe", "method": "echo", "arguments": { "text": "refuse" } }),
    );
    assert_eq!(err["data"]["code"], json!("svc-probe.refused"), "{err}");
    drop(peer);
    client.shutdown_and_wait();
}

/// A follower of the remote service `b4-svc` whose cleanup takes a while, and a probe that says
/// how often it started and finished cleaning up (CK-2 audit B4 #6/#7).
const B4_DEPENDENT: &str = r#"return {name="b4-dep",provide={"b4-probe"},contracts={["b4-probe"]={methods={state={doc="state",
    expose="both",params={type="object",properties={},additionalProperties=false},order={},result={type="object"}}}}},
apply=function(ctx)
    local state = {started=0, cleaned=0}
    ctx:inject({"b4-svc"}, function(sub)
        state.started = state.started + 1
        sub:effect(function() return function() mare.task.sleep(300); state.cleaned = state.cleaned + 1 end end, "slow")
    end)
    require("mare_lib").service(ctx, "b4-probe", {state=function() return {started=state.started, cleaned=state.cleaned} end})
end}
"#;

/// `mare --rpc` with [`B4_DEPENDENT`] installed, initialized with `capabilities.services`, answering
/// every reverse `service.call` with "pong".
fn b4_client() -> (crate::common::rpc::RpcClient, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(home.join("config/plugins/b4-dep.lua"), B4_DEPENDENT).unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client = crate::common::rpc::RpcClient::spawn(
        &["--rpc", "--yolo", "--model", "faux/echo", "--no-session"],
        &env,
        root.path(),
    );
    client.on_method = Some(Box::new(|c, msg| {
        if msg["method"] == "service.call" {
            c.send(json!({ "id": msg["id"], "result": "pong" }));
            return true;
        }
        false
    }));
    client.call("initialize", json!({ "capabilities": { "services": true } }));
    (client, root)
}

fn b4_service(extra: Value) -> Value {
    let mut echo = json!({
        "parameters": { "type": "object", "properties": {}, "additionalProperties": false },
        "result": { "type": "string" },
    });
    for (k, v) in extra.as_object().unwrap() {
        echo[k] = v.clone();
    }
    json!({ "name": "b4-svc", "methods": { "echo": echo } })
}

/// The probe's state once its follower has started `started` times.
fn b4_probe(client: &mut crate::common::rpc::RpcClient, started: u64) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
        if state["started"] == started || std::time::Instant::now() > deadline {
            return state;
        }
        // sleep-ok: poll interval for the probe state over RPC (bounded by the 10 s deadline)
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// CK-2 audit B4 #6/#8: `services.unregister` answers once the withdrawal is done (the dependents'
/// asynchronous cleanup included), and `removed` says whether this connection's registration
/// existed: true for a live one, false when released again.
#[test]
fn rpc_service_unregister_awaits_the_cleanup_and_answers_whether_it_existed() {
    let (mut client, _root) = b4_client();
    let registered = client.call("services.register", b4_service(json!({})));
    let state = b4_probe(&mut client, 1);
    assert_eq!(state, json!({ "started": 1, "cleaned": 0 }), "the follower started on the remote service");
    let removed = client.call("services.unregister", json!({ "id": registered["id"] }));
    assert_eq!(removed, json!({ "removed": true }));
    let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
    assert_eq!(state["cleaned"], 1, "services.unregister answered before the cleanup finished: {state}");
    let again = client.call("services.unregister", json!({ "id": registered["id"] }));
    assert_eq!(again, json!({ "removed": false }));
    client.shutdown_and_wait();
}

/// CK-2 audit B4 #7: an explicit replacement whose new contract is invalid is refused before the
/// old provision is withdrawn: the old service keeps answering and its dependents keep running.
#[test]
fn rpc_service_invalid_replacement_keeps_the_old_service() {
    let (mut client, _root) = b4_client();
    client.call("services.register", b4_service(json!({})));
    assert_eq!(b4_probe(&mut client, 1)["started"], 1);
    let mut bad = b4_service(json!({ "expose": "nowhere" }));
    bad["replace"] = json!(true);
    let err = client.call_err("services.register", bad);
    assert!(err.to_string().contains("expose"), "{err}");
    let answer = client.call("services.call", json!({ "service": "b4-svc", "method": "echo", "arguments": {} }));
    assert_eq!(answer, json!("pong"), "the old service no longer answers");
    let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
    assert_eq!(state, json!({ "started": 1, "cleaned": 0 }), "the old provision was withdrawn: {state}");
    client.shutdown_and_wait();
}

#[test]
fn rpc_service_can_publish_an_inject_method() {
    let (mut client, _root) = b4_client();
    let mut service = b4_service(json!({}));
    service["methods"]["inject"] = json!({
        "parameters": { "type": "object", "properties": { "message": { "type": "string" } },
            "required": ["message"], "additionalProperties": false },
        "param_order": ["message"],
        "result": { "type": "string" }
    });
    client.call("services.register", service);
    assert_eq!(b4_probe(&mut client, 1)["started"], 1);
    let answer = client
        .call("services.call", json!({ "service": "b4-svc", "method": "inject", "arguments": { "message": "hello" } }));
    assert_eq!(answer, json!("pong"));
    client.shutdown_and_wait();
}

fn reserved_method_replacement_keeps_the_old_service(method: &str) {
    let (mut client, _root) = b4_client();
    client.call("services.register", b4_service(json!({})));
    assert_eq!(b4_probe(&mut client, 1)["started"], 1);
    let mut bad = b4_service(json!({}));
    bad["replace"] = json!(true);
    bad["methods"][method] = bad["methods"]["echo"].clone();
    let err = client.call_err("services.register", bad);
    assert!(err.to_string().contains(method), "{err}");
    let answer = client.call("services.call", json!({ "service": "b4-svc", "method": "echo", "arguments": {} }));
    assert_eq!(answer, json!("pong"), "the old service no longer answers");
    let state = client.call("services.call", json!({ "service": "b4-probe", "method": "state", "arguments": {} }));
    assert_eq!(state, json!({ "started": 1, "cleaned": 0 }), "the old provision was withdrawn: {state}");
    client.shutdown_and_wait();
}

#[test]
fn rpc_service_replacement_refuses_the_reserved_name_method() {
    reserved_method_replacement_keeps_the_old_service("name");
}

#[test]
fn rpc_service_replacement_refuses_the_reserved_ctx_method() {
    reserved_method_replacement_keeps_the_old_service("ctx");
}

/// ck2-quick review item 3: a replacement of a declared-contract service (the built-in `usage`
/// contract, its built-in provider turned off) that leaves out a required method is refused by the
/// kernel's admission, dry-run before anything is withdrawn: the old remote provider keeps answering
/// `usage.get`.
#[test]
fn rpc_declared_contract_replacement_missing_a_required_method_keeps_the_old_service() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(home.join("config/init.lua"), r#"mare.plugin("usage", { enabled = false })"#).unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, root.path());
    let totals = json!({ "input": 0, "output": 0, "cache_read": 0, "cache_write": 0, "cache_write_1h": 0,
        "cost": 0.0, "cost_unknown": false, "requests": 0, "subscription_requests": 0, "side_requests": 0,
        "last_context": 0, "last_cache_read": 0 });
    let answer = json!({ "totals": totals, "context_tokens": 7, "rate_limits": {} });
    client.on_method = Some(Box::new(move |c, msg| {
        if msg["method"] == "service.call" {
            c.send(json!({ "id": msg["id"], "result": answer.clone() }));
            return true;
        }
        false
    }));
    client.call("initialize", json!({ "capabilities": { "services": true } }));
    let methods = ["get", "totals", "context_tokens", "set_context", "cost_text", "rate_limits", "quota_lines"];
    let full: serde_json::Map<String, Value> = methods.iter().map(|&m| (m.to_string(), json!({}))).collect();
    client.call("services.register", json!({ "name": "usage", "methods": full }));
    let session = client.call("session.create", json!({}))["session_id"].as_str().unwrap().to_string();
    let get = |client: &mut crate::common::rpc::RpcClient| {
        client.call(
            "services.call",
            json!({ "service": "usage", "method": "get", "arguments": { "session_id": session } }),
        )
    };
    assert_eq!(get(&mut client)["context_tokens"], 7, "the remote usage provider answers");

    let mut short = full.clone();
    short.remove("totals");
    let err = client.call_err("services.register", json!({ "name": "usage", "replace": true, "methods": short }));
    assert!(err.to_string().contains("totals"), "refused for the missing required method: {err}");
    assert_eq!(get(&mut client)["context_tokens"], 7, "the old usage provider was withdrawn before the refusal");
    client.shutdown_and_wait();
}

#[test]
fn rpc_rate_limits_are_pushed_with_usage_changed() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(
        home.join("config/plugins/push_limits.lua"),
        r#"return {
    name = "push_limits",
    inject = { "bus", "commands" },
    apply = function(ctx)
        ctx.commands:register("push-limits", {
            description = "emit llm/rate-limits for test",
            run = function()
                ctx.bus:emit("llm/rate-limits", {
                    provider = "openai",
                    limits = {
                        primary = { used_percent = 42, window_minutes = 300, reset_at = 1700000000 },
                    },
                })
                return "ok"
            end,
        })
    end,
}
"#,
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, root.path());
    let init = client.call("initialize", json!({}));
    let session = init["session_id"].as_str().expect("session_id").to_string();
    client.call("events.subscribe", json!({ "include": ["usage/changed"] }));
    client.call("commands.run", json!({ "line": "/push-limits" }));
    let ev = client.wait_event("usage/changed");
    let pushed = &ev["data"]["rate_limits"]["openai"];
    assert_eq!(pushed["primary"]["used_percent"], 42, "{ev}");
    assert_eq!(pushed["primary"]["window_minutes"], 300, "{ev}");
    assert_eq!(pushed["primary"]["reset_at"], 1700000000, "{ev}");
    assert!(pushed["at"].is_number(), "{ev}");

    let usage = client.call("usage.get", json!({ "session_id": session }));
    assert_eq!(usage["rate_limits"]["openai"], *pushed, "{usage}");
    client.shutdown_and_wait();
}

#[test]
fn rpc_queue_list_remove_and_clear_follow_the_inbox() {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    // Codex: app-server/tests/suite/v2/thread_queue.rs:120 (identity, order, notifications).
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { peer = { allow = { \"agent.list_queue\" } } }\n")
        .unwrap();
    let script = root.path().join("faux.json");
    std::fs::write(&script, r#"[{"text":"busy done"}]"#).unwrap();
    let env = BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--yolo", "--model", "faux/echo"], &env, root.path());
    let held_hook: Rc<RefCell<Option<Value>>> = Rc::new(RefCell::new(None));
    let held_slot = Rc::clone(&held_hook);
    client.on_method = Some(Box::new(move |_c, msg| {
        if msg["method"] == "callback.call"
            && msg["params"]["arguments"]["event"] == "request/ready"
            && held_slot.borrow().is_none()
        {
            *held_slot.borrow_mut() = Some(msg["id"].clone());
            return true;
        }
        false
    }));
    let initialized = client.call("initialize", json!({ "capabilities": { "callbacks": true } }));
    let session = initialized["session_id"].as_str().expect("session_id").to_string();
    client.call("hooks.subscribe", json!({ "event": "request/ready", "callbacks": ["handle"] }));
    client.call("events.subscribe", json!({ "include": ["agent/*"] }));

    let prompt = client.call("agent.prompt", json!({ "session_id": session, "input": "busy turn" }));
    assert_eq!(prompt["status"], "started", "{prompt}");
    while held_hook.borrow().is_none() {
        let msg = client.read();
        client.dispatch(msg);
    }

    let queued = client.call(
        "agent.prompt",
        json!({
            "session_id": session,
            "when_busy": "queue",
            "input": [
                { "type": "text", "text": "queued follow-up" },
                { "type": "image", "mime": "image/png", "data": "AQID" }
            ]
        }),
    );
    assert_eq!(queued["status"], "queued", "{queued}");
    client.wait_event("agent/queue");
    client.call("agent.steer", json!({ "session_id": session, "input": "queued steer" }));
    client.wait_event("agent/queue");

    let listed = client.call("agent.list_queue", json!({ "session_id": session }));
    assert!(!listed.to_string().contains("AQID"), "list_queue must not include image bytes: {listed}");
    let items = listed["data"].as_array().expect("data array");
    assert_eq!(items.len(), 2, "{listed}");
    assert_eq!(items[0]["lane"], "steer", "{listed}");
    assert_eq!(items[0]["text"], "queued steer", "{listed}");
    assert_eq!(items[1]["lane"], "follow_up", "{listed}");
    assert_eq!(items[1]["text"], "queued follow-up", "{listed}");
    assert_eq!(items[1]["images"][0]["mime"], "image/png", "{listed}");
    let steer_id = items[0]["input_id"].as_str().unwrap().to_string();
    let follow_id = items[1]["input_id"].as_str().unwrap().to_string();

    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    peer.call("initialize", json!({ "protocolVersion": initialized["protocolVersion"] }));
    let peer_list = peer.call("agent.list_queue", json!({ "session_id": session }));
    assert_eq!(peer_list["result"]["data"].as_array().map(Vec::len), Some(2), "{peer_list}");
    let denied_remove = peer.call("agent.delete_queued", json!({ "session_id": session, "input_id": follow_id }));
    assert_eq!(denied_remove["error"]["data"]["code"], "denied", "{denied_remove}");
    let denied_clear = peer.call("agent.cancel", json!({ "session_id": session }));
    assert_eq!(denied_clear["error"]["data"]["code"], "denied", "{denied_clear}");

    client.call("agent.delete_queued", json!({ "session_id": session, "input_id": follow_id }));
    let queue_ev = client.wait_event("agent/queue");
    assert_eq!(queue_ev["data"]["follow"].as_array().map(Vec::len), Some(0), "{queue_ev}");

    let after_remove = client.call("agent.list_queue", json!({ "session_id": session }));
    assert_eq!(after_remove["data"].as_array().map(Vec::len), Some(1), "{after_remove}");
    assert_eq!(after_remove["data"][0]["input_id"], steer_id, "{after_remove}");

    let unknown = client.call_err("agent.delete_queued", json!({ "session_id": session, "input_id": "missing-id" }));
    assert_eq!(unknown["data"]["code"], "agent.unknown_input", "{unknown}");

    let cleared = client.call("agent.cancel", json!({ "session_id": session }));
    assert_eq!(cleared["removed"].as_array().map(Vec::len), Some(1), "{cleared}");
    assert_eq!(cleared["removed"][0]["input_id"], steer_id, "{cleared}");
    let clear_ev = client.wait_event("agent/queue");
    assert_eq!(clear_ev["data"]["steer"].as_array().map(Vec::len), Some(0), "{clear_ev}");
    assert_eq!(client.call("agent.list_queue", json!({ "session_id": session }))["data"], json!([]));

    let held_id = held_hook.borrow_mut().take().unwrap();
    client.send(json!({ "id": held_id, "result": { "value": { "decision": "allow" } } }));
    client.wait_event("agent/end");
    drop(peer);
    client.shutdown_and_wait();
}

#[test]
fn status_get_uses_contract_validation_and_peer_default() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--yolo", "--model", "faux/echo"], &env, root.path());
    let init = client.call("initialize", json!({}));
    assert!(
        init["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "status.get"),
        "primary initialize missing status.get: {init}"
    );
    let st = client.call("status.get", json!({}));
    assert!(
        st["state"].is_string()
            && st["seq"].is_u64()
            && st["pid"].is_u64()
            && st["session"]["session_id"].is_string()
            && st["session"].get("id").is_none(),
        "{st}"
    );

    let err = client.call_err("status.get", json!({ "unexpected": 1 }));
    assert_eq!(err["data"]["code"], json!("invalid_arguments"), "unexpected param must fail contract schema: {err}");

    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    let peer_init = peer.call("initialize", json!({ "protocolVersion": init["protocolVersion"] }));
    assert!(
        peer_init["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "status.get"),
        "peer initialize must advertise default status.get: {peer_init}"
    );
    let peer_st = peer.call("status.get", json!({}));
    assert!(peer_st["error"].is_null(), "peer status.get failed: {peer_st}");
    assert_eq!(peer_st["result"]["pid"], st["pid"]);

    let peer_err = peer.call("status.get", json!({ "unexpected": 1 }));
    assert_eq!(peer_err["error"]["data"]["code"], json!("invalid_arguments"), "peer invalid args: {peer_err}");

    drop(peer);
    client.shutdown_and_wait();
}

/// Wire-level RPC assertion (`error.data.code == "inactive_ctx"`) for `SPEC.md` §3.2.2 / §5.8.1:
/// both explicit `inactive_ctx` errors and Cordis `CordisError("INACTIVE_EFFECT")` arrive over JSON-RPC
/// with `error.data.code == "inactive_ctx"` instead of degrading to `internal`.
#[test]
fn rpc_wire_error_preserves_inactive_ctx_and_cordis_inactive_effect() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(
        home.join("config/plugins/wire_inactive_victim.lua"),
        r#"return { name = "wire-victim", apply = function(ctx) mare._wire_victim = ctx end }"#,
    )
    .unwrap();
    std::fs::write(
        home.join("config/plugins/wire_inactive_svc.lua"),
        r#"return {
    name = "wire-inactive-svc",
    provide = { "wire-inactive" },
    contracts = {
        ["wire-inactive"] = {
            methods = {
                stale = { doc = "raise inactive_ctx", expose = "both", result = { type = "object" } },
                cordis = { doc = "effect on inactive ctx", expose = "both", result = { type = "object" } },
            },
        },
    },
    apply = function(ctx)
        local S = require("cordis").class("WireInactive", mare.Service)
        function S:constructor(c)
            S.super.constructor(self, c, "wire-inactive")
        end
        function S:stale()
            error({ code = "inactive_ctx", message = "caller ctx disposed" })
        end
        function S:cordis()
            mare._wire_victim:effect(function() end)
            return {}
        end
        ctx:plugin(S)
    end,
}"#,
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, root.path());
    client.call("initialize", json!({}));
    client.call("wire-inactive.cordis", json!({}));
    std::fs::remove_file(home.join("config/plugins/wire_inactive_victim.lua")).unwrap();
    client.call("commands.run", json!({ "line": "/reload" }));

    let send_err = |c: &mut crate::common::rpc::RpcClient, method: &str| -> Value {
        let req = c.request(method, json!({}));
        loop {
            let msg = c.read();
            if msg.get("id").and_then(Value::as_u64) == Some(req) {
                return msg;
            }
            c.dispatch(msg);
        }
    };
    let stale = send_err(&mut client, "wire-inactive.stale");
    assert_eq!(stale["error"]["data"]["code"], json!("inactive_ctx"), "{stale}");
    let cordis = send_err(&mut client, "wire-inactive.cordis");
    assert_eq!(cordis["error"]["data"]["code"], json!("inactive_ctx"), "{cordis}");
    client.shutdown_and_wait();
}

/// D11 (`SPEC.md` §5.8.1 "回调", Codex `ServerRequest` / `dsh` server→client callback):
/// contract callbacks declare their wire parameter/result schemas, use one generic `callback.call`
/// reverse request carrying `{registration_id, callback, session_id?, arguments}`, validate both
/// ways, refuse missing `capabilities.callbacks`, and cancel/end cleanly when released, withdrawn,
/// or disconnected.
#[test]
fn contract_callbacks_use_callback_call_and_end_with_registration() {
    use std::sync::{Arc, Mutex};
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { peer = { allow = { 'cb-demo.watch' } } }").unwrap();
    std::fs::write(
        home.join("config/plugins/cb_demo.lua"),
        r#"return {
    name = "cb-demo-plugin",
    provide = { "cb-demo" },
    contracts = {
        ["cb-demo"] = {
            methods = {
                watch = {
                    doc = "register a remote callback",
                    expose = "both",
                    access = "peer",
                    registration = true,
                    params = {
                        type = "object",
                        properties = { prefix = { type = "string" } },
                        required = { "prefix" },
                        additionalProperties = false,
                    },
                    order = { "prefix", "..." },
                    callbacks = {
                        greet = {
                            type = "fun(name: string): string",
                            params = {
                                type = "object",
                                properties = { name = { type = "string" } },
                                required = { "name" },
                                additionalProperties = false,
                            },
                            order = { "name" },
                            result = { type = "string" },
                        },
                        done = {
                            type = "fun()",
                            optional = true,
                        },
                    },
                },
                fire = {
                    doc = "invoke the active callback",
                    expose = "both",
                    params = {
                        type = "object",
                        properties = { name = { type = "string" }, call_id = { type = "string" } },
                        required = { "name" },
                        additionalProperties = false,
                    },
                    order = { "name", "call_id" },
                    result = { type = "object" },
                },
            },
        },
    },
    apply = function(ctx)
        local active = nil
        local S = require("cordis").class("CbDemo", mare.Service)
        function S:constructor(c)
            S.super.constructor(self, c, "cb-demo")
        end
        function S:watch(prefix, opts)
            active = { prefix = prefix, greet = opts.greet, has_done = opts.done ~= nil }
            return function()
                active = nil
            end
        end
        function S:fire(name, call_id)
            if not active then
                return { ok = false, err = "none" }
            end
            local function run()
                return active.greet(name)
            end
            local ok, value
            if call_id then
                ok, value = pcall(mare.exec.run, { tool = "cb-probe", call_id = call_id }, run)
            else
                ok, value = pcall(run)
            end
            if ok then
                return { ok = true, out = active.prefix .. ":" .. value, has_done = active.has_done }
            end
            return { ok = false, code = type(value) == "table" and value.code or tostring(value) }
        end
        ctx:plugin(S)
    end,
}
"#,
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(&faux, "[]").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--peer", "--model", "faux/echo"], &env, root.path());
    let wait_until = |c: &mut crate::common::rpc::RpcClient,
                      req_id: u64,
                      on_msg: &mut dyn FnMut(&mut crate::common::rpc::RpcClient, &Value) -> bool|
     -> Value {
        loop {
            let msg = c.read();
            if msg.get("id").and_then(Value::as_u64) == Some(req_id) {
                return msg;
            }
            if !on_msg(c, &msg) {
                c.dispatch(msg);
            }
        }
    };
    let init0 = client.call("initialize", json!({}));
    assert_eq!(init0["capabilities"]["callbacks"]["callbacks"], json!(false), "{init0}");

    // Without capabilities.callbacks, registering a callback is refused with `unsupported`.
    let no_cap = client.call_err("cb-demo.watch", json!({ "prefix": "hi", "callbacks": ["greet"] }));
    assert_eq!(no_cap["data"]["code"], json!("unsupported"), "{no_cap}");

    let init = client.call("initialize", json!({ "capabilities": { "callbacks": true } }));
    assert_eq!(init["capabilities"]["callbacks"]["callbacks"], json!(true), "{init}");
    let session = init["session_id"].as_str().expect("session_id").to_string();

    // `services.list` exposes `callbacks` parameter & schema catalog (`SPEC.md` §5.8.1).
    let listed = client.call("services.list", json!({}));
    let watch_spec =
        listed.as_array().unwrap().iter().find(|s| s["name"] == "cb-demo").unwrap()["methods"]["watch"].clone();
    assert_eq!(watch_spec["callbacks"]["greet"]["order"], json!(["name"]), "{watch_spec}");

    // Missing required callback is rejected with `invalid_arguments`.
    let missing_cb = client.call_err("cb-demo.watch", json!({ "prefix": "hi" }));
    assert_eq!(missing_cb["data"]["code"], json!("invalid_arguments"), "{missing_cb}");

    // Valid registration returns registration_id; reverse calls send `callback.call`.
    let reg_id = client.call("cb-demo.watch", json!({ "prefix": "hi", "callbacks": ["greet"] }))["registration_id"]
        .as_str()
        .unwrap()
        .to_string();

    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let seen_c = seen.clone();
    let fire_req = client.request("cb-demo.fire", json!({ "name": "world", "call_id": "call-cb-1" }));
    let cb_result = wait_until(&mut client, fire_req, &mut |c, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
            seen_c.lock().unwrap().push(msg.clone());
            c.send(json!({ "id": msg["id"], "result": "world!" }));
            return true;
        }
        false
    });
    assert_eq!(cb_result["result"], json!({ "ok": true, "out": "hi:world!", "has_done": false }), "{cb_result}");
    {
        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["params"]["registration_id"], json!(reg_id));
        assert_eq!(recorded[0]["params"]["callback"], json!("greet"));
        assert_eq!(recorded[0]["params"]["arguments"], json!({ "name": "world" }));
        assert_eq!(recorded[0]["params"]["session_id"], json!(session));
        assert_eq!(recorded[0]["params"]["call_id"], json!("call-cb-1"));
    }

    // Wrong callback result type surfaces `invalid_result` to the provider.
    let bad_req = client.request("cb-demo.fire", json!({ "name": "world" }));
    let bad_res = wait_until(&mut client, bad_req, &mut |c, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
            c.send(json!({ "id": msg["id"], "result": 123 }));
            return true;
        }
        false
    });
    assert_eq!(bad_res["result"], json!({ "ok": false, "code": "invalid_result" }));

    // Releasing an active registration cancels an in-flight `callback.call` (`$/cancelRequest`).
    let slow_req = client.request("cb-demo.fire", json!({ "name": "pending" }));
    let mut pending_cb = None;
    while pending_cb.is_none() {
        let msg = client.read();
        if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
            pending_cb = Some(msg);
        } else {
            client.dispatch(msg);
        }
    }
    let pending_cb = pending_cb.unwrap();
    let rel_req = client.request("registrations.release", json!({ "registration_id": reg_id }));
    let mut cancelled_cb = false;
    let mut rel_res = None;
    let mut slow_res = None;
    while rel_res.is_none() || slow_res.is_none() {
        let msg = client.read();
        if msg.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
            && msg["params"]["id"] == pending_cb["id"]
        {
            cancelled_cb = true;
        } else if msg.get("id").and_then(Value::as_u64) == Some(rel_req) {
            rel_res = Some(msg);
        } else if msg.get("id").and_then(Value::as_u64) == Some(slow_req) {
            slow_res = Some(msg);
        } else {
            client.dispatch(msg);
        }
    }
    assert!(cancelled_cb, "registrations.release must cancel in-flight callback.call");
    assert_eq!(rel_res.unwrap()["result"]["removed"], json!(true));
    assert_eq!(slow_res.unwrap()["result"], json!({ "ok": false, "code": "cancelled" }));
    assert_eq!(client.call("cb-demo.fire", json!({ "name": "stale" })), json!({ "ok": false, "err": "none" }));

    // Disconnecting a client while its `callback.call` is in flight unblocks immediately without hanging (M7-3 + D11).
    let peer_fire_req;
    {
        let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
        let peer_init = peer.call(
            "initialize",
            json!({ "protocolVersion": init["protocolVersion"], "capabilities": { "callbacks": true } }),
        );
        assert_eq!(peer_init["result"]["capabilities"]["callbacks"]["callbacks"], json!(true), "{peer_init}");
        let peer_reg = peer.call("cb-demo.watch", json!({ "prefix": "peer", "callbacks": ["greet"] }));
        assert!(peer_reg["result"]["registration_id"].is_string(), "{peer_reg}");
        peer_fire_req = client.request("cb-demo.fire", json!({ "name": "drop" }));
        loop {
            let msg = peer.read();
            if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
                break;
            }
        }
    }
    let disconnect_res = wait_until(&mut client, peer_fire_req, &mut |_, _| false);
    assert!(
        matches!(disconnect_res["result"]["code"].as_str(), Some("disconnected" | "cancelled")),
        "disconnecting client must unblock pending callback.call: {disconnect_res}"
    );
    assert_eq!(client.call("cb-demo.fire", json!({ "name": "after-drop" })), json!({ "ok": false, "err": "none" }));

    // Withdrawing `capabilities.callbacks = false` cancels pending `callback.call` and refuses new callback registrations.
    let reg2 = client.call("cb-demo.watch", json!({ "prefix": "w2", "callbacks": ["greet"] }))["registration_id"]
        .as_str()
        .unwrap()
        .to_string();
    let w2_req = client.request("cb-demo.fire", json!({ "name": "withdraw" }));
    let _w2_cb = loop {
        let msg = client.read();
        if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
            break msg;
        }
        client.dispatch(msg);
    };
    let withdraw_init = client.request("initialize", json!({ "capabilities": { "callbacks": false } }));
    let mut withdraw_res = None;
    let w2_res = wait_until(&mut client, w2_req, &mut |_, msg| {
        if msg.get("id").and_then(Value::as_u64) == Some(withdraw_init) {
            withdraw_res = Some(msg.clone());
            return true;
        }
        false
    });
    let withdraw_res = withdraw_res.unwrap_or_else(|| wait_until(&mut client, withdraw_init, &mut |_, _| false));
    assert_eq!(withdraw_res["result"]["capabilities"]["callbacks"]["callbacks"], json!(false));
    assert_eq!(w2_res["result"], json!({ "ok": false, "code": "unsupported" }));
    assert_eq!(client.call("registrations.release", json!({ "registration_id": reg2 }))["removed"], json!(true));
    let refused_after = client.call_err("cb-demo.watch", json!({ "prefix": "hi", "callbacks": ["greet"] }));
    assert_eq!(refused_after["data"]["code"], json!("unsupported"), "{refused_after}");
    client.shutdown_and_wait();
}

/// D11 A-review verification: `callback.call` projects registered secrets (and fails closed on
/// sensitive keys), validates callback results strictly without `shape_empty` (rejecting `{}` for
/// array and `[]` for object, plus >10k-node payloads), normalizes non-core errors to `internal`
/// while preserving core codes, handles timeouts (`$/cancelRequest`), propagates `turn_id`, invokes
/// optional callbacks, rejects undeclared callback names, and isolates peers against hijacking.
#[test]
fn contract_callbacks_project_secrets_enforce_strict_results_and_isolate_peers() {
    use std::sync::{Arc, Mutex};
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config/plugins")).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { peer = { allow = { 'cb-sec.watch', 'cb-sec.fire' } } }")
        .unwrap();
    std::fs::write(
        home.join("config/plugins/cb_sec.lua"),
        r#"return {
    name = "cb-sec-plugin",
    inject = { "tools" },
    provide = { "cb-sec" },
    contracts = {
        ["cb-sec"] = {
            methods = {
                watch = {
                    doc = "register callbacks",
                    expose = "both",
                    access = "peer",
                    registration = true,
                    order = { "..." },
                    callbacks = {
                        greet = {
                            type = "fun(name: string): string",
                            params = {
                                type = "object",
                                properties = { name = { type = "string" } },
                                required = { "name" },
                                additionalProperties = false,
                            },
                            order = { "name" },
                            result = { type = "string" },
                        },
                        done = {
                            type = "fun(note: string)",
                            params = {
                                type = "object",
                                properties = { note = { type = "string" } },
                                required = { "note" },
                                additionalProperties = false,
                            },
                            order = { "note" },
                            optional = true,
                        },
                        list_cb = {
                            type = "fun(): any[]",
                            result = { type = "array" },
                            optional = true,
                        },
                        obj_cb = {
                            type = "fun(): table",
                            result = { type = "object" },
                            optional = true,
                        },
                        open_cb = {
                            type = "fun(payload: any): any",
                            params = {
                                type = "object",
                                properties = { payload = {} },
                                required = { "payload" },
                                additionalProperties = false,
                            },
                            order = { "payload" },
                            result = {},
                            optional = true,
                        },
                    },
                },
                fire = {
                    doc = "invoke active callback",
                    expose = "both",
                    access = "peer",
                    params = {
                        type = "object",
                        properties = {
                            which = { type = "string" },
                            arg = {},
                        },
                        required = { "which" },
                        additionalProperties = false,
                    },
                    order = { "which", "arg" },
                    result = { type = "object" },
                },
            },
        },
    },
    apply = function(ctx)
        local active = nil
        local lease = nil
        local S = require("cordis").class("CbSec", mare.Service)
        function S:constructor(c)
            S.super.constructor(self, c, "cb-sec")
        end
        function S:watch(opts)
            active = {
                greet = opts.greet,
                done = opts.done,
                list_cb = opts.list_cb,
                obj_cb = opts.obj_cb,
                open_cb = opts.open_cb,
            }
            return function()
                active = nil
            end
        end
        function S:fire(which, arg)
            if which == "reg_secret" then
                if lease then lease:close() end
                lease = mare.projection.register(tostring(arg or "top-secret-value-123"))
                return { ok = true }
            end
            if not active then
                return { ok = false, code = "none" }
            end
            local fn = active[which]
            if not fn then
                return { ok = false, code = "absent" }
            end
            local ok, value
            if arg == nil then
                ok, value = pcall(fn)
            else
                ok, value = pcall(fn, arg)
            end
            if ok then
                return { ok = true, value = value }
            end
            return {
                ok = false,
                code = type(value) == "table" and value.code or "unstructured",
                message = type(value) == "table" and value.message or tostring(value),
            }
        end
        ctx:effect(function()
            return function()
                if lease then lease:close() end
            end
        end)
        ctx:inject({ "tools" }, function(c)
            c.tools:register("cb_turn_probe", {
                description = "invoke greet callback inside turn",
                side_effect = "read",
                parameters = { type = "object", properties = {}, additionalProperties = false },
                execute = function()
                    if active and active.greet then
                        local v = active.greet("from-turn")
                        return { content = tostring(v) }
                    end
                    return { content = "no-cb" }
                end,
            })
        end)
        ctx:plugin(S)
    end,
}"#,
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(
        &faux,
        r#"[
            {"tool_calls":[{"name":"cb_turn_probe","arguments":{}}]},
            {"text":"turn-complete"}
        ]"#,
    )
    .unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--peer", "--model", "faux/echo"], &env, root.path());
    client.call("initialize", json!({ "capabilities": { "callbacks": true }, "callbackTimeoutMs": 5000 }));

    // Undeclared callback name is rejected with invalid_arguments.
    let bad_sub = client.call_err("cb-sec.watch", json!({ "callbacks": ["greet", "no_such_cb"] }));
    assert_eq!(bad_sub["data"]["code"], json!("invalid_arguments"), "{bad_sub}");

    let reg_id = client.call("cb-sec.watch", json!({ "callbacks": ["greet", "done", "list_cb", "obj_cb", "open_cb"] }))
        ["registration_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Register a secret via mare.projection.register; callback.call must project it in arguments.
    let secret = "sk-live-super-secret-value-987654";
    assert_eq!(client.call("cb-sec.fire", json!({ "which": "reg_secret", "arg": secret }))["ok"], json!(true));

    let seen_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let mode: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("ok"));
    let cancelled_ids: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let seen_c = seen_calls.clone();
    let mode_c = mode.clone();
    let canc_c = cancelled_ids.clone();
    client.on_method = Some(Box::new(move |c, msg| {
        let m = msg.get("method").and_then(Value::as_str);
        if m == Some("callback.call") {
            seen_c.lock().unwrap().push(msg.clone());
            let current = *mode_c.lock().unwrap();
            match current {
                "ok" => c.send(json!({ "id": msg["id"], "result": "ok" })),
                "empty_obj" => c.send(json!({ "id": msg["id"], "result": {} })),
                "empty_arr" => c.send(json!({ "id": msg["id"], "result": [] })),
                "custom_err" => c.send(json!({
                    "id": msg["id"],
                    "error": { "code": -32000, "message": "boom", "data": { "code": "custom.boom" } }
                })),
                "core_err" => c.send(json!({
                    "id": msg["id"],
                    "error": { "code": -32000, "message": "nope", "data": { "code": "denied" } }
                })),
                "malformed" => {
                    c.send(json!({ "id": msg["id"], "result": "x", "error": { "code": -32000, "message": "bad" } }))
                }
                "huge" => {
                    let big: Vec<i64> = (0..10_500).collect();
                    c.send(json!({ "id": msg["id"], "result": big }));
                }
                "hang" => {}
                _ => c.send(json!({ "id": msg["id"], "result": null })),
            }
            return true;
        }
        if m == Some("$/cancelRequest") {
            canc_c.lock().unwrap().push(msg["params"]["id"].clone());
            return true;
        }
        false
    }));

    // 1. Secret projection: plaintext secret never appears in callback.call arguments; sensitive key fails closed.
    let proj_res = client.call("cb-sec.fire", json!({ "which": "greet", "arg": format!("token={secret}") }));
    assert_eq!(proj_res["ok"], json!(true), "{proj_res}");
    {
        let calls = seen_calls.lock().unwrap();
        let wire = calls.last().unwrap().to_string();
        assert!(!wire.contains(secret), "secret leaked in callback.call: {wire}");
    }
    let key_leak_res =
        client.call("cb-sec.fire", json!({ "which": "open_cb", "arg": { format!("key-{secret}"): "v" } }));
    assert_eq!(key_leak_res["ok"], json!(false), "sensitive object key must fail closed: {key_leak_res}");

    // 2. Strict empty-container validation (no shape_empty on external JSON reply).
    *mode.lock().unwrap() = "empty_obj";
    let list_bad = client.call("cb-sec.fire", json!({ "which": "list_cb" }));
    assert_eq!(list_bad["code"], json!("invalid_result"), "empty {{}} for array must fail: {list_bad}");
    *mode.lock().unwrap() = "empty_arr";
    let obj_bad = client.call("cb-sec.fire", json!({ "which": "obj_cb" }));
    assert_eq!(obj_bad["code"], json!("invalid_result"), "empty [] for object must fail: {obj_bad}");

    // 3. Non-core error normalization, core error passthrough, malformed envelope, oversized result, optional cb.
    *mode.lock().unwrap() = "custom_err";
    assert_eq!(client.call("cb-sec.fire", json!({ "which": "greet", "arg": "x" }))["code"], json!("internal"));
    *mode.lock().unwrap() = "core_err";
    assert_eq!(client.call("cb-sec.fire", json!({ "which": "greet", "arg": "x" }))["code"], json!("denied"));
    *mode.lock().unwrap() = "malformed";
    assert_eq!(client.call("cb-sec.fire", json!({ "which": "greet", "arg": "x" }))["code"], json!("internal"));
    *mode.lock().unwrap() = "huge";
    assert_eq!(client.call("cb-sec.fire", json!({ "which": "open_cb", "arg": 1 }))["code"], json!("invalid_result"));
    *mode.lock().unwrap() = "null";
    assert_eq!(client.call("cb-sec.fire", json!({ "which": "done", "arg": "opt" }))["ok"], json!(true));

    // 4. `turn_id` propagation during an active turn.
    *mode.lock().unwrap() = "ok";
    seen_calls.lock().unwrap().clear();
    let sid = client.call("state.get", json!({}))["session_id"].as_str().unwrap().to_string();
    let prompt_res = client.call("agent.prompt", json!({ "session_id": sid, "input": "go" }));
    let turn_id = prompt_res["turn_id"].clone();
    assert!(turn_id.is_string(), "{prompt_res}");
    client.call("agent.wait", json!({ "session_id": sid, "turn_id": turn_id }));
    {
        let calls = seen_calls.lock().unwrap();
        let turn_cb = calls.iter().find(|c| c["params"]["arguments"]["name"] == "from-turn").unwrap();
        assert_eq!(turn_cb["params"]["turn_id"], turn_id, "{turn_cb}");
        assert!(turn_cb["params"]["call_id"].is_string(), "{turn_cb}");
    }

    // 5. Timeout (`timed_out`) + `$/cancelRequest` when client stays silent.
    client.call("initialize", json!({ "capabilities": { "callbacks": true }, "callbackTimeoutMs": 50 }));
    *mode.lock().unwrap() = "hang";
    seen_calls.lock().unwrap().clear();
    cancelled_ids.lock().unwrap().clear();
    let to_res = client.call("cb-sec.fire", json!({ "which": "greet", "arg": "silent" }));
    assert_eq!(to_res["code"], json!("timed_out"), "{to_res}");
    let timed_id = seen_calls.lock().unwrap().last().unwrap()["id"].clone();
    assert!(cancelled_ids.lock().unwrap().contains(&timed_id), "timeout must send $/cancelRequest");
    client.call("initialize", json!({ "capabilities": { "callbacks": true }, "callbackTimeoutMs": 5000 }));

    // 6. Cross-connection isolation: primary cannot see, spoof-reply, or release peer's registration.
    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    let peer_init = peer.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "callbacks": true } }));
    assert!(peer_init["error"].is_null(), "{peer_init}");
    let peer_reg = peer.call("cb-sec.watch", json!({ "callbacks": ["greet"] }))["result"]["registration_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(client.call("registrations.release", json!({ "registration_id": peer_reg }))["removed"], json!(false));

    *mode.lock().unwrap() = "ok";
    seen_calls.lock().unwrap().clear();
    let fire_req = client.request("cb-sec.fire", json!({ "which": "greet", "arg": "isolated" }));
    let peer_cb = loop {
        let msg = peer.read();
        if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
            break msg;
        }
    };
    assert!(
        seen_calls.lock().unwrap().is_empty(),
        "primary must not receive peer callback.call: {:?}",
        seen_calls.lock().unwrap()
    );
    // Spoofed reply from primary with the exact same callback id must not resolve peer's call.
    client.send(json!({ "id": peer_cb["id"], "result": "spoofed" }));
    peer.send(json!({ "id": peer_cb["id"], "result": "from-peer" }));
    let fire_res = client.wait(fire_req).unwrap();
    assert_eq!(fire_res, json!({ "ok": true, "value": "from-peer" }));

    assert_eq!(
        client.call("registrations.release", json!({ "registration_id": reg_id }))["removed"],
        json!(true),
        "client owns reg_id until released"
    );
    drop(peer);
    client.shutdown_and_wait();
}

/// Non-web verification of `MethodSpec::confined`: any contract declaring `confined = true` has its
/// direct RPC and `services.call` exports run inside `mare_binding::exec_ctx::run_host_query`
/// (with `mare.exec.current()` populated), while `confined = false` does not.
#[tokio::test]
async fn contract_confined_flag_wraps_non_web_service_exports_in_run_host_query() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_TEST_ALLOW_LIVE", "1");
        let dir = env.config_dir().join("plugins/confined-probe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("init.lua"),
            r#"return {
    name = "confined-probe",
    provide = { "confined_probe" },
    contracts = {
        confined_probe = {
            doc = "Test contract for MethodSpec::confined.",
            methods = {
                confined_state = {
                    doc = "Runs inside host query execution context.",
                    expose = "both",
                    access = "peer",
                    confined = true,
                    params = { type = "object", properties = {}, additionalProperties = false },
                    order = {},
                    result = {
                        type = "object",
                        properties = { active = { type = "boolean" }, sandbox_level = { type = "string" } },
                        required = { "active", "sandbox_level" },
                        additionalProperties = false,
                    },
                },
                open_state = {
                    doc = "Runs without confined host query wrapper.",
                    expose = "both",
                    access = "peer",
                    params = { type = "object", properties = {}, additionalProperties = false },
                    order = {},
                    result = {
                        type = "object",
                        properties = { active = { type = "boolean" }, sandbox_level = { type = "string" } },
                        required = { "active", "sandbox_level" },
                        additionalProperties = false,
                    },
                },
            },
        },
    },
    apply = function(ctx)
        require("mare_lib").service(ctx, "confined_probe", {
            confined_state = function()
                local cur = mare.exec.current()
                return {
                    active = cur ~= nil,
                    sandbox_level = (cur and cur.sandbox and cur.sandbox.level) or "none",
                }
            end,
            open_state = function()
                local cur = mare.exec.current()
                return {
                    active = cur ~= nil,
                    sandbox_level = (cur and cur.sandbox and cur.sandbox.level) or "none",
                }
            end,
        })
    end,
}"#,
        )
        .unwrap();

        let mut b = env
            .host()
            .user_plugins()
            .no_session()
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } }));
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
        assert!(init.get("result").is_some(), "{init}");

        let direct = rpc_call(2, "confined_probe.confined_state", json!({})).await;
        assert_eq!(direct["result"], json!({ "active": true, "sandbox_level": "read-only" }), "{direct}");

        let via_services = rpc_call(
            3,
            "services.call",
            json!({ "service": "confined_probe", "method": "confined_state", "arguments": {} }),
        )
        .await;
        assert_eq!(via_services["result"], json!({ "active": true, "sandbox_level": "read-only" }), "{via_services}");

        let open = rpc_call(4, "confined_probe.open_state", json!({})).await;
        assert_eq!(open["result"], json!({ "active": false, "sandbox_level": "none" }), "{open}");

        let _ = rpc_call(5, "shutdown", json!({})).await;
        stop.cancel();
        drop(cli_w);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), srv_task).await;
        h.shutdown().await;
    })
    .await;
}

/// B16 (`fable-content.md:387`, `api6-plan.md`): `hooks.subscribe {event, priority?, timeout_ms?}`
/// replaces the legacy batch `hooks.subscribe`, `hooks.unsubscribe`, `hooks.next`, `hook.call`, and
/// `hook.notify`: single registration via `hooks` contract, reverse calls via D11 `callback.call`,
/// disposal via `registrations.release`, and immediate unblock on peer disconnect without hanging.
#[test]
fn hooks_subscribe_uses_callback_call_and_ends_on_release_or_disconnect() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(
        home.join("config/init.lua"),
        "mare.setup { peer = { allow = { 'hooks.subscribe', 'agent.prompt' } }, public_events = { 'tool/before' } }",
    )
    .unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(
        &faux,
        r#"[
            {"tool_calls":[{"name":"read","arguments":{"path":"a.txt"}}]},
            {"text":"done"},
            {"text":"after-release"},
            {"tool_calls":[{"name":"read","arguments":{"path":"a.txt"}}]},
            {"text":"after-disconnect"}
        ]"#,
    )
    .unwrap();
    std::fs::write(root.path().join("a.txt"), "hello\n").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--peer", "--model", "faux/echo"], &env, root.path());

    let init0 = client.call("initialize", json!({ "capabilities": { "callbacks": false } }));
    let caps_methods = init0["capabilities"]["methods"].as_array().unwrap();
    assert!(caps_methods.iter().any(|m| m == "hooks.subscribe"), "{caps_methods:?}");
    assert!(!caps_methods.iter().any(|m| m == "hooks.unsubscribe" || m == "hooks.next"), "{caps_methods:?}");
    assert!(init0["capabilities"]["callbacks"].get("hooks").is_none(), "{init0}");

    // Without capabilities.callbacks, hooks.subscribe fails with unsupported.
    let no_cb = client.call_err("hooks.subscribe", json!({ "event": "status/changed", "callbacks": ["handle"] }));
    assert_eq!(no_cb["data"]["code"], json!("unsupported"), "{no_cb}");

    // Re-initialize with capabilities.callbacks = true.
    let init1 = client.call("initialize", json!({ "capabilities": { "callbacks": true } }));
    let sid = init1["session_id"].as_str().expect("session_id").to_string();

    // Old mode/batch methods and hook.call reverse method are gone from schema.
    let schema_out = mare_cmd().args(["rpc", "schema"]).output().unwrap();
    assert!(schema_out.status.success());
    let schema: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    for removed in ["hooks.unsubscribe", "hooks.next"] {
        assert!(schema["methods"].get(removed).is_none(), "{removed} should be removed from schema");
    }
    for removed_rev in ["hook.call", "hook.notify"] {
        assert!(schema["callbacks"].get(removed_rev).is_none(), "{removed_rev} should be removed");
        assert!(schema["notifications"].get(removed_rev).is_none(), "{removed_rev} should be removed");
    }

    // Subscribe to emit (`status/changed`) and waterfall (`request/build`), check callback.call delivery.
    let status_reg = client.call(
        "hooks.subscribe",
        json!({ "event": "status/changed", "priority": 10, "callbacks": ["handle"] }),
    )["registration_id"]
        .as_str()
        .unwrap()
        .to_string();
    let build_reg =
        client
            .call("hooks.subscribe", json!({ "event": "request/build", "timeout_ms": 5000, "callbacks": ["handle"] }))
            ["registration_id"]
            .as_str()
            .unwrap()
            .to_string();

    let seen_status = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_build = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s_status = seen_status.clone();
    let s_build = seen_build.clone();
    let s_reg = status_reg.clone();
    let b_reg = build_reg.clone();
    client.on_method = Some(Box::new(move |c, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
            assert_eq!(msg["params"]["callback"], json!("handle"), "{msg}");
            let reg = msg["params"]["registration_id"].as_str().unwrap();
            let args = &msg["params"]["arguments"];
            if reg == s_reg {
                s_status.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(args["event"], json!("status/changed"), "{msg}");
                assert_eq!(args["mode"], json!("emit"), "{msg}");
                assert!(args["args"].is_array(), "{msg}");
                c.send(json!({ "id": msg["id"], "result": null }));
            } else if reg == b_reg {
                s_build.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(args["event"], json!("request/build"), "{msg}");
                assert_eq!(args["mode"], json!("waterfall"), "{msg}");
                assert!(args["args"].is_array(), "{msg}");
                c.send(json!({ "id": msg["id"], "result": { "next": true } }));
            } else {
                panic!("unexpected callback.call reg: {msg}");
            }
            return true;
        }
        false
    }));
    let p1 = client.call("agent.prompt", json!({ "session_id": sid, "input": "step 1" }));
    let _ = client.call("agent.wait", json!({ "session_id": sid, "turn_id": p1["turn_id"] }));
    assert!(seen_status.load(std::sync::atomic::Ordering::SeqCst) >= 1, "emit hook did not receive callback.call");
    assert!(seen_build.load(std::sync::atomic::Ordering::SeqCst) >= 1, "waterfall hook did not receive callback.call");

    // Release both via registrations.release; subsequent prompt delivers zero callback.call frames.
    assert_eq!(client.call("registrations.release", json!({ "registration_id": status_reg }))["removed"], json!(true));
    assert_eq!(client.call("registrations.release", json!({ "registration_id": build_reg }))["removed"], json!(true));
    let before_rel =
        (seen_status.load(std::sync::atomic::Ordering::SeqCst), seen_build.load(std::sync::atomic::Ordering::SeqCst));
    let p2 = client.call("agent.prompt", json!({ "session_id": sid, "input": "step 2" }));
    let _ = client.call("agent.wait", json!({ "session_id": sid, "turn_id": p2["turn_id"] }));
    assert_eq!(
        (seen_status.load(std::sync::atomic::Ordering::SeqCst), seen_build.load(std::sync::atomic::Ordering::SeqCst),),
        before_rel,
        "released hooks must not receive callback.call"
    );

    // Peer cannot subscribe `hooks.subscribe` (`access = "primary"`), even with callbacks capability.
    {
        let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
        let p_init = peer.call(
            "initialize",
            json!({ "protocolVersion": init1["protocolVersion"], "capabilities": { "callbacks": true } }),
        );
        assert!(p_init["error"].is_null(), "{p_init}");
        let p_sub = peer.call("hooks.subscribe", json!({ "event": "tool/before", "callbacks": ["handle"] }));
        assert_eq!(p_sub["error"]["data"]["code"], "denied", "hooks.subscribe must deny peers: {p_sub}");
    }
    // Primary subscribing to `tool/before` and dropping without replying fails closed cleanly (no hang/leak).
    client.call("events.subscribe", json!({ "include": ["agent/tool-end", "agent/message"] }));
    let tool_reg =
        client.call("hooks.subscribe", json!({ "event": "tool/before", "callbacks": ["handle"] }))["registration_id"]
            .as_str()
            .unwrap()
            .to_string();
    client.on_method = None;
    let disconnect_started = std::time::Instant::now();
    let p3 = client.call("agent.prompt", json!({ "session_id": sid, "input": "step 3" }));
    let denied_req = client.request("agent.wait", json!({ "session_id": sid, "turn_id": p3["turn_id"] }));
    loop {
        let msg = client.read();
        if msg.get("method").and_then(Value::as_str) == Some("callback.call") {
            assert_eq!(msg["params"]["registration_id"], json!(tool_reg), "{msg}");
            assert_eq!(msg["params"]["arguments"]["event"], json!("tool/before"), "{msg}");
            assert_eq!(msg["params"]["arguments"]["mode"], json!("policy"), "{msg}");
            // Close the callback channel without replying by revoking `capabilities.callbacks`.
            break;
        }
        client.dispatch(msg);
    }
    let _ = client.call("initialize", json!({ "capabilities": { "callbacks": false } }));
    let res = client.wait(denied_req).expect("revoked voter should fail closed cleanly, not hang");
    assert!(
        disconnect_started.elapsed() < std::time::Duration::from_secs(5),
        "disconnect took {:?}",
        disconnect_started.elapsed()
    );
    assert!(res.is_object(), "{res}");
    let tool_err = res["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool_result" && m["tool_name"] == "read")
        .expect("expected read tool_result in prompt messages");
    assert_eq!(tool_err["is_error"], json!(true), "disconnected voter must deny read: {tool_err}");
    assert!(!res.to_string().contains("hello"), "a.txt leaked past tool/before: {res}");
    assert!(
        !client.events.iter().filter(|ev| ev["turn_id"] == res["turn_id"]).any(|ev| ev.to_string().contains("hello")),
        "a.txt leaked into step 3 events: {:?}",
        client.events
    );
    client.shutdown_and_wait();
}

/// B16 A-review regression: `hooks.subscribe { timeout_ms }` enforces `minimum = 1`, clamps remote
/// callers to the host's `kernel.policy_timeout()` ceiling (cannot disable or exceed it), and
/// expires in-flight bus callbacks with `$/cancelRequest` rather than waiting for `callbackTimeoutMs`.
#[test]
fn hooks_subscribe_enforces_timeout_bounds_and_expires_in_flight() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(home.join("config/init.lua"), "mare.setup { policy_timeout_ms = 120 }").unwrap();
    let faux = root.path().join("faux.json");
    std::fs::write(
        &faux,
        r#"[
            {"tool_calls":[{"name":"read","arguments":{"path":"secret.txt"}}]},
            {"text":"done"},
            {"tool_calls":[{"name":"read","arguments":{"path":"secret.txt"}}]},
            {"text":"done-rw"},
            {"text":"done-2"},
            {"text":"done-bus"}
        ]"#,
    )
    .unwrap();
    std::fs::write(root.path().join("secret.txt"), "top-secret\n").unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), faux.display().to_string()),
    ]);
    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, root.path());
    let init = client
        .call("initialize", json!({ "capabilities": { "callbacks": true }, "callbackTimeoutMs": 999_999_999u64 }));
    let sid = init["session_id"].as_str().expect("session_id").to_string();

    // `timeout_ms <= 0` is rejected (`invalid_arguments`, schema minimum = 1).
    for bad in [0i64, -10] {
        let err = client
            .call_err("hooks.subscribe", json!({ "event": "tool/before", "timeout_ms": bad, "callbacks": ["handle"] }));
        assert_eq!(err["data"]["code"], json!("invalid_arguments"), "timeout_ms={bad}: {err}");
    }

    // 1. Over-large `timeout_ms` is clamped to host `policy_timeout_ms` (120ms): silent voter fails closed fast.
    let huge_sub =
        client
            .call("hooks.subscribe", json!({ "event": "tool/before", "timeout_ms": 999_999, "callbacks": ["handle"] }))
            ["registration_id"]
            .as_str()
            .unwrap()
            .to_string();
    let seen_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let c_flag = seen_cancel.clone();
    client.on_method = Some(Box::new(move |_c, msg| {
        if msg.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
            c_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            return true;
        }
        // Leave `callback.call` unanswered to trigger the clamped timeout.
        msg.get("method").and_then(Value::as_str) == Some("callback.call")
    }));
    client.call("events.subscribe", json!({ "include": ["agent/tool-end"] }));
    let t0 = std::time::Instant::now();
    let p0 = client.call("agent.prompt", json!({ "session_id": sid, "input": "read it" }));
    let res = client.call("agent.wait", json!({ "session_id": sid, "turn_id": p0["turn_id"] }));
    assert!(t0.elapsed() < std::time::Duration::from_secs(3), "clamped policy timeout took {:?}", t0.elapsed());
    let tool_err = res["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool_result" && m["tool_name"] == "read")
        .expect("expected read tool_result in prompt messages");
    assert_eq!(tool_err["is_error"], json!(true), "{tool_err}");
    assert!(!res.to_string().contains("top-secret"), "{res}");
    assert!(seen_cancel.load(std::sync::atomic::Ordering::SeqCst), "expected $/cancelRequest on timeout");
    client.call("registrations.release", json!({ "registration_id": huge_sub }));

    // 2. Over-large `timeout_ms` on `tool/rewrite` is clamped to `policy_timeout_ms` (120ms) and fails closed.
    seen_cancel.store(false, std::sync::atomic::Ordering::SeqCst);
    let rw_sub =
        client.call(
            "hooks.subscribe",
            json!({ "event": "tool/rewrite", "timeout_ms": 999_999, "callbacks": ["handle"] }),
        )["registration_id"]
            .as_str()
            .unwrap()
            .to_string();
    let t_rw = std::time::Instant::now();
    let p_rw = client.call("agent.prompt", json!({ "session_id": sid, "input": "read rw" }));
    let res_rw = client.call("agent.wait", json!({ "session_id": sid, "turn_id": p_rw["turn_id"] }));
    assert!(
        t_rw.elapsed() < std::time::Duration::from_secs(3),
        "clamped tool/rewrite timeout took {:?}",
        t_rw.elapsed()
    );
    let rw_tool_err = res_rw["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool_result" && m["tool_name"] == "read")
        .expect("expected read tool_result in rewrite prompt messages");
    assert_eq!(rw_tool_err["is_error"], json!(true), "{rw_tool_err}");
    assert!(!res_rw.to_string().contains("top-secret"), "{res_rw}");
    assert!(seen_cancel.load(std::sync::atomic::Ordering::SeqCst), "expected $/cancelRequest on rewrite timeout");
    client.call("registrations.release", json!({ "registration_id": rw_sub }));

    // 3. Short `timeout_ms = 50` on a bus hook expires faster than the large initialize `callbackTimeoutMs`.
    seen_cancel.store(false, std::sync::atomic::Ordering::SeqCst);
    let bus_sub =
        client.call("hooks.subscribe", json!({ "event": "status/changed", "timeout_ms": 50, "callbacks": ["handle"] }))
            ["registration_id"]
            .as_str()
            .unwrap()
            .to_string();
    let t1 = std::time::Instant::now();
    let p_bus = client.call("agent.prompt", json!({ "session_id": sid, "input": "trigger status" }));
    let _ = client.call("agent.wait", json!({ "session_id": sid, "turn_id": p_bus["turn_id"] }));
    assert!(t1.elapsed() < std::time::Duration::from_secs(3), "bus timeout_ms took {:?}", t1.elapsed());
    assert!(seen_cancel.load(std::sync::atomic::Ordering::SeqCst), "expected $/cancelRequest for bus timeout_ms");
    client.call("registrations.release", json!({ "registration_id": bus_sub }));

    // 4. Omitting `timeout_ms` on a remote bus hook still clamps to `policy_timeout_ms` (120ms),
    //    not `initialize.callbackTimeoutMs` (`MAX_CALLBACK_TIMEOUT_MS`).
    seen_cancel.store(false, std::sync::atomic::Ordering::SeqCst);
    let _bus_default_sub =
        client.call("hooks.subscribe", json!({ "event": "status/changed", "callbacks": ["handle"] }));
    let t2 = std::time::Instant::now();
    let p_def = client.call("agent.prompt", json!({ "session_id": sid, "input": "trigger default bus cap" }));
    let _ = client.call("agent.wait", json!({ "session_id": sid, "turn_id": p_def["turn_id"] }));
    assert!(
        t2.elapsed() < std::time::Duration::from_secs(3),
        "omitted bus timeout_ms bypassed policy_timeout_ms and took {:?}",
        t2.elapsed()
    );
    assert!(
        seen_cancel.load(std::sync::atomic::Ordering::SeqCst),
        "expected $/cancelRequest for omitted bus timeout_ms"
    );
    client.shutdown_and_wait();
}

#[test]
fn agent_steer_and_cancel_contracts_enforce_turn_states_idempotency_and_peers() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let script = root.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "turn-one" }, { "text": "turn-two" }]).to_string()).unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);

    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--yolo", "--model", "faux/echo"], &env, &work);
    let held_hook: std::rc::Rc<std::cell::RefCell<Option<Value>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
    let held_slot = std::rc::Rc::clone(&held_hook);
    client.on_method = Some(Box::new(move |_c, msg| {
        if msg["method"] == "callback.call"
            && msg["params"]["arguments"]["event"] == "request/ready"
            && held_slot.borrow().is_none()
        {
            *held_slot.borrow_mut() = Some(msg["id"].clone());
            return true;
        }
        false
    }));
    let init = client.call("initialize", json!({ "capabilities": { "callbacks": true } }));
    let session = init["session_id"].as_str().expect("session_id").to_string();
    client.call("hooks.subscribe", json!({ "event": "request/ready", "callbacks": ["handle"] }));
    client.call("events.subscribe", json!({ "include": ["agent/*"] }));

    // Legacy wire names are removed.
    for (legacy, body) in [
        ("prompt", json!({ "text": "legacy" })),
        ("prompt.try", json!({ "text": "legacy" })),
        ("steer", json!({ "text": "legacy" })),
        ("follow_up", json!({ "text": "legacy" })),
        ("abort", json!({})),
    ] {
        let err = client.call_err(legacy, body);
        assert_eq!(err["code"], -32601, "legacy `{legacy}` must be removed: {err}");
    }

    // Idle steer returns agent.no_active_turn error; idle cancel is idempotent with empty removed.
    let idle_steer = client.call_err("agent.steer", json!({ "session_id": session, "input": "idle steer" }));
    assert_eq!(idle_steer["data"]["code"], "agent.no_active_turn", "{idle_steer}");
    let idle_cancel = client.call("agent.cancel", json!({ "session_id": session }));
    assert!(idle_cancel.get("turn_id").is_none(), "{idle_cancel}");
    assert_eq!(idle_cancel["removed"], json!([]), "{idle_cancel}");
    assert_eq!(client.call("agent.list_queue", json!({ "session_id": session }))["data"], json!([]));

    // Hold turn 1 so we have an active turn_id.
    let started = client.call("agent.prompt", json!({ "session_id": session, "input": "hold turn 1" }));
    assert_eq!(started["status"], "started", "{started}");
    let turn_id = started["turn_id"].as_str().expect("turn_id").to_string();
    while held_hook.borrow().is_none() {
        let msg = client.read();
        client.dispatch(msg);
    }

    // Busy prompt with when_busy="reject" rejects with `busy` error; when_busy="queue" queues.
    let busy_rej =
        client.call_err("agent.prompt", json!({ "session_id": session, "input": "reject me", "when_busy": "reject" }));
    assert_eq!(busy_rej["data"]["code"], "busy", "{busy_rej}");
    let busy_q = client.call(
        "agent.prompt",
        json!({ "session_id": session, "input": "queued follow", "when_busy": "queue", "request_id": "prompt-q-1" }),
    );
    assert_eq!(busy_q["status"], "queued", "{busy_q}");
    let q_input_id = busy_q["input_id"].as_str().expect("input_id").to_string();

    // Update + delete queued item via contract methods.
    let updated = client.call(
        "agent.update_queued",
        json!({ "session_id": session, "input_id": q_input_id, "input": "edited follow", "lane": "steer" }),
    );
    assert_eq!(updated["input_id"], q_input_id, "{updated}");
    assert_eq!(updated["lane"], "steer", "{updated}");
    assert_eq!(updated["text"], "edited follow", "{updated}");
    client.call("agent.delete_queued", json!({ "session_id": session, "input_id": q_input_id }));
    assert_eq!(client.call("agent.list_queue", json!({ "session_id": session }))["data"], json!([]));

    // Wrong expected_turn_id -> agent.turn_mismatch with active turn_id; wrong cancel turn_id -> no-op.
    let stale_steer = client.call_err(
        "agent.steer",
        json!({ "session_id": session, "input": "wrong turn", "expected_turn_id": "turn-other" }),
    );
    assert_eq!(stale_steer["data"]["code"], "agent.turn_mismatch", "{stale_steer}");
    assert_eq!(stale_steer["data"]["data"]["turn_id"], turn_id, "{stale_steer}");
    let stale_cancel = client.call("agent.cancel", json!({ "session_id": session, "turn_id": "turn-other" }));
    assert!(stale_cancel.get("turn_id").is_none(), "{stale_cancel}");
    assert_eq!(stale_cancel["removed"], json!([]), "{stale_cancel}");
    assert_eq!(client.call("agent.get", json!({ "session_id": session }))["busy"], true);

    // Matching expected_turn_id with ContentPart[] + request_id queues & replays cleanly.
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
    let steer_args = json!({
        "session_id": session,
        "input": [
            { "type": "text", "text": "steer ordered" },
            { "type": "image", "mime": "image/png", "data": png },
            { "type": "file", "path": "notes.md", "mime": "text/markdown", "name": "notes" }
        ],
        "expected_turn_id": turn_id,
        "request_id": "steer-req-1",
    });
    let steered = client.call("agent.steer", steer_args.clone());
    let input_id = steered["input_id"].as_str().expect("input_id").to_string();
    assert_ne!(steered.get("duplicate").and_then(Value::as_bool), Some(true), "{steered}");
    client.wait_event("agent/queue");

    let replay_steer = client.call("agent.steer", steer_args);
    assert_eq!(replay_steer["input_id"], input_id, "{replay_steer}");
    assert_eq!(replay_steer["duplicate"], true, "{replay_steer}");

    let steer_conflict = client.call_err(
        "agent.steer",
        json!({ "session_id": session, "input": "changed", "expected_turn_id": turn_id, "request_id": "steer-req-1" }),
    );
    assert_eq!(steer_conflict["data"]["code"], "request_id_conflict", "{steer_conflict}");

    // Cancel with clear_queue=false cancels turn 1 and retains the steered queue item.
    let cancel_keep = client.call(
        "agent.cancel",
        json!({ "session_id": session, "turn_id": turn_id, "clear_queue": false, "request_id": "cancel-keep-1" }),
    );
    assert_eq!(cancel_keep["turn_id"], turn_id, "{cancel_keep}");
    assert_eq!(cancel_keep["removed"], json!([]), "{cancel_keep}");
    let held_id = held_hook.borrow_mut().take().unwrap();
    client.send(json!({ "id": held_id, "result": { "decision": "deny", "reason": "aborted" } }));
    client.wait_event("agent/end");

    let listed = client.call("agent.list_queue", json!({ "session_id": session }));
    assert_eq!(listed["data"].as_array().map(Vec::len), Some(1), "{listed}");

    // Start turn 2, enqueue a peer steer? First test peer denied when ungranted, then granted.
    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    peer.call("initialize", json!({ "protocolVersion": init["protocolVersion"] }));
    let denied = peer.call("agent.steer", json!({ "session_id": session, "input": "peer denied" }));
    assert_eq!(denied["error"]["data"]["code"], "denied", "{denied}");

    client.call("options.set", json!({ "values": { "peer": { "allow": ["agent.steer", "agent.cancel"] } } }));
    let started2 = client.call("agent.prompt", json!({ "session_id": session, "input": "hold turn 2" }));
    assert_eq!(started2["status"], "started", "{started2}");
    let turn2_id = started2["turn_id"].as_str().expect("turn2").to_string();
    while held_hook.borrow().is_none() {
        let msg = client.read();
        client.dispatch(msg);
    }

    let peer_steer =
        peer.call("agent.steer", json!({ "session_id": session, "input": "peer steer", "expected_turn_id": turn2_id }));
    assert!(peer_steer["result"]["input_id"].is_string(), "{peer_steer}");
    let peer_bad_path = peer
        .call("agent.steer", json!({ "session_id": session, "input": [{ "type": "image", "path": "secret.png" }] }));
    assert_eq!(peer_bad_path["error"]["code"], -32602, "{peer_bad_path}");

    // Peer cancel drains queued items and returns full attachment bytes.
    let cancel_req = json!({ "session_id": session, "request_id": "cancel-drain-1" });
    let cancelled = peer.call("agent.cancel", cancel_req.clone());
    assert_eq!(cancelled["result"]["turn_id"], turn2_id, "{cancelled}");
    let removed = cancelled["result"]["removed"].as_array().expect("removed");
    assert_eq!(removed.len(), 2, "{cancelled}");
    assert_eq!(removed[0]["images"][0]["data"], png, "{cancelled}");
    let held_id2 = held_hook.borrow_mut().take().unwrap();
    client.send(json!({ "id": held_id2, "result": { "decision": "deny", "reason": "aborted" } }));
    client.wait_event("agent/end");

    let cancel_replay = client.call("agent.cancel", cancel_req);
    assert_eq!(cancel_replay["turn_id"], turn2_id, "{cancel_replay}");
    assert_eq!(cancel_replay["duplicate"], true, "{cancel_replay}");
    let cancel_conflict = client.call_err(
        "agent.cancel",
        json!({ "session_id": session, "clear_queue": false, "request_id": "cancel-drain-1" }),
    );
    assert_eq!(cancel_conflict["data"]["code"], "request_id_conflict", "{cancel_conflict}");

    drop(peer);
    client.shutdown_and_wait();
}

#[tokio::test]
async fn agent_cancel_interrupts_when_poisoned_or_reloading_via_direct_or_services_call() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    local(async {
        let env = TestEnv::new().await;
        let host = env.host().faux(json!([{ "text": "hold turn" }])).build().await;
        let lua = host.lua().clone();
        let ctx = host.kernel.host_ctx().unwrap();
        let owner = host.kernel.host_owner().unwrap();

        let started_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate_release = std::sync::Arc::new(tokio::sync::Notify::new());
        let s_n = started_notify.clone();
        let g_r = gate_release.clone();
        let hook_fn = lua
            .create_async_function(move |lua, _: mlua::MultiValue| {
                let s_n = s_n.clone();
                let g_r = g_r.clone();
                async move {
                    s_n.notify_one();
                    g_r.notified().await;
                    mare_shared::lua::json_to_lua(&lua, &json!({ "decision": "allow" }))
                }
            })
            .unwrap();
        host.kernel
            .host_voter(
                &ctx,
                owner,
                "request/ready",
                hook_fn,
                mare_kernel::HostVoter { timeout: Some(std::time::Duration::ZERO), ..Default::default() },
            )
            .unwrap();

        let (client, server) = tokio::io::duplex(65536);
        let (sr, sw) = tokio::io::split(server);
        let server_task = tokio::task::spawn_local(mare_cli::rpc::serve(
            host.clone(),
            sr,
            sw,
            true,
            std::future::pending(),
        ));
        let (cr, mut cw) = tokio::io::split(client);
        let mut cr = BufReader::new(cr).lines();

        async fn send(w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, v: Value) {
            let line = format!("{}\n", serde_json::to_string(&v).unwrap());
            w.write_all(line.as_bytes()).await.unwrap();
        }
        async fn recv_id(
            r: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
            id: i64,
        ) -> Value {
            loop {
                let line = r.next_line().await.unwrap().unwrap();
                let v: Value = serde_json::from_str(&line).unwrap();
                if v.get("id").and_then(Value::as_i64) == Some(id) {
                    return v;
                }
            }
        }

        send(&mut cw, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} })).await;
        let init = recv_id(&mut cr, 1).await;
        let session_id = init["result"]["session_id"].as_str().unwrap().to_string();

        send(&mut cw, json!({ "jsonrpc": "2.0", "id": 2, "method": "agent.prompt", "params": { "session_id": session_id, "input": "work" } })).await;
        let prompt_res = recv_id(&mut cr, 2).await;
        assert_eq!(prompt_res["result"]["status"], "started", "{prompt_res}");
        let turn_id = prompt_res["result"]["turn_id"].as_str().unwrap().to_string();
        started_notify.notified().await;

        // Poison the session barrier AND hold the reload barrier concurrently:
        // services.call("agent", "cancel") must STILL cancel the active turn without waiting or failing.
        mare_binding::exec_gate::poison(&lua, "disk transaction failed");
        let _reload_hold = host.kernel.reload_hold();
        send(
            &mut cw,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "services.call",
                "params": {
                    "service": "agent",
                    "method": "cancel",
                    "arguments": { "session_id": session_id, "turn_id": turn_id }
                }
            }),
        )
        .await;
        let cancel_res = tokio::time::timeout(std::time::Duration::from_secs(2), recv_id(&mut cr, 3))
            .await
            .expect("agent.cancel must not wait on reload barrier");
        assert!(cancel_res.get("error").is_none(), "agent.cancel must succeed when poisoned: {cancel_res}");
        assert_eq!(cancel_res["result"]["turn_id"], turn_id, "{cancel_res}");
        assert_eq!(cancel_res["result"]["removed"], json!([]), "{cancel_res}");
        let st = host.state().await;
        assert!(
            st["turn_cancelled"] == true || st["busy"] == false,
            "turn must be cancelled or already settled: {st}"
        );

        gate_release.notify_one();
        drop(_reload_hold);
        send(
            &mut cw,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "agent.wait",
                "params": { "session_id": session_id, "turn_id": turn_id }
            }),
        )
        .await;
        let wait_res = tokio::time::timeout(std::time::Duration::from_secs(5), recv_id(&mut cr, 4))
            .await
            .expect("agent.wait after cancel");
        assert!(wait_res.get("error").is_none(), "{wait_res}");
        assert_eq!(wait_res["result"]["status"], "cancelled", "{wait_res}");
        drop(cw);
        drop(cr);
        let _ = server_task.await;
        host.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn agent_public_methods_strip_internal_opts_while_spi_accepts_them() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "public-ok" }])).build().await;
        expose(&h);

        let (forged_ok, forged_err, qo_ok, qo_err, img_ok, img_err, upd_ok, upd_err, spi_status, q_after_spi_rew): (
            bool,
            String,
            bool,
            String,
            bool,
            String,
            bool,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"
            local img = { { type = "image", mime = "image/png", data = "AQID" } }
            local function run_err(fn, ...)
                local ok, err = pcall(fn, ...)
                return ok, tostring(type(err) == "table" and err.message or err)
            end

            -- Public agent.prompt rejects internal-only fields (contract + guard).
            local ok_forged, err_forged = run_err(A.prompt, A, "forged", { turn_id = "forged-turn" })
            local ok_qo, err_qo = run_err(A.prompt, A, "public msg", { queue_only = true })
            local ok_img, err_img = run_err(A.prompt, A, "public msg", { images = img })

            -- SPI submit accepts queue_only and images without waking an idle agent.
            local queued = A:submit("spi queued", { queue_only = true, images = img })
            local q = A:list_queue().data
            assert(#q == 1 and q[1].input_id == queued.input_id, mare.json.encode(q))

            -- Public update_queued rejects internal images while SPI rewrite_queued keeps them.
            local ok_upd, err_upd = run_err(A.update_queued, A, q[1].input_id, { input = "edited-pub", images = img })
            A:rewrite_queued(q[1].input_id, { input = "edited-spi", images = img })
            local after_spi = mare.json.encode(A:list_queue().data)

            return ok_forged, err_forged, ok_qo, err_qo, ok_img, err_img, ok_upd, err_upd, queued.status, after_spi
            "#,
        )
        .await;

        assert!(!forged_ok && forged_err.contains("turn_id"), "{forged_err}");
        assert!(!qo_ok && qo_err.contains("queue_only"), "{qo_err}");
        assert!(!img_ok && img_err.contains("images"), "{img_err}");
        assert!(!upd_ok && upd_err.contains("images"), "{upd_err}");
        assert_eq!(spi_status, "queued");
        assert!(
            q_after_spi_rew.contains(r#""images":[{"mime":"image/png"}]"#) && q_after_spi_rew.contains("edited-spi"),
            "SPI rewrite_queued must accept internal images: {q_after_spi_rew}"
        );
        h.shutdown().await;
    })
    .await;
}

#[test]
fn agent_continue_executes_retained_steer_after_cancel_without_clearing_queue() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let script = root.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "steer-completed" }]).to_string()).unwrap();
    let env = std::collections::BTreeMap::from([
        ("MARE_HOME".to_string(), home.display().to_string()),
        ("MARE_FAUX_SCRIPT".to_string(), script.display().to_string()),
    ]);

    let mut client = crate::common::rpc::RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &env, &work);
    let held_hook: std::rc::Rc<std::cell::RefCell<Option<Value>>> = std::rc::Rc::new(std::cell::RefCell::new(None));
    let held_slot = std::rc::Rc::clone(&held_hook);
    client.on_method = Some(Box::new(move |_c, msg| {
        if msg["method"] == "callback.call"
            && msg["params"]["arguments"]["event"] == "request/ready"
            && held_slot.borrow().is_none()
        {
            *held_slot.borrow_mut() = Some(msg["id"].clone());
            return true;
        }
        false
    }));

    let init = client.call("initialize", json!({ "capabilities": { "callbacks": true } }));
    let session = init["session_id"].as_str().expect("session_id").to_string();
    client.call("hooks.subscribe", json!({ "event": "request/ready", "callbacks": ["handle"] }));
    client.call("events.subscribe", json!({ "include": ["agent/*"] }));

    let started = client.call("agent.prompt", json!({ "session_id": session, "input": "hold turn 1" }));
    let turn1 = started["turn_id"].as_str().expect("turn_id").to_string();
    while held_hook.borrow().is_none() {
        let msg = client.read();
        client.dispatch(msg);
    }

    let steered = client
        .call("agent.steer", json!({ "session_id": session, "input": "retained steer", "expected_turn_id": turn1 }));
    assert!(steered["input_id"].is_string(), "{steered}");
    client.wait_event("agent/queue");

    let cancelled =
        client.call("agent.cancel", json!({ "session_id": session, "turn_id": turn1, "clear_queue": false }));
    assert_eq!(cancelled["turn_id"], turn1, "{cancelled}");
    let held_id = held_hook.borrow_mut().take().unwrap();
    client.send(json!({ "id": held_id, "result": { "decision": "deny", "reason": "aborted" } }));
    client.wait_event("agent/end");

    let queue = client.call("agent.list_queue", json!({ "session_id": session }));
    assert_eq!(queue["data"].as_array().map(Vec::len), Some(1), "{queue}");
    assert_eq!(queue["data"][0]["lane"], "steer", "{queue}");

    let cont = client.call("agent.continue", json!({ "session_id": session }));
    let cont_turn = cont["turn_id"].as_str().expect("continue turn_id").to_string();
    let held_id2 = loop {
        if let Some(id) = held_hook.borrow_mut().take() {
            break id;
        }
        let msg = client.read();
        client.dispatch(msg);
    };
    client.send(json!({ "id": held_id2, "result": { "decision": "allow" } }));
    let done = client.call("agent.wait", json!({ "session_id": session, "turn_id": cont_turn }));
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["text"], "steer-completed", "{done}");
    assert_eq!(client.call("agent.list_queue", json!({ "session_id": session }))["data"], json!([]));
    let msgs = client.call("agent.list_messages", json!({ "session_id": session }));
    assert!(msgs.to_string().contains("retained steer"), "retained steer must run on continue: {msgs}");

    client.shutdown_and_wait();
}

#[tokio::test]
async fn agent_continue_cancel_during_agent_start_hook_does_not_stick_busy() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    local(async {
        let env = TestEnv::new().await;
        let host = env
            .host()
            .faux(json!([{ "text": "seed-ok" }, { "text": "resumed-after-continue" }, { "text": "fresh-prompt-ok" }]))
            .build()
            .await;
        expose(&host);
        let lua = host.lua().clone();

        exec(
            &host,
            r#"
            local t1 = A:prompt("seed").turn_id
            A:wait(t1)
            -- Retain a follow-up item cleanly via SPI queue_only without waking an idle turn.
            A:submit("queued for continue", { queue_only = true })
            "#,
        )
        .await;

        let start_entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let start_release = std::sync::Arc::new(tokio::sync::Notify::new());
        let se = start_entered.clone();
        let sr = start_release.clone();
        let hook = lua
            .create_async_function(move |_lua, _: mlua::MultiValue| {
                let se = se.clone();
                let sr = sr.clone();
                async move {
                    se.notify_one();
                    sr.notified().await;
                    Ok(())
                }
            })
            .unwrap();
        lua.globals().set("HOLD_AGENT_START", hook).unwrap();
        exec(&host, r#"C.cordis:on("agent/start", function() HOLD_AGENT_START() end)"#).await;

        let (client, server) = tokio::io::duplex(65536);
        let (sr_io, sw_io) = tokio::io::split(server);
        let server_task = tokio::task::spawn_local(mare_cli::rpc::serve(
            host.clone(),
            sr_io,
            sw_io,
            true,
            std::future::pending(),
        ));
        let (cr, mut cw) = tokio::io::split(client);
        let mut cr = BufReader::new(cr).lines();

        async fn send(w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, v: Value) {
            let line = format!("{}\n", serde_json::to_string(&v).unwrap());
            w.write_all(line.as_bytes()).await.unwrap();
        }
        async fn recv_id(
            r: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
            id: i64,
        ) -> Value {
            loop {
                let line = r.next_line().await.unwrap().unwrap();
                let v: Value = serde_json::from_str(&line).unwrap();
                if v.get("id").and_then(Value::as_i64) == Some(id) {
                    return v;
                }
            }
        }

        send(&mut cw, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} })).await;
        let init = recv_id(&mut cr, 1).await;
        let session_id = init["result"]["session_id"].as_str().unwrap().to_string();

        // Call `agent.continue`, wait until `agent/start` listener blocks, then send $/cancelRequest.
        send(&mut cw, json!({ "jsonrpc": "2.0", "id": 2, "method": "agent.continue", "params": { "session_id": session_id } })).await;
        start_entered.notified().await;
        send(&mut cw, json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 2 } })).await;
        let cont_res = recv_id(&mut cr, 2).await;
        start_release.notify_one();

        assert!(
            cont_res.get("error").is_none(),
            "agent.continue must mark_committed before spawning agent/start so $/cancelRequest never aborts mid-claim: {cont_res}"
        );
        let cont_turn = cont_res["result"]["turn_id"].as_str().expect("turn_id").to_string();
        send(
            &mut cw,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "agent.wait", "params": { "session_id": session_id, "turn_id": cont_turn } }),
        )
        .await;
        let wait_res = recv_id(&mut cr, 3).await;
        assert_eq!(wait_res["result"]["status"], "completed", "{wait_res}");

        send(&mut cw, json!({ "jsonrpc": "2.0", "id": 4, "method": "agent.get", "params": { "session_id": session_id } })).await;
        let got = recv_id(&mut cr, 4).await;
        assert_eq!(got["result"]["busy"], false, "agent.get().busy must return false: {got}");

        send(
            &mut cw,
            json!({ "jsonrpc": "2.0", "id": 5, "method": "agent.prompt", "params": { "session_id": session_id, "input": "fresh", "when_busy": "reject" } }),
        )
        .await;
        let fresh = recv_id(&mut cr, 5).await;
        assert_eq!(fresh["result"]["status"], "started", "{fresh}");

        drop(cw);
        drop(cr);
        let _ = server_task.await;
        host.shutdown().await;
    })
    .await;
}

#[test]
fn rpc_and_peer_reject_spi_methods_and_internal_fields_on_steer_and_continue() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let work = root.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let env = std::collections::BTreeMap::from([("MARE_HOME".to_string(), home.display().to_string())]);

    let mut client =
        crate::common::rpc::RpcClient::spawn(&["--rpc", "--peer", "--yolo", "--model", "faux/echo"], &env, &work);
    let init = client.call("initialize", json!({}));
    let session = init["session_id"].as_str().expect("session_id").to_string();

    let spi_names = ["submit", "steer_input", "resume", "rewrite_queued", "messages"];
    let rpc_methods = init["capabilities"]["methods"].as_array().unwrap();
    for name in spi_names {
        let full = format!("agent.{name}");
        assert!(!rpc_methods.iter().any(|m| m == &full), "{full} must not appear in initialize capabilities");
    }
    let listed = client.call("services.list", json!({}));
    let agent_entry = listed.as_array().unwrap().iter().find(|s| s["name"] == "agent").expect("agent service");
    let exported = agent_entry["methods"].as_object().unwrap();
    for name in spi_names {
        assert!(!exported.contains_key(name), "agent.{name} SPI must not appear in services.list");
    }

    client.call(
        "options.set",
        json!({ "values": { "peer": { "allow": [
            "agent.submit",
            "agent.steer_input",
            "agent.resume",
            "agent.rewrite_queued",
            "agent.messages",
            "agent.steer",
            "agent.continue"
        ] } } }),
    );
    let mut peer = crate::common::rpc::PeerClient::connect(&home, client.pid());
    peer.call("initialize", json!({ "protocolVersion": init["protocolVersion"] }));

    for name in spi_names {
        let wire_method = format!("agent.{name}");
        let direct_primary = client.call_err(&wire_method, json!({ "session_id": session }));
        assert_eq!(direct_primary["code"], -32601, "primary direct {wire_method}: {direct_primary}");
        let direct_peer = peer.call(&wire_method, json!({ "session_id": session }));
        assert_eq!(direct_peer["error"]["code"], -32601, "peer direct {wire_method}: {direct_peer}");

        let svc_primary = client.call_err(
            "services.call",
            json!({ "service": "agent", "method": name, "arguments": { "session_id": session } }),
        );
        assert_eq!(svc_primary["code"], -32601, "primary services.call {wire_method}: {svc_primary}");
        let svc_peer = peer.call(
            "services.call",
            json!({ "service": "agent", "method": name, "arguments": { "session_id": session } }),
        );
        assert_eq!(svc_peer["error"]["code"], -32601, "peer services.call {wire_method}: {svc_peer}");
    }

    for (field, val) in [
        ("turn_id", json!("forged")),
        ("images", json!([{ "type": "image", "mime": "image/png", "data": "AQID" }])),
        ("custom_message", json!({ "type": "t", "content": "c" })),
    ] {
        let mut args = json!({ "session_id": session, "input": "hi" });
        args[field] = val;
        let err = client.call_err("agent.steer", args.clone());
        assert_eq!(err["code"], -32602, "primary agent.steer `{field}`: {err}");
        let peer_res = peer.call("agent.steer", args);
        assert_eq!(peer_res["error"]["code"], -32602, "peer agent.steer `{field}`: {peer_res}");
    }

    for (field, val) in [
        ("messages", json!([])),
        ("history_model", json!("faux/echo")),
        ("queued", json!(true)),
        ("transition_id", json!("t1")),
    ] {
        let mut args = json!({ "session_id": session });
        args[field] = val;
        let err = client.call_err("agent.continue", args.clone());
        assert_eq!(err["code"], -32602, "primary agent.continue `{field}`: {err}");
        let peer_res = peer.call("agent.continue", args);
        assert_eq!(peer_res["error"]["code"], -32602, "peer agent.continue `{field}`: {peer_res}");
    }

    drop(peer);
    client.shutdown_and_wait();
}

#[tokio::test]
async fn host_spi_cancel_propagates_to_follow_up_and_steer() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);

        exec(
            &h,
            r#"
            ENTERED_TX, ENTERED_RX = mare.task.channel()
            CAPTURED_CANCEL_TYPES = {}
            local orig_submit = A.submit
            A.submit = function(self, input, opts, ...)
                CAPTURED_CANCEL_TYPES[#CAPTURED_CANCEL_TYPES + 1] = type(opts and opts.cancel)
                ENTERED_TX:send(true)
                opts.cancel:wait()
                return orig_submit(self, input, opts, ...)
            end
            local orig_steer = A.steer_input
            A.steer_input = function(self, input, opts, ...)
                CAPTURED_CANCEL_TYPES[#CAPTURED_CANCEL_TYPES + 1] = type(opts and opts.cancel)
                ENTERED_TX:send(true)
                opts.cancel:wait()
                return orig_steer(self, input, opts, ...)
            end
            "#,
        )
        .await;

        let tok_follow = tokio_util::sync::CancellationToken::new();
        let h_c = h.clone();
        let tf_c = tok_follow.clone();
        let follow_task = tokio::task::spawn_local(async move {
            h_c.follow_up_with_cancel(
                "spi cancelled follow",
                json!({ "source": "peer", "peer_message": true, "queue_only": true }),
                tf_c,
            )
            .await
        });
        exec(&h, "assert(ENTERED_RX:recv())").await;
        tok_follow.cancel();
        let follow_err = tokio::time::timeout(std::time::Duration::from_secs(2), follow_task)
            .await
            .expect("follow_up_with_cancel should unblock when cancelled")
            .unwrap()
            .unwrap_err();
        assert!(follow_err.to_string().contains("cancelled"), "{follow_err}");

        let tok_steer = tokio_util::sync::CancellationToken::new();
        let h_s = h.clone();
        let ts_s = tok_steer.clone();
        let steer_task = tokio::task::spawn_local(async move {
            h_s.steer_with_cancel("spi cancelled steer", json!({ "source": "peer", "peer_message": true }), ts_s).await
        });
        exec(&h, "assert(ENTERED_RX:recv())").await;
        tok_steer.cancel();
        let steer_err = tokio::time::timeout(std::time::Duration::from_secs(2), steer_task)
            .await
            .expect("steer_with_cancel should unblock when cancelled")
            .unwrap()
            .unwrap_err();
        assert!(steer_err.to_string().contains("cancelled"), "{steer_err}");

        // Reload barrier must also abort immediately when cancel fires.
        let _reload = h.kernel.reload_hold();
        let pre_cancel = tokio_util::sync::CancellationToken::new();
        pre_cancel.cancel();
        let reload_err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            h.follow_up_with_cancel("held", json!({ "peer_message": true, "queue_only": true }), pre_cancel),
        )
        .await
        .expect("reload barrier must cancel cleanly")
        .unwrap_err();
        assert!(reload_err.to_string().contains("cancelled"), "{reload_err}");
        drop(_reload);

        let captured: String = eval(&h, "return table.concat(CAPTURED_CANCEL_TYPES, ',')").await;
        assert_eq!(captured, "userdata,userdata");
        assert_eq!(eval::<i64>(&h, "return #A:list_queue().data").await, 0);
        h.shutdown().await;
    })
    .await;
}
