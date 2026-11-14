//! Process-level frontends against the real binary: `--rpc` (stdlib Python client), ACP over
//! stdio, the headless `--json` event contract, and terminal restore under a PTY.

use std::io::BufReader;
use std::process::{Command, Stdio};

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
    let mut child = Command::new(mare_bin())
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

    let schema_out = Command::new(mare_bin()).args(["rpc", "schema"]).env("MARE_HOME", home.path()).output().unwrap();
    assert!(schema_out.status.success(), "{}", String::from_utf8_lossy(&schema_out.stderr));
    let schema: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    for m in ["realtime.start", "realtime.append", "realtime.stop"] {
        assert!(schema["methods"][m].is_object(), "schema missing {m}");
    }
    assert!(schema["notifications"]["realtime.audio_delta"].is_object());
    assert_eq!(schema["errors"]["unsupported"], -32004);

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
        assert_eq!(res["error"]["code"], -32004, "{method}: {res}");
        assert_eq!(res["error"]["data"]["kind"], "unsupported", "{method}: {res}");
        assert_eq!(res["error"]["data"]["capability"], "realtime", "{method}: {res}");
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
        assert_eq!(res["error"]["code"], -32004, "{payload}: {res}");
        assert_eq!(res["error"]["data"]["kind"], "unsupported", "{payload}: {res}");
        assert_eq!(res["error"]["data"]["capability"], "video", "{payload}: {res}");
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

    let mut child = Command::new(mare_bin())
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
    assert_eq!(res["error"]["code"], -32004, "{res}");
    assert_eq!(res["error"]["data"]["kind"], "unsupported", "{res}");
    assert_eq!(res["error"]["data"]["capability"], "video", "{res}");

    rpc.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}
