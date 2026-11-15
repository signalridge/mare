use super::*;

fn recv_until<R: std::io::BufRead, W: std::io::Write>(
    rpc: &mut LineRpc<R, W>,
    mut pred: impl FnMut(&Value) -> bool,
) -> Value {
    loop {
        let m = rpc.read();
        if pred(&m) {
            return m;
        }
    }
}

#[test]
fn rpc_commands_register_list_invoke_cancel_and_unregister() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "ok" }]).to_string()).unwrap();

    let mut child = Command::new(mare_bin())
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

    // Without capabilities.commands, commands.register must be rejected.
    let init_no_cap = rpc.call("initialize", json!({ "protocolVersion": "2.0" }), |_| json!(null));
    assert!(init_no_cap.get("error").is_none(), "{init_no_cap}");
    let denied =
        rpc.call("commands.register", json!({ "name": "hostcmd", "description": "host command" }), |_| json!(null));
    assert!(denied.get("error").is_some(), "expected capability error: {denied}");

    // Re-initialize with capabilities.commands = true.
    let init =
        rpc.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "commands": true } }), |_| {
            json!(null)
        });
    assert!(init.get("error").is_none(), "{init}");
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in ["commands.register", "commands.list", "commands.unregister"] {
        assert!(methods.iter().any(|v| v == m), "missing {m} in capabilities.methods");
    }

    let reg = rpc.call(
        "commands.register",
        json!({ "name": "hostcmd", "description": "host command", "availability": ["always"] }),
        |_| json!(null),
    );
    assert!(reg.get("error").is_none(), "{reg}");
    let reg_id = reg["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(reg["result"]["name"], "hostcmd");

    // Duplicate registration without replace=true must fail.
    let dup = rpc.call("commands.register", json!({ "name": "hostcmd" }), |_| json!(null));
    assert!(dup.get("error").is_some(), "duplicate without replace must fail: {dup}");

    // commands.list includes the registered command.
    let list = rpc.call("commands.list", json!({}), |_| json!(null));
    assert!(list.get("error").is_none(), "{list}");
    assert!(
        list["result"].as_array().unwrap().iter().any(|c| c["name"] == "hostcmd"),
        "commands.list missing hostcmd: {list}"
    );

    // command.run invokes command.call on the host.
    let mut called_args = None;
    let mut called_reg_id = None;
    let run = rpc.call("command.run", json!({ "text": "/hostcmd hello world" }), |cb| {
        assert_eq!(cb["method"], "command.call", "{cb}");
        called_args = cb["params"]["args"].as_str().map(str::to_string);
        called_reg_id = cb["params"]["registrationId"].as_str().map(str::to_string);
        json!({ "ok": true })
    });
    assert!(run.get("error").is_none(), "{run}");
    assert_eq!(called_args.as_deref(), Some("hello world"));
    assert_eq!(called_reg_id.as_deref(), Some(reg_id.as_str()));

    // In-flight command.call is cancelled ($/cancelRequest) when commands.unregister is called.
    let run_id = json!(rpc.request("command.run", json!({ "text": "/hostcmd slow" })));
    let cb = recv_until(&mut rpc, |m| m.get("method").and_then(|v| v.as_str()) == Some("command.call"));
    let cb_id = cb["id"].clone();
    let unreg_id = json!(rpc.request("commands.unregister", json!({ "id": reg_id })));
    let mut unreg_resp = None;
    let mut cancel_seen = false;
    let mut run_done = false;
    while unreg_resp.is_none() || !cancel_seen || !run_done {
        let m = rpc.read();
        if m["id"] == unreg_id {
            unreg_resp = Some(m);
        } else if m["id"] == run_id {
            run_done = true;
        } else if m.get("method").and_then(|v| v.as_str()) == Some("$/cancelRequest") && m["params"]["id"] == cb_id {
            cancel_seen = true;
        }
    }
    let unreg = unreg_resp.unwrap();
    assert_eq!(unreg["result"]["removed"], true, "{unreg}");

    // Second unregister returns removed=false, and commands.list no longer has hostcmd.
    let unreg2 = rpc.call("commands.unregister", json!({ "id": reg_id }), |_| json!(null));
    assert_eq!(unreg2["result"]["removed"], false, "{unreg2}");
    let list2 = rpc.call("commands.list", json!({}), |_| json!(null));
    assert!(
        !list2["result"].as_array().unwrap().iter().any(|c| c["name"] == "hostcmd"),
        "hostcmd should be removed: {list2}"
    );

    // Re-register and verify withdrawing capability via re-initialize cleans it up.
    let reg2 = rpc.call("commands.register", json!({ "name": "hostcmd2" }), |_| json!(null));
    assert!(reg2.get("error").is_none(), "{reg2}");
    let reinit =
        rpc.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "commands": false } }), |_| {
            json!(null)
        });
    assert!(reinit.get("error").is_none(), "{reinit}");
    let list3 = rpc.call("commands.list", json!({}), |_| json!(null));
    assert!(
        !list3["result"].as_array().unwrap().iter().any(|c| c["name"] == "hostcmd2"),
        "hostcmd2 should be withdrawn when commands capability is withdrawn: {list3}"
    );

    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn rpc_providers_register_stream_cancel_and_unregister() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, json!([{ "text": "faux fallback" }]).to_string()).unwrap();

    let mut child = Command::new(mare_bin())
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

    let init =
        rpc.call("initialize", json!({ "protocolVersion": "2.0", "capabilities": { "providers": true } }), |_| {
            json!(null)
        });
    assert!(init.get("error").is_none(), "{init}");
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for m in ["providers.register", "providers.unregister"] {
        assert!(methods.iter().any(|v| v == m), "missing {m} in capabilities.methods");
    }

    let reg = rpc.call(
        "providers.register",
        json!({
            "name": "hostprov",
            "defaultModel": "m1",
            "models": [{ "id": "m1", "name": "Host Model 1", "contextWindow": 128000, "maxOutput": 4096 }]
        }),
        |_| json!(null),
    );
    assert!(reg.get("error").is_none(), "{reg}");
    let reg_id = reg["result"]["id"].as_str().unwrap().to_string();

    let models = rpc.call("models.list", json!({}), |_| json!(null));
    assert!(
        models["result"]["models"].as_array().unwrap().iter().any(|m| m["ref"] == "hostprov/m1"),
        "models.list missing hostprov/m1: {models}"
    );

    let set_model = rpc.call("options.set", json!({ "values": { "model": "hostprov/m1" } }), |_| json!(null));
    assert!(set_model.get("error").is_none(), "{set_model}");

    let sub = rpc.call("events.subscribe", json!({}), |_| json!(null));
    assert!(sub.get("error").is_none(), "{sub}");

    // Streaming prompt: host sends provider.stream_delta chunks then returns final assistant message.
    let prompt_id = json!(rpc.request("prompt", json!({ "text": "say hi", "wait": true })));
    let mut deltas = Vec::new();
    let mut stream_cb_seen = false;
    let prompt_resp;
    loop {
        let m = rpc.read();
        if m.get("method").and_then(|v| v.as_str()) == Some("event")
            && m["params"]["type"] == "agent/stream"
            && m["params"]["data"]["type"] == "text_delta"
        {
            if let Some(d) = m["params"]["data"]["delta"].as_str() {
                deltas.push(d.to_string());
            }
            continue;
        }
        if m.get("method").and_then(|v| v.as_str()) == Some("provider.stream") {
            stream_cb_seen = true;
            assert_eq!(m["params"]["registrationId"], reg_id);
            assert_eq!(m["params"]["provider"], "hostprov");
            let stream_id = m["params"]["streamId"].as_str().unwrap().to_string();
            rpc.send(json!({
                "jsonrpc": "2.0",
                "method": "provider.stream_delta",
                "params": { "streamId": stream_id, "event": { "type": "text_delta", "delta": "Hello, " } }
            }));
            rpc.send(json!({
                "jsonrpc": "2.0",
                "method": "provider.stream_delta",
                "params": { "streamId": stream_id, "event": { "type": "text_delta", "delta": "world!" } }
            }));
            rpc.send(json!({
                "jsonrpc": "2.0",
                "id": m["id"],
                "result": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "Hello, world!" }],
                    "stopReason": "stop",
                    "usage": { "input": 5, "output": 2 }
                }
            }));
            continue;
        }
        if m["id"] == prompt_id {
            prompt_resp = m;
            break;
        }
    }
    assert!(stream_cb_seen);
    assert!(prompt_resp.get("error").is_none(), "{prompt_resp}");
    assert_eq!(prompt_resp["result"]["result"]["text"], "Hello, world!", "{prompt_resp}");
    assert_eq!(deltas, vec!["Hello, ", "world!"], "streamed deltas must arrive in order");

    // In-flight provider.stream cancellation via abort sends $/cancelRequest.
    let p2_id = json!(rpc.request("prompt", json!({ "text": "slow stream", "wait": true })));
    let cb2 = recv_until(&mut rpc, |m| m.get("method").and_then(|v| v.as_str()) == Some("provider.stream"));
    let cb2_id = cb2["id"].clone();
    let abort_id = json!(rpc.request("abort", json!({})));
    let mut cancel_seen = false;
    let mut abort_done = false;
    let mut p2_done = false;
    while !cancel_seen || !abort_done || !p2_done {
        let m = rpc.read();
        if m["id"] == abort_id {
            abort_done = true;
        } else if m["id"] == p2_id {
            p2_done = true;
        } else if m.get("method").and_then(|v| v.as_str()) == Some("$/cancelRequest") && m["params"]["id"] == cb2_id {
            cancel_seen = true;
        }
    }

    // Unregister removes the provider and its models.
    let unreg = rpc.call("providers.unregister", json!({ "id": reg_id }), |_| json!(null));
    assert_eq!(unreg["result"]["removed"], true, "{unreg}");
    let models_after = rpc.call("models.list", json!({}), |_| json!(null));
    assert!(
        !models_after["result"]["models"].as_array().unwrap().iter().any(|m| m["ref"] == "hostprov/m1"),
        "hostprov/m1 should be removed after unregister: {models_after}"
    );

    let shutdown = rpc.call("shutdown", json!({}), |_| panic!("unexpected callback"));
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    drop(rpc);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
