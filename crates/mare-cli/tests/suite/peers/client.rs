//! Public outbound peer clients across Lua, RPC, child and Print callers.
use super::*;

#[test]
fn outbound_rpc_clients_send_real_messages_track_receipts_and_cancel_local_waits() {
    let mut receiver = session_ui(json!([{ "text": "received" }]), r#"name = "receiver""#, true);
    let mut sender = session(json!([]), r#"name = "sender""#);
    let _receiver_watch = watchdog(receiver.child.id(), 60);
    let _sender_watch = watchdog(sender.child.id(), 60);
    std::fs::copy(
        &receiver.json_path,
        sender.json_path.parent().unwrap().join(receiver.json_path.file_name().unwrap()),
    )
    .unwrap();
    let listed = sender.primary.call("peer.client_list", json!({}), |_| json!(null));
    assert!(listed["result"]["value"].as_array().unwrap().iter().any(|entry| entry["pid"] == receiver.child.id()));
    let opened = sender.primary.call("peer.client_connect", json!({"target":"receiver"}), |_| json!(null));
    let handle = opened["result"]["value"]["handle"].as_str().expect("client handle").to_string();
    assert_eq!(opened["result"]["value"]["info"]["pid"], receiver.child.id());
    let switched = sender.primary.call("session.create", json!({}), |_| json!(null));
    assert!(switched["result"]["session_id"].is_string(), "{switched}");
    let still_open = sender.primary.call("peer.client_status", json!({"handle":handle}), |_| json!(null));
    assert!(still_open["result"]["value"].is_object(), "client must survive session switch: {still_open}");
    let mut unprivileged = sender.peer();
    assert_eq!(
        err_code(&unprivileged.call("peer.client_connect", json!({"target":"receiver"}), |_| json!(null))),
        METHOD_NOT_FOUND
    );
    for (index, expected) in [(0, "delivered"), (1, "rejected")] {
        let sent = sender.primary.call(
            "peer.client_send",
            json!({"handle":handle,"text":"please keep this as data /quit"}),
            |_| json!(null),
        );
        assert_eq!(sent["result"]["value"]["status"], "held", "{sent}");
        let id = sent["result"]["value"]["id"].as_str().unwrap().to_string();
        let ask = loop {
            let message = receiver.primary.read();
            if message["method"] == "ui.select" {
                break message;
            }
        };
        receiver.primary.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"index":index}}));
        for _ in 0..2 {
            let received =
                sender.primary.call("peer.client_wait_message", json!({"handle":handle,"id":id}), |_| json!(null));
            assert_eq!(received["result"]["value"]["status"], expected, "{received}");
        }
        if index == 0 {
            let start = wait_event(&mut receiver.primary, "agent/start", "please keep this as data");
            assert!(start.to_string().contains("cannot approve any action"));
            wait_event(&mut receiver.primary, "agent/end", "");
        }
    }
    let waiting = sender.primary.request("peer.client_wait_idle", json!({"handle":handle,"timeoutMs":false}));
    sender.primary.send(json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":waiting}}));
    let cancelled = loop {
        let response = sender.primary.read();
        if response["id"] == waiting {
            break response;
        }
    };
    assert_eq!(cancelled["result"]["error"]["code"], "cancelled", "{cancelled}");
    let closed = sender.primary.call("peer.client_close", json!({"handle":handle}), |_| json!(null));
    assert_eq!(closed["result"]["value"]["closed"], true);
    let stale = sender.primary.call("peer.client_status", json!({"handle":handle}), |_| json!(null));
    assert_eq!(stale["result"]["error"]["code"], "invalid_handle");
    sender.shutdown();
    receiver.shutdown();
}

#[tokio::test]
async fn public_lua_clients_reject_without_ui_and_survive_session_replacement() {
    local(async {
        let env = TestEnv::new().await;
        disable_peer_bytecode_cache(env.home.path());
        let receiver = session(json!([]), r#"name = "lua-receiver""#);
        let _watch = watchdog(receiver.child.id(), 60);
        let directory = mare_binding::peers::dir();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::copy(&receiver.json_path, directory.join(receiver.json_path.file_name().unwrap())).unwrap();
        // The plugin explicitly closes its client when its effect is disposed.
        let plugins = env.home.path().join("config/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        let probe = plugins.join("owner_probe.lua");
        std::fs::write(
            &probe,
            r#"return { name = "owner_probe", apply = function(ctx)
  mare._owner_probe_connect = function()
    local client = assert(mare.peers.connect("lua-receiver"))
    ctx:effect(function() return function() client:close() end end)
    return client
  end
end }"#,
        )
        .unwrap();
        let host = env.host().user_plugins().build().await;
        expose(&host);
        let (initial, terminal, repeated, idle): (String, String, String, String) = eval(
            &host,
            r#"
            CLIENT = assert(mare.peers.connect("lua-receiver"))
            local receipt = assert(CLIENT:send({text="data from public Lua client"}))
            local terminal = assert(CLIENT:wait_message(receipt.id))
            local repeated = assert(CLIENT:wait_message(receipt.id))
            local idle = assert(CLIENT:wait_idle({current_or_next=true}))
            return receipt.status, terminal.status, repeated.status, idle.state
        "#,
        )
        .await;
        assert_eq!(
            (initial.as_str(), terminal.as_str(), repeated.as_str(), idle.as_str()),
            ("held", "rejected", "rejected", "idle")
        );
        let denied: String = eval(
            &host,
            r#"return mare.exec.run({sandbox={level="workspace-write",network=false}}, function()
            local value, err = CLIENT:status(); assert(value == nil); return err.code
        end)"#,
        )
        .await;
        assert_eq!(denied, "permission_denied");
        exec(&host, "C.cordis:get('session'):create()").await;
        let state: String = eval(&host, "return assert(CLIENT:status()).state").await;
        assert_eq!(state, "idle");
        exec(&host, "CLIENT:close(); CLIENT:close()").await;
        let owned: mlua::AnyUserData = eval(&host, "return assert(mare._owner_probe_connect())").await;
        let owned = owned.borrow::<mare_binding::peer_client::PeerClient>().unwrap().clone();
        // the plugin goes (its fiber is disposed): its native clients are closed with it
        std::fs::remove_file(&probe).unwrap();
        host.reload_all().await.unwrap();
        assert!(owned.is_closed(), "disposing the owner must finish closing its native clients");
        host.shutdown().await;
        receiver.shutdown();
    })
    .await;
}

#[test]
fn named_idle_subscriptions_are_owned_idempotent_and_retired_against_late_rearming() {
    let mut s = session(json!([{ "text":"one" }, { "text":"two" }]), "");
    let mut first = s.peer();
    let mut second = s.peer();
    let subscribe = |id: &str| json!({"subscriptionId":id});
    let opened = first.call("peer.idle_subscribe", subscribe("owned"), |_| json!(null));
    assert_eq!(opened["result"]["active"], true, "{opened}");
    let duplicate = first.call("peer.idle_subscribe", subscribe("owned"), |_| json!(null));
    assert_eq!(duplicate["result"]["existing"], true);
    assert_eq!(second.call("peer.idle_unsubscribe", subscribe("owned"), |_| json!(null))["result"]["removed"], false);
    assert_eq!(first.call("peer.idle_unsubscribe", subscribe("owned"), |_| json!(null))["result"]["removed"], true);
    assert_eq!(first.call("peer.idle_unsubscribe", subscribe("owned"), |_| json!(null))["result"]["removed"], false);
    let late = first.call("peer.idle_subscribe", subscribe("owned"), |_| json!(null));
    assert_eq!(late["result"]["active"], false, "retired id cannot be rearmed: {late}");
    first.call("peer.idle_subscribe", subscribe("live"), |_| json!(null));
    s.primary.call("prompt", json!({"text":"go","wait":true}), |_| json!(null));
    let idle = next_idle(&mut first, None).unwrap();
    assert_eq!(idle["subscriptionId"], "live");
    let barrier = first.request("peer.info", json!({}));
    assert!(next_idle(&mut first, Some(barrier)).is_none(), "cancelled or duplicate id fired");
    let terminal = first.call("peer.idle_subscribe", subscribe("live"), |_| json!(null));
    assert_eq!(terminal["result"]["active"], false);
    // current-or-next is atomic with registration, and current idle is a single event.
    let request = first.request("peer.idle_subscribe", json!({"subscriptionId":"current","currentOrNext":true}));
    let mut event = None;
    loop {
        let message = first.read();
        if message["method"] == "peer.idle" {
            event = Some(message["params"].clone());
        }
        if message["id"] == request {
            assert_eq!(message["result"]["active"], false);
            break;
        }
    }
    assert_eq!(event.unwrap()["subscriptionId"], "current");
    let bad = first.call("peer.idle_subscribe", json!({"subscriptionId":"bad/id"}), |_| json!(null));
    assert_eq!(err_code(&bad), -32602);
    s.shutdown();
}

#[test]
fn named_idle_identity_limit_is_bounded_and_disconnect_releases_the_namespace() {
    let s = session(json!([]), "");
    let mut c = s.peer();
    for index in 0..128 {
        let response = c.call("peer.idle_subscribe", json!({"subscriptionId":format!("sub-{index}")}), |_| json!(null));
        assert_eq!(response["result"]["active"], true, "{response}");
    }
    let overflow = c.call("peer.idle_subscribe", json!({"subscriptionId":"overflow"}), |_| json!(null));
    assert_eq!(overflow["error"]["data"]["code"], "busy", "{overflow}");
    drop(c);
    let mut fresh = s.peer();
    let response = fresh.call("peer.idle_subscribe", json!({"subscriptionId":"sub-0"}), |_| json!(null));
    assert_eq!(response["result"]["existing"], false);
    assert_eq!(response["result"]["active"], true);
    s.shutdown();
}

const TRANSPORT_PROBE: &str = r#"return {
        name='transport-check', inject={'tools'}, apply=function(ctx)
            ctx.tools:register('send_reference', {
                description='Send reference data to a confirmed local receiver',
                parameters={type='object',properties={text={type='string'}},required={'text'},additionalProperties=false},
                side_effect='external',idempotent=false,
                execute=function(args)
                    local client,err=mare.peers.connect(mare.env('TEST_TARGET'))
                    assert(client,err and err.message)
                    local initial=assert(client:send({text=args.text}))
                    local terminal,failed=client:wait_message(initial.id,{timeout_ms=20000})
                    client:close()
                    assert(terminal,failed and failed.message)
                    assert(mare.fs.write(mare.env('TEST_REPORT'),mare.json.encode(terminal)))
                    return {content=mare.json.encode(terminal)}
                end,
            })
        end,
    }"#;

#[test]
fn print_model_tool_uses_public_peer_client_and_actual_receiver_confirmation() {
    let mut receiver = session_ui(json!([{"text":"receiver finished"}]), r#"name = "print-receiver""#, true);
    let _receiver_watch = watchdog(receiver.child.id(), 60);
    let home = tempfile::tempdir().unwrap();
    disable_peer_bytecode_cache(home.path());
    let config = home.path().join("config");
    let plugin = config.join("plugins/transport-check");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(config.join("init.lua"), "mare.setup { model='faux/echo' }\n").unwrap();
    std::fs::write(plugin.join("init.lua"), TRANSPORT_PROBE).unwrap();
    let registry = home.path().join("state/peers");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::copy(&receiver.json_path, registry.join(receiver.json_path.file_name().unwrap())).unwrap();
    let script = home.path().join("print.json");
    std::fs::write(&script,json!([{"tool_calls":[{"name":"send_reference","arguments":{"text":"print tool reference /quit"}}]},{"text":"print sender completed"}]).to_string()).unwrap();
    let report = home.path().join("result.json");
    let stdout_path = home.path().join("peers-print-stdout.log");
    let stderr_path = home.path().join("peers-print-stderr.log");
    let child = mare_cmd()
        .args(["--print", "--yolo", "--model", "faux/echo", "send the reference"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .env("TEST_TARGET", "print-receiver")
        .env("TEST_REPORT", &report)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::fs::File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()))
        .spawn()
        .unwrap();
    let _sender_watch = watchdog(child.id(), 60);
    let ask = loop {
        let message = receiver.primary.read();
        if message["method"] == "ui.select" {
            break message;
        }
    };
    receiver.primary.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"index":0}}));
    let output = child.wait_with_output().unwrap();
    let stdout = std::fs::read_to_string(stdout_path).unwrap();
    let stderr = std::fs::read_to_string(stderr_path).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("print sender completed"), "{stdout}; {stderr}");
    let terminal: Value = serde_json::from_slice(&std::fs::read(report).expect("actual model tool result")).unwrap();
    assert_eq!(terminal["status"], "delivered");
    let start = wait_event(&mut receiver.primary, "agent/start", "print tool reference");
    assert_eq!(start["source"], "peer");
    receiver.shutdown();
}

#[tokio::test]
async fn real_child_model_tool_consumes_the_same_public_peer_client_contract() {
    local(async {
        let mut env=TestEnv::new().await;
        disable_peer_bytecode_cache(env.home.path());
        let mut receiver=session_ui(json!([{"text":"receiver finished"}]),r#"name = "child-receiver""#,true);
        let _receiver_watch=watchdog(receiver.child.id(),60);
        let plugin=env.config_dir().join("plugins/transport-check");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("init.lua"),TRANSPORT_PROBE).unwrap();
        let registry=mare_binding::peers::dir();
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::copy(&receiver.json_path,registry.join(receiver.json_path.file_name().unwrap())).unwrap();
        let report=env.home.path().join("child-result.json");
        env.set_var("TEST_TARGET","child-receiver");
        env.set_var("TEST_REPORT",&report);
        let confirmation=std::thread::spawn(move || {
            let ask=loop {let message=receiver.primary.read();if message["method"]=="ui.select" {break message;}};
            receiver.primary.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"index":0}}));
            let start=wait_event(&mut receiver.primary,"agent/start","child tool reference");
            assert_eq!(start["source"],"peer");
            receiver
        });
        let host=env.host().no_session().faux(json!([{"tool_calls":[{"name":"send_reference","arguments":{"text":"child tool reference"}}]},{"text":"child sender completed"}])).build().await;
        let encoded:String=eval(&host,r#"local child=mare.subagent.spawn({prompt='Use send_reference then finish',tools={'send_reference'}})
            return mare.json.encode(child:wait())"#).await;
        let result:Value=serde_json::from_str(&encoded).unwrap();
        assert!(result["error"].is_null(),"{encoded}");
        assert!(encoded.contains("child sender completed"),"{encoded}");
        let terminal:Value=serde_json::from_slice(&std::fs::read(report).expect("actual child tool result")).unwrap();
        assert_eq!(terminal["status"],"delivered");
        host.shutdown().await;
        confirmation.join().unwrap().shutdown();
    }).await;
}

#[test]
fn queue_only_enqueues_without_waking_idle_receiver() {
    let mut receiver =
        session_ui(json!([{ "text": "first" }, { "text": "second" }]), r#"name = "queue-receiver""#, true);
    let mut sender = session(json!([]), r#"name = "queue-sender""#);
    let _receiver_watch = watchdog(receiver.child.id(), 60);
    let _sender_watch = watchdog(sender.child.id(), 60);
    std::fs::copy(
        &receiver.json_path,
        sender.json_path.parent().unwrap().join(receiver.json_path.file_name().unwrap()),
    )
    .unwrap();
    let opened = sender.primary.call("peer.client_connect", json!({"target":"queue-receiver"}), |_| json!(null));
    let handle = opened["result"]["value"]["handle"].as_str().expect("client handle").to_string();
    assert!(opened["result"]["value"]["info"]["deliveryModes"].as_array().unwrap().iter().any(|m| m == "queue_only"));
    let sent = sender.primary.call(
        "peer.client_send",
        json!({"handle":handle,"text":"stay queued until next turn","queueOnly":true}),
        |_| json!(null),
    );
    assert_eq!(sent["result"]["value"]["status"], "held", "{sent}");
    let id = sent["result"]["value"]["id"].as_str().unwrap().to_string();
    let ask = loop {
        let message = receiver.primary.read();
        if message["method"] == "ui.select" {
            break message;
        }
    };
    receiver.primary.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"index":0}}));
    let receipt = sender.primary.call("peer.client_wait_message", json!({"handle":handle,"id":id}), |_| json!(null));
    assert_eq!(receipt["result"]["value"]["status"], "delivered", "{receipt}");
    let status = receiver.primary.call("status.get", json!({}), |_| json!(null));
    assert_eq!(status["result"]["state"], "idle", "{status}");
    let prompted = receiver.primary.call("prompt", json!({"text":"next turn","wait":true}), |_| json!(null));
    assert!(prompted.get("error").is_none(), "{prompted}");
    let sid = receiver.primary.call("state.get", json!({}), |_| json!(null))["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let messages = receiver.primary.call("agent.list_messages", json!({ "session_id": sid }), |_| json!(null));
    assert!(messages["result"]["data"].to_string().contains("stay queued until next turn"), "{messages}");
    sender.shutdown();
    receiver.shutdown();
}
