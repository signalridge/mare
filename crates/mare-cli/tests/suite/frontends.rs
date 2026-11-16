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

#[cfg(unix)]
#[test]
fn generic_service_rpc_registration_callbacks_and_owned_lifecycle() {
    python_helper("services_rpc.py");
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

#[cfg(unix)]
#[test]
fn structured_errors_reach_lua_and_rpc_callers_as_one_value() {
    python_helper("errors_rpc.py");
}

#[cfg(unix)]
#[test]
fn theme_rpc_lifecycle_and_faux_continuity() {
    python_helper("themes_rpc.py");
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
