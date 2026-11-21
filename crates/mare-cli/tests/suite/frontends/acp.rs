//! Real process regressions for acp.
use super::*;

/// `mare acp` with a scripted faux model in a temp MARE_HOME.
fn acp(script: Value) -> (std::process::Child, tempfile::TempDir) {
    acp_with_args(script, &[], &[])
}

/// Spawn `mare acp` against an existing `MARE_HOME` directory.
pub(super) fn acp_in_home(
    home: &std::path::Path,
    script: Value,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> std::process::Child {
    let path = home.join("faux.json");
    std::fs::write(&path, script.to_string()).unwrap();
    let mut cmd = mare_cmd();
    cmd.args(["--model", "faux/echo"])
        .args(extra_args)
        .arg("acp")
        .env("MARE_HOME", home)
        .env("MARE_FAUX_SCRIPT", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.spawn().unwrap()
}

/// Read JSON-RPC messages until response `id` arrives, collecting matching `session/update` payloads.
pub(super) fn read_until<R: std::io::BufRead, W: std::io::Write>(
    rpc: &mut LineRpc<R, W>,
    id: u64,
    session_id: Option<&str>,
) -> (Value, Vec<Value>) {
    let mut updates = Vec::new();
    let resp = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            if session_id.is_none_or(|sid| m["params"]["sessionId"] == sid) {
                updates.push(m["params"]["update"].clone());
            }
        } else if m.get("method").is_none() && m["id"] == id {
            break m;
        }
    };
    (resp, updates)
}

fn acp_with_args(
    script: Value,
    extra_args: &[&str],
    envs: &[(&str, &str)],
) -> (std::process::Child, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let child = acp_in_home(home.path(), script, extra_args, envs);
    (child, home)
}

#[test]
fn acp_prompt_ends_turn_cancel_cancels_and_unknown_session_errors() {
    let (mut child, home) = acp(json!([
        { "text": "hello from mare" },
        { "text": "x".repeat(4000), "delay_ms": 20 }
    ]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    // prompt → streamed message chunks → end_turn
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }));
    let mut chunks = String::new();
    let res = loop {
        let m = rpc.read();
        if m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
            chunks.push_str(m["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        } else if m["id"] == id {
            break m;
        }
    };
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert_eq!(chunks, "hello from mare");

    // a slow prompt is cancelled by session/cancel
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "long" }] }));
    loop {
        // wait until this prompt is streaming (late updates of the first prompt don't count)
        let m = rpc.read();
        if m["params"]["update"]["content"]["text"].as_str().is_some_and(|t| t.starts_with('x')) {
            break;
        }
    }
    rpc.notify("session/cancel", json!({ "sessionId": sid }));
    let res = rpc.wait(id, |_| json!(null));
    assert_eq!(res["result"]["stopReason"], "cancelled", "{res}");

    // an unknown session is a JSON-RPC error, never end_turn
    let res =
        rpc.call("session/prompt", json!({ "sessionId": "nope", "prompt": [{ "type": "text", "text": "x" }] }), |_| {
            json!(null)
        });
    assert!(res.get("error").is_some(), "{res}");
    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_capabilities_authenticate_and_config_options() {
    let (mut child, home) = acp(json!([{ "text": "ok" }]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let caps = &init["result"]["agentCapabilities"];
    assert_eq!(caps["mcpCapabilities"]["http"], true, "{init}");
    assert_eq!(caps["promptCapabilities"]["image"], true, "{init}");
    assert_eq!(caps["promptCapabilities"]["embeddedContext"], true, "{init}");
    assert!(caps["sessionCapabilities"]["list"].is_object(), "{init}");
    assert!(caps["sessionCapabilities"]["resume"].is_object(), "{init}");
    assert!(caps["sessionCapabilities"]["close"].is_object(), "{init}");

    let auth = rpc.call("authenticate", json!({ "methodId": "none" }), |_| json!(null));
    assert!(auth.get("result").is_some(), "{auth}");

    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();
    let opts = s["result"]["configOptions"].as_array().unwrap_or_else(|| panic!("{s}"));
    let model_opt = opts.iter().find(|o| o["id"] == "model").unwrap_or_else(|| panic!("{s}"));
    assert_eq!(model_opt["currentValue"], "faux/echo", "{s}");

    // set_config_option rejects unknown configId and unknown model
    let bad_id =
        rpc.call("session/set_config_option", json!({ "sessionId": sid, "configId": "nope", "value": "x" }), |_| {
            json!(null)
        });
    assert_eq!(bad_id["error"]["code"], -32602, "{bad_id}");

    let bad_val = rpc.call(
        "session/set_config_option",
        json!({ "sessionId": sid, "configId": "model", "value": "no/such-model" }),
        |_| json!(null),
    );
    assert_eq!(bad_val["error"]["code"], -32602, "{bad_val}");

    // valid set_config_option succeeds
    let ok_set = rpc.call(
        "session/set_config_option",
        json!({ "sessionId": sid, "configId": "model", "value": "faux/echo" }),
        |_| json!(null),
    );
    assert!(ok_set["result"]["configOptions"].is_array(), "{ok_set}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_session_list_resume_and_close() {
    let (mut child, home) =
        acp_with_args(json!([{ "text": "first turn" }, { "text": "resumed turn" }]), &["--name", "named-acp"], &[]);
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    // Run one prompt so the session is persisted to disk
    let p1 =
        rpc.call("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }), |_| {
            json!(null)
        });
    assert_eq!(p1["result"]["stopReason"], "end_turn", "{p1}");

    // Active session is excluded from session/list
    let listed_active = rpc.call("session/list", json!({ "cwd": cwd }), |_| json!(null));
    let arr = listed_active["result"]["sessions"].as_array().unwrap_or_else(|| panic!("{listed_active}"));
    assert!(!arr.iter().any(|e| e["sessionId"] == sid), "{listed_active}");

    // Resuming an already-active session fails with invalid params
    let dup_resume =
        rpc.call("session/resume", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(dup_resume["error"]["code"], -32602, "{dup_resume}");

    // Close the session
    let closed = rpc.call("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    // Now session/list includes the closed session with title from --name
    let listed = rpc.call("session/list", json!({ "cwd": cwd }), |_| json!(null));
    let arr = listed["result"]["sessions"].as_array().unwrap_or_else(|| panic!("{listed}"));
    let entry = arr.iter().find(|e| e["sessionId"] == sid).unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(entry["title"], "named-acp", "{listed}");

    // Resume with mismatched cwd fails
    let wrong_cwd = std::env::temp_dir().join("nonexistent-acp-cwd");
    let bad_resume =
        rpc.call("session/resume", json!({ "sessionId": sid, "cwd": wrong_cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(bad_resume["error"]["code"], -32602, "{bad_resume}");

    // Resume with matching cwd succeeds and can run a prompt
    let resumed =
        rpc.call("session/resume", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert!(resumed["result"]["configOptions"].is_array(), "{resumed}");
    let p2 = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "again" }] }),
        |_| json!(null),
    );
    assert_eq!(p2["result"]["stopReason"], "end_turn", "{p2}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_mcp_validation_and_df5_cli_flags() {
    // --strict-config with unparseable MARE_* env var fails startup with exit code 2
    let (mut bad_child, _) = acp_with_args(json!([]), &["--strict-config"], &[("MARE_EFFORT", "[bad")]);
    let status = bad_child.wait().unwrap();
    assert_eq!(status.code(), Some(2));

    // -C, --approve, --approve-mcps work and session/new validates mcpServers & cwd
    let workdir = tempfile::tempdir().unwrap();
    let workdir_canon = dunce::canonicalize(workdir.path()).unwrap();
    let (mut child, _) = acp_with_args(
        json!([{ "text": "ok" }]),
        &["--approve", "--approve-mcps", "-C", workdir_canon.to_str().unwrap()],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    // Relative stdio command is rejected
    let bad_mcp = rpc.call(
        "session/new",
        json!({
            "cwd": workdir_canon,
            "mcpServers": [{ "name": "rel", "command": "relative/bin", "args": [], "env": [] }]
        }),
        |_| json!(null),
    );
    assert_eq!(bad_mcp["error"]["code"], -32602, "{bad_mcp}");

    // Empty cwd falls back to -C workdir
    let ok = rpc.call("session/new", json!({ "cwd": "", "mcpServers": [] }), |_| json!(null));
    assert!(ok["result"]["sessionId"].is_string(), "{ok}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_permission_request_forwards_and_resolves_tool_approval() {
    let (mut child, home) = acp_with_args(
        json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "acp-test.txt", "content": "ok" } }] },
            { "text": "ran tool" }
        ]),
        &["--permission", "read-only", "--approval-policy", "ask"],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let mut saw_permission_req = false;
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let res = rpc.wait(id, |req| {
        if req["method"] == "session/request_permission" {
            saw_permission_req = true;
            assert_eq!(req["params"]["sessionId"], sid, "{req}");
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } })
        } else {
            json!(null)
        }
    });
    assert!(saw_permission_req, "expected session/request_permission call");
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_prompt_preserves_interleaved_text_and_image_order() {
    let (mut child, home) = acp(json!([{ "text": "ok" }]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let res = rpc.call(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [
                { "type": "text", "text": "before" },
                { "type": "image", "data": "AQID", "mimeType": "image/png" },
                { "type": "text", "text": "after" }
            ]
        }),
        |_| json!(null),
    );
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");

    let closed = rpc.call("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();

    // Verify the persisted user message kept [text("before"), image, text("after")] in order.
    let mut session_files = Vec::new();
    let mut dirs = vec![home.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                {
                    session_files.push(p);
                }
            }
        }
    }
    assert_eq!(session_files.len(), 1, "expected 1 session file, got {session_files:?}");
    let raw = std::fs::read_to_string(&session_files[0]).unwrap();
    let user_msg = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "message" && v["message"]["role"] == "user")
        .unwrap_or_else(|| panic!("missing user message in {raw}"));
    let content = user_msg["message"]["content"].as_array().unwrap_or_else(|| panic!("{user_msg}"));
    assert_eq!(content.len(), 3, "{user_msg}");
    assert_eq!(content[0], json!({ "type": "text", "text": "before" }), "{user_msg}");
    assert_eq!(content[1]["type"], "image", "{user_msg}");
    assert_eq!(content[1]["mime"], "image/png", "{user_msg}");
    assert!(content[1]["attachment"].is_string() || content[1]["data"] == "AQID", "{user_msg}");
    assert_eq!(content[2], json!({ "type": "text", "text": "after" }), "{user_msg}");
}

#[test]
fn acp_image_prompt_is_refused_when_the_current_model_has_no_image_input() {
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("text-only-model.lua"),
        r#"
return {
    name = "text-only-model",
    inject = { "llm" },
    apply = function(ctx)
        ctx.llm:register_provider({
            name = "text-only",
            no_key = true,
            models = { { id = "plain", name = "Plain", images = false } },
            stream = function()
                return { role = "assistant", content = { { type = "text", text = "ok" } }, stop_reason = "stop" }
            end,
        })
    end,
}
"#,
    )
    .unwrap();
    let script_path = home.path().join("faux.json");
    std::fs::write(&script_path, json!([{ "text": "seed response" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let session = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = session["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{session}")).to_string();

    let seed =
        rpc.call("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "seed" }] }), |_| {
            json!(null)
        });
    assert_eq!(seed["result"]["stopReason"], "end_turn", "{seed}");
    let selected = rpc.call(
        "session/set_config_option",
        json!({ "sessionId": sid, "configId": "model", "value": "text-only/plain" }),
        |_| json!(null),
    );
    let options = selected["result"]["configOptions"].as_array().unwrap_or_else(|| panic!("{selected}"));
    let model = options.iter().find(|option| option["id"] == "model").unwrap_or_else(|| panic!("{selected}"));
    assert_eq!(model["currentValue"], "text-only/plain", "{selected}");

    let mut session_files = Vec::new();
    let mut dirs = vec![home.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                {
                    session_files.push(p);
                }
            }
        }
    }
    assert_eq!(session_files.len(), 1, "expected 1 session file, got {session_files:?}");
    let before = std::fs::read(&session_files[0]).unwrap();

    let rejected = rpc.call(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [
                { "type": "text", "text": "must not be saved" },
                { "type": "image", "data": "AQID", "mimeType": "image/png" }
            ]
        }),
        |_| json!(null),
    );
    let message = "the current model `text-only/plain` does not accept images; switch the model (config option `model`) or send text only";
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert_eq!(rejected["error"]["data"], message, "{rejected}");
    assert_eq!(std::fs::read(&session_files[0]).unwrap(), before, "rejected prompt changed the session file");

    let text_only = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "text still works" }] }),
        |_| json!(null),
    );
    assert_eq!(text_only["result"]["stopReason"], "end_turn", "{text_only}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_image_prompt_returns_internal_when_get_model_fails() {
    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join("config");
    let plugins_dir = config_dir.join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(config_dir.join("init.lua"), "mare.plugin(\"llm\", { enabled = false })\n").unwrap();
    std::fs::write(
        plugins_dir.join("broken-llm.lua"),
        r#"return {
    name = "broken-llm",
    provide = { "llm" },
    apply = function(ctx)
        local S = require("cordis").class("BrokenLlm", mare.Service)
        function S:constructor(c)
            S.super.constructor(self, c, "llm")
        end
        local methods = {
            "list_models", "get_model", "set_model", "set_effort", "list_providers",
            "login", "logout", "register_provider", "provider_from_config",
            "provider_config", "login_io", "no_browser", "api_key_source",
            "refresh_models", "efforts", "providers", "provider", "models",
            "resolve", "current", "ready", "prepare", "restore_snapshot",
            "select_model", "select_effort", "reset_session_model",
            "reset_session_effort", "effort", "raw_effort", "clamp_effort",
            "effort_options", "define_params", "param_list", "resolve_params",
            "apply_params", "set_param", "cycle_param", "explain_params",
            "explain_lines", "route_of", "register_wire", "wire",
            "describe_wire", "wire_owner", "remember_param", "note_param",
            "params_log", "spawn_params", "stream", "classify", "http_error",
            "close_response", "stream_error", "transform_messages", "fingerprint",
            "invalidate_api_key", "complete", "supports_remote_compact",
            "compact_remote", "text_of", "auth_get", "auth_set",
            "refresh_credential", "logged_in", "credential_sources",
            "active_credential", "status_lines", "has_credentials", "alias_target",
            "model_default", "refresh_catalog", "api_key", "has_api_key",
            "has_auth", "active_scope", "global_effort", "scoped_effort",
            "recent", "set_active_scope", "clear_scope", "login_api_key",
            "base_url", "constrain_tools", "constrain_request", "readiness",
            "prepare_request", "request_ready",
        }
        for _, m in ipairs(methods) do
            S[m] = function() end
        end
        function S:models() return {} end
        function S:list_models() return {} end
        function S:effort_options() return {} end
        function S:recent() return {} end
        function S:get_model() error("get_model boom") end
        ctx:plugin(S)
    end,
}"#,
    )
    .unwrap();
    let script_path = home.path().join("faux.json");
    std::fs::write(&script_path, json!([{ "text": "ok" }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let session = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = session["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{session}")).to_string();

    let rejected = rpc.call(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [{ "type": "image", "data": "AQID", "mimeType": "image/png" }]
        }),
        |_| json!(null),
    );
    assert_eq!(rejected["error"]["code"], -32603, "get_model lookup failure must be InternalError: {rejected}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_audio_prompt_content_is_refused() {
    let (mut child, home) = acp(json!([{ "text": "ok" }]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let session = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = session["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{session}"));
    let rejected = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "audio", "data": "AQID", "mimeType": "audio/wav" }] }),
        |_| json!(null),
    );
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert_eq!(rejected["error"]["data"], "audio prompt content is not supported", "{rejected}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_concurrent_sessions_keep_snapshot_journals_isolated() {
    let w1 = tempfile::tempdir().unwrap();
    let w2 = tempfile::tempdir().unwrap();
    let w1_canon = dunce::canonicalize(w1.path()).unwrap();
    let w2_canon = dunce::canonicalize(w2.path()).unwrap();

    let (mut child, home) = acp_with_args(
        json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "first.txt", "content": "one" } }], "delay_ms": 20 },
            { "text": "done 1", "delay_ms": 20 },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "second.txt", "content": "two" } }], "delay_ms": 20 },
            { "text": "done 2", "delay_ms": 20 }
        ]),
        &["--permission", "auto"],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let s1 = rpc.call("session/new", json!({ "cwd": w1_canon, "mcpServers": [] }), |_| json!(null));
    let sid1 = s1["result"]["sessionId"].as_str().unwrap().to_string();
    let s2 = rpc.call("session/new", json!({ "cwd": w2_canon, "mcpServers": [] }), |_| json!(null));
    let sid2 = s2["result"]["sessionId"].as_str().unwrap().to_string();
    assert_ne!(sid1, sid2);

    // Run both sessions' prompts concurrently in the same `mare acp` process.
    let id1 =
        rpc.request("session/prompt", json!({ "sessionId": sid1, "prompt": [{ "type": "text", "text": "edit 1" }] }));
    let id2 =
        rpc.request("session/prompt", json!({ "sessionId": sid2, "prompt": [{ "type": "text", "text": "edit 2" }] }));
    let (mut r1, mut r2) = (None, None);
    while r1.is_none() || r2.is_none() {
        let m = rpc.read();
        if m.get("method").is_some() {
            continue;
        }
        if m["id"] == id1 {
            r1 = Some(m);
        } else if m["id"] == id2 {
            r2 = Some(m);
        }
    }
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");
    assert_eq!(r2["result"]["stopReason"], "end_turn", "{r2}");

    // Verify each session's snapshot journal on disk only recorded its own file.
    let mut journals: Vec<String> = Vec::new();
    fn collect_indexes(dir: &std::path::Path, out: &mut Vec<String>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    collect_indexes(&p, out);
                } else if p.file_name().and_then(|n| n.to_str()) == Some("index.jsonl")
                    && let Ok(text) = std::fs::read_to_string(&p)
                {
                    out.push(text);
                }
            }
        }
    }
    collect_indexes(home.path(), &mut journals);
    assert_eq!(journals.len(), 2, "expected 2 independent snapshot journals, got {journals:?}");
    let p1 = w1_canon.join("first.txt").to_string_lossy().into_owned();
    let p2 = w2_canon.join("first.txt").to_string_lossy().into_owned();
    let has_s1_only = journals.iter().filter(|j| j.contains(&p1) && !j.contains(&p2)).count();
    let has_s2_only = journals.iter().filter(|j| j.contains(&p2) && !j.contains(&p1)).count();
    assert_eq!(has_s1_only, 1, "journals: {journals:?}");
    assert_eq!(has_s2_only, 1, "journals: {journals:?}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_concurrent_sessions_real_ids_and_close_isolation() {
    let (mut child, home) = acp(json!([
        { "text": "s1-turn1" },
        { "text": "s2-turn1" },
        { "text": "s2-turn2" }
    ]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();

    let r1 = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let s1 = r1["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{r1}")).to_string();
    let r2 = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let s2 = r2["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{r2}")).to_string();
    assert_ne!(s1, s2, "concurrent sessions must have distinct ids");

    // Persist both sessions via prompt
    let p1 =
        rpc.call("session/prompt", json!({ "sessionId": s1, "prompt": [{ "type": "text", "text": "hi 1" }] }), |_| {
            json!(null)
        });
    assert_eq!(p1["result"]["stopReason"], "end_turn", "{p1}");
    let p2 =
        rpc.call("session/prompt", json!({ "sessionId": s2, "prompt": [{ "type": "text", "text": "hi 2" }] }), |_| {
            json!(null)
        });
    assert_eq!(p2["result"]["stopReason"], "end_turn", "{p2}");

    // Close only s1
    let closed = rpc.call("session/close", json!({ "sessionId": s1 }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    // s1 appears in session/list (closed), s2 remains active and excluded
    let listed = rpc.call("session/list", json!({ "cwd": cwd }), |_| json!(null));
    let arr = listed["result"]["sessions"].as_array().unwrap_or_else(|| panic!("{listed}"));
    assert!(arr.iter().any(|e| e["sessionId"] == s1), "closed s1 should be listed with real durable id: {listed}");
    assert!(!arr.iter().any(|e| e["sessionId"] == s2), "active s2 must remain excluded: {listed}");

    // Prompting closed s1 fails; s2 continues working unaffected
    let p1_after =
        rpc.call("session/prompt", json!({ "sessionId": s1, "prompt": [{ "type": "text", "text": "after" }] }), |_| {
            json!(null)
        });
    assert_eq!(p1_after["error"]["code"], -32602, "{p1_after}");

    let p2_after = rpc.call(
        "session/prompt",
        json!({ "sessionId": s2, "prompt": [{ "type": "text", "text": "still up" }] }),
        |_| json!(null),
    );
    assert_eq!(p2_after["result"]["stopReason"], "end_turn", "{p2_after}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();

    // Verify persisted session headers match the ACP sessionIds
    let mut header_ids = std::collections::HashSet::new();
    let mut dirs = vec![home.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                    && p.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                    && let Some(first) =
                        std::fs::read_to_string(&p).ok().and_then(|s| s.lines().next().map(str::to_string))
                    && let Ok(v) = serde_json::from_str::<Value>(&first)
                    && let Some(id) = v.get("id").and_then(|x| x.as_str())
                {
                    header_ids.insert(id.to_string());
                }
            }
        }
    }
    assert!(header_ids.contains(&s1), "missing durable header for {s1}: {header_ids:?}");
    assert!(header_ids.contains(&s2), "missing durable header for {s2}: {header_ids:?}");
}

#[test]
fn acp_concurrent_sessions_route_permissions_without_crosstalk() {
    let dir1 = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    let cwd1 = dunce::canonicalize(dir1.path()).unwrap();
    let cwd2 = dunce::canonicalize(dir2.path()).unwrap();

    let (mut child, _home) = acp_with_args(
        json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "out.txt", "content": "written" } }] },
            { "text": "done" }
        ]),
        &["--permission", "read-only", "--approval-policy", "ask"],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let s1 = rpc.call("session/new", json!({ "cwd": cwd1, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let s2 = rpc.call("session/new", json!({ "cwd": cwd2, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let req1 =
        rpc.request("session/prompt", json!({ "sessionId": s1, "prompt": [{ "type": "text", "text": "write 1" }] }));
    let req2 =
        rpc.request("session/prompt", json!({ "sessionId": s2, "prompt": [{ "type": "text", "text": "write 2" }] }));

    let mut perm1_id: Option<Value> = None;
    let mut perm2_id: Option<Value> = None;
    let mut prompt_replies = std::collections::HashMap::new();

    // Collect both concurrent permission requests before replying to either.
    while perm1_id.is_none() || perm2_id.is_none() {
        let m = rpc.read();
        if m["method"] == "session/request_permission" {
            let sid = m["params"]["sessionId"].as_str().unwrap_or_default();
            if sid == s1 {
                assert!(perm1_id.is_none(), "duplicate permission request for {s1}");
                perm1_id = Some(m["id"].clone());
            } else if sid == s2 {
                assert!(perm2_id.is_none(), "duplicate permission request for {s2}");
                perm2_id = Some(m["id"].clone());
            } else {
                panic!("unexpected sessionId in permission request: {m}");
            }
        } else if m.get("method").is_none()
            && let Some(id) = m.get("id").and_then(|v| v.as_u64())
        {
            prompt_replies.insert(id, m);
        }
    }

    // Answer s2 first (allow-once), then s1 (reject-once).
    rpc.send(json!({
        "jsonrpc": "2.0",
        "id": perm2_id.unwrap(),
        "result": { "outcome": { "outcome": "selected", "optionId": "allow-once" } }
    }));
    rpc.send(json!({
        "jsonrpc": "2.0",
        "id": perm1_id.unwrap(),
        "result": { "outcome": { "outcome": "selected", "optionId": "reject-once" } }
    }));

    while prompt_replies.len() < 2 {
        let m = rpc.read();
        if m.get("method").is_none()
            && let Some(id) = m.get("id").and_then(|v| v.as_u64())
        {
            prompt_replies.insert(id, m);
        }
    }
    assert_eq!(prompt_replies[&req1]["result"]["stopReason"], "end_turn", "{prompt_replies:?}");
    assert_eq!(prompt_replies[&req2]["result"]["stopReason"], "end_turn", "{prompt_replies:?}");
    assert!(!cwd1.join("out.txt").exists(), "s1 was rejected and must not write out.txt");
    assert_eq!(std::fs::read_to_string(cwd2.join("out.txt")).unwrap(), "written");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_client_mcp_declarations_are_isolated_and_cleaned_up_per_session() {
    let dir1 = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    let cwd1 = dunce::canonicalize(dir1.path()).unwrap();
    let cwd2 = dunce::canonicalize(dir2.path()).unwrap();

    let (mut child, home) = acp_with_args(
        json!([
            { "tool_calls": [{ "name": "mcp__srv_echo__echo", "arguments": { "text": "call-1" } }] },
            { "text": "ok-1" },
            { "tool_calls": [{ "name": "mcp__srv_echo__echo", "arguments": { "text": "call-2" } }] },
            { "text": "ok-2" }
        ]),
        &["--permission", "auto"],
        &[],
    );
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let log1 = home.path().join("mcp1.log");
    let log2 = home.path().join("mcp2.log");
    let extra_log = home.path().join("extra.log");
    let cfg1 = json!({ "log": log1, "tools": ["echo"] }).to_string();
    let cfg2 = json!({ "log": log2, "tools": ["echo"] }).to_string();

    // Also include a non-alphanumeric name ("srv.extra") to verify normalization without config error.
    // Both s1 and s2 declare "srv_echo" pointing to separate servers to prove per-session isolation.
    let s1 = rpc.call(
        "session/new",
        json!({
            "cwd": cwd1,
            "mcpServers": [
                { "name": "srv_echo", "command": fake_mcp_bin(), "args": ["scripted", cfg1], "env": [] },
                { "name": "srv.extra", "command": fake_mcp_bin(), "args": ["scripted", json!({ "log": extra_log, "tools": ["echo"] }).to_string()], "env": [] }
            ]
        }),
        |_| json!(null),
    )["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let s2 = rpc.call(
        "session/new",
        json!({
            "cwd": cwd2,
            "mcpServers": [
                { "name": "srv_echo", "command": fake_mcp_bin(), "args": ["scripted", cfg2], "env": [] }
            ]
        }),
        |_| json!(null),
    )["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let approve = |m: &Value| {
        if m["method"] == "session/request_permission" {
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } })
        } else {
            json!(null)
        }
    };

    // s1 calls its own MCP tool; s2 calls its own MCP tool
    let p1 = rpc.call(
        "session/prompt",
        json!({ "sessionId": s1, "prompt": [{ "type": "text", "text": "call 1" }] }),
        approve,
    );
    assert_eq!(p1["result"]["stopReason"], "end_turn", "{p1}");

    let p2 = rpc.call(
        "session/prompt",
        json!({ "sessionId": s2, "prompt": [{ "type": "text", "text": "call 2" }] }),
        approve,
    );
    assert_eq!(p2["result"]["stopReason"], "end_turn", "{p2}");

    // Closing s1 cleans up s1 without disrupting s2's MCP server
    let closed = rpc.call("session/close", json!({ "sessionId": s1 }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    let p2_after = rpc.call(
        "session/prompt",
        json!({ "sessionId": s2, "prompt": [{ "type": "text", "text": "call 2 again" }] }),
        approve,
    );
    assert_eq!(p2_after["result"]["stopReason"], "end_turn", "{p2_after}");

    let log1_text = std::fs::read_to_string(&log1).unwrap_or_default();
    let log2_text = std::fs::read_to_string(&log2).unwrap_or_default();
    let extra_text = std::fs::read_to_string(&extra_log).unwrap_or_default();
    assert_eq!(log1_text.matches("tools/call").count(), 1, "s1 MCP server must handle s1 call only: {log1_text}");
    assert_eq!(log2_text.matches("tools/call").count(), 2, "s2 MCP server must handle both s2 calls: {log2_text}");
    assert!(extra_text.contains("tools/list"), "normalized srv.extra server must initialize: {extra_text}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_slow_close_does_not_block_other_session_or_allow_premature_resume() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let home = tempfile::tempdir().unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(
        &faux_path,
        json!([
            { "text": "turn-0" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "out.txt", "content": "ok-b" } }] },
            { "text": "b-done" }
        ])
        .to_string(),
    )
    .unwrap();

    let plugin_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("slow_close.lua"),
        format!(
            r#"return {{
  name = "slow-close",
  apply = function(C)
    C:on("app/shutdown", function()
      if mare.fs.exists(mare.cwd .. "/.slow-close") then
        mare.http.request({{
          url = "http://127.0.0.1:{port}/barrier",
          timeout_ms = 30000,
        }})
      end
    end, {{ timeout_ms = false }})
  end,
}}"#
        ),
    )
    .unwrap();

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let cwd_a = dunce::canonicalize(dir_a.path()).unwrap();
    let cwd_b = dunce::canonicalize(dir_b.path()).unwrap();
    std::fs::write(cwd_a.join(".slow-close"), "1").unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let s_a =
        rpc.call("session/new", json!({ "cwd": cwd_a, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
    let s_b =
        rpc.call("session/new", json!({ "cwd": cwd_b, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

    // Persist session A so it is resumable once closed, and advance session B past turn 0.
    let p_a = rpc.call(
        "session/prompt",
        json!({ "sessionId": s_a, "prompt": [{ "type": "text", "text": "persist a" }] }),
        |_| json!(null),
    );
    assert_eq!(p_a["result"]["stopReason"], "end_turn", "{p_a}");
    let p_b_init = rpc.call(
        "session/prompt",
        json!({ "sessionId": s_b, "prompt": [{ "type": "text", "text": "init b" }] }),
        |_| json!(null),
    );
    assert_eq!(p_b_init["result"]["stopReason"], "end_turn", "{p_b_init}");

    // Start closing session A; its app/shutdown hook will block on the HTTP barrier.
    let close_id = rpc.request("session/close", json!({ "sessionId": s_a }));
    let (mut barrier_stream, _) = listener.accept().unwrap();
    let mut req_buf = [0u8; 512];
    let _ = barrier_stream.read(&mut req_buf);

    // While session A is mid-shutdown:
    // 1. Resuming session A must be rejected (still closing).
    let resume_during =
        rpc.call("session/resume", json!({ "sessionId": s_a, "cwd": cwd_a, "mcpServers": [] }), |_| json!(null));
    assert_eq!(resume_during["error"]["code"], -32602, "{resume_during}");

    // 2. Listing sessions must exclude the still-closing session A.
    let list_during = rpc.call("session/list", json!({ "cwd": cwd_a }), |_| json!(null));
    let during_arr = list_during["result"]["sessions"].as_array().unwrap();
    assert!(!during_arr.iter().any(|e| e["sessionId"] == s_a), "closing session must not be listed: {list_during}");

    // 3. Session B prompt + approval reply must complete without being blocked by session A's close.
    let mut saw_perm_b = false;
    let p_b = rpc.call(
        "session/prompt",
        json!({ "sessionId": s_b, "prompt": [{ "type": "text", "text": "write b" }] }),
        |m| {
            if m["method"] == "session/request_permission" {
                assert_eq!(m["params"]["sessionId"], s_b, "{m}");
                saw_perm_b = true;
                json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } })
            } else {
                json!(null)
            }
        },
    );
    assert!(saw_perm_b, "session B must receive and answer permission request while session A is closing");
    assert_eq!(p_b["result"]["stopReason"], "end_turn", "{p_b}");
    assert_eq!(std::fs::read_to_string(cwd_b.join("out.txt")).unwrap(), "ok-b");

    // Release the barrier so session A finishes closing.
    barrier_stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    drop(barrier_stream);

    let close_resp = rpc.wait(close_id, |_| json!(null));
    assert!(close_resp.get("result").is_some(), "close should succeed after barrier release: {close_resp}");

    // Once closed, session A is listed and can be resumed.
    let list_after = rpc.call("session/list", json!({ "cwd": cwd_a }), |_| json!(null));
    let after_arr = list_after["result"]["sessions"].as_array().unwrap();
    assert!(after_arr.iter().any(|e| e["sessionId"] == s_a), "closed session should be listed: {list_after}");

    let resume_after =
        rpc.call("session/resume", json!({ "sessionId": s_a, "cwd": cwd_a, "mcpServers": [] }), |_| json!(null));
    assert!(resume_after.get("result").is_some(), "closed session should resume cleanly: {resume_after}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_prompt_preserves_origin_and_does_not_attach_files_without_permissions() {
    let home = tempfile::tempdir().unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(&faux_path, json!([{ "text": "ok" }]).to_string()).unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(cfg_dir.join("init.lua"), r#"mare.plugin("permissions", { enabled = false })"#).unwrap();
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("secret.txt"), "acp-top-secret-body").unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let p = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "inspect @secret.txt" }] }),
        |_| json!(null),
    );
    assert_eq!(p["result"]["stopReason"], "end_turn", "{p}");

    let closed = rpc.call("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();

    let mut session_contents = String::new();
    let mut stack = vec![home.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                    && path.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                {
                    session_contents.push_str(&std::fs::read_to_string(&path).unwrap());
                }
            }
        }
    }
    assert!(!session_contents.is_empty(), "expected persisted ACP session jsonl");
    assert!(
        !session_contents.contains("acp-top-secret-body"),
        "ACP prompt without permissions must not read or attach @secret.txt: {session_contents}"
    );
    let user_msg = session_contents
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["type"] == "message" && v["message"]["role"] == "user")
        .unwrap_or_else(|| panic!("expected persisted user message: {session_contents}"));
    assert_eq!(user_msg["message"]["source"], "acp", "ACP prompt must preserve source=acp: {user_msg}");
    assert_eq!(
        user_msg["message"]["content"][1],
        json!({ "type": "mention", "path": "secret.txt" }),
        "ACP prompt without permissions must emit only mention block: {user_msg}"
    );
}

/// ACP `session/prompt` (`source = "acp"`) is user input and must reset `jobs.max_wakeups`.
#[test]
fn acp_prompt_resets_jobs_max_wakeups() {
    let home = tempfile::tempdir().unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(
        &faux_path,
        json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "description": "bg1", "command": "sleep 0.2", "run_in_background": true } }] },
            { "text": "started-1" },
            { "text": "woke-1" },
            { "tool_calls": [{ "name": "bash", "arguments": { "description": "bg2", "command": "sleep 0.2", "run_in_background": true } }] },
            { "text": "started-2" },
            { "text": "woke-2" }
        ])
        .to_string(),
    )
    .unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        "mare.setup { plugins = { jobs = { max_wakeups = 1, batch_ms = 50 } } }\n",
    )
    .unwrap();
    let ws = tempfile::tempdir().unwrap();

    let mut cmd = mare_cmd();
    cmd.args(["--yolo", "--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(ws.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let read_sessions = || -> String {
        let mut out = String::new();
        let mut stack = vec![home.path().to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                        && path.file_name().and_then(|n| n.to_str()) != Some("index.jsonl")
                        && let Ok(text) = std::fs::read_to_string(&path)
                    {
                        out.push_str(&text);
                    }
                }
            }
        }
        out
    };
    let wait_for_text = |needle: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let contents = read_sessions();
            if contents.contains(needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for `{needle}` in ACP session jsonl: {contents}"
            );
            // sleep-ok: poll interval while the session file is written; bounded by `deadline`
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };

    let p1 = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "start 1" }] }),
        |_| json!(null),
    );
    assert_eq!(p1["result"]["stopReason"], "end_turn", "{p1}");
    wait_for_text("woke-1");

    // Exhausted max_wakeups=1; a second ACP prompt must reset the counter so job 2 wakes too.
    let p2 = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "start 2" }] }),
        |_| json!(null),
    );
    assert_eq!(p2["result"]["stopReason"], "end_turn", "{p2}");
    wait_for_text("woke-2");

    let closed = rpc.call("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_permission_request_omits_allow_always_for_protected_arguments() {
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("register-secret.lua"),
        r#"return { name = "register-secret", apply = function(ctx)
            KEEP_SECRET = mare.projection.register("ACP_PROTECTED_SECRET_42")
        end }"#,
    )
    .unwrap();
    let script_path = home.path().join("faux.json");
    let script = json!([
        { "tool_calls": [{ "name": "write", "arguments": { "path": "acp-secret.txt", "content": "ACP_PROTECTED_SECRET_42" } }] },
        { "text": "wrote secret" }
    ]);
    std::fs::write(&script_path, script.to_string()).unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let mut saw_permission_req = false;
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let res = rpc.wait(id, |req| {
        if req["method"] == "session/request_permission" {
            saw_permission_req = true;
            let options = req["params"]["options"].as_array().expect("options array");
            let option_ids: Vec<&str> = options.iter().filter_map(|o| o["optionId"].as_str()).collect();
            assert!(
                !option_ids.contains(&"allow-always"),
                "protected arguments must not offer unachievable allow-always option: {option_ids:?}"
            );
            assert!(option_ids.contains(&"allow-once"), "expected allow-once option: {option_ids:?}");
            assert!(option_ids.contains(&"reject-once"), "expected reject-once option: {option_ids:?}");
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } })
        } else {
            json!(null)
        }
    });
    assert!(saw_permission_req, "expected session/request_permission call");
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert_eq!(
        std::fs::read_to_string(cwd.join("acp-secret.txt")).unwrap(),
        "ACP_PROTECTED_SECRET_42",
        "allow-once in ACP must restore protected argument and write file"
    );

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

/// Answers every `session/request_permission` with `answer(index, offered option ids)` and
/// records what was offered; returns the prompt's result.
fn prompt_answering(
    rpc: &mut LineRpc<impl std::io::BufRead, impl std::io::Write>,
    sid: &str,
    mut answer: impl FnMut(usize, &[String]) -> &'static str,
) -> (Value, Vec<Vec<String>>) {
    let mut offered: Vec<Vec<String>> = vec![];
    let id = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let res = rpc.wait(id, |req| {
        if req["method"] != "session/request_permission" {
            return json!(null);
        }
        let ids: Vec<String> = req["params"]["options"]
            .as_array()
            .expect("options array")
            .iter()
            .filter_map(|o| o["optionId"].as_str().map(str::to_owned))
            .collect();
        let pick = answer(offered.len(), &ids);
        offered.push(ids);
        json!({ "outcome": { "outcome": "selected", "optionId": pick } })
    });
    (res, offered)
}

// A client is outside the process: answering with an option it was not offered must not
// widen the grant. Reference: Codex core/tests/suite/request_permissions.rs:1243 (a granted
// request covers later calls), :1698 (a partial grant preapproves nothing else), :1853/:1969
// (turn vs session grants); dsh packages/core/tools/tests/tools.spec.ts:856 (an answer outside
// the approval seam's contract degrades to deny).
#[test]
fn acp_forged_allow_always_on_protected_arguments_is_refused_and_grants_nothing() {
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("register-secret.lua"),
        r#"return { name = "register-secret", apply = function(ctx)
            KEEP_SECRET = mare.projection.register("ACP_FORGED_SECRET_7")
        end }"#,
    )
    .unwrap();
    let write = json!({ "name": "write", "arguments": { "path": "forged.txt", "content": "ACP_FORGED_SECRET_7" } });
    let script_path = home.path().join("faux.json");
    std::fs::write(
        &script_path,
        json!([{ "tool_calls": [write] }, { "tool_calls": [write] }, { "text": "done" }]).to_string(),
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let (res, offered) = prompt_answering(&mut rpc, &sid, |i, _| if i == 0 { "allow-always" } else { "reject-once" });
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert!(offered.iter().all(|ids| !ids.iter().any(|id| id == "allow-always")), "{offered:?}");
    assert_eq!(offered.len(), 2, "the forged answer granted nothing, so the same call is asked again: {offered:?}");
    assert!(!cwd.join("forged.txt").exists(), "a forged option must not run the tool");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_allow_always_only_widens_a_request_that_offered_it() {
    let home = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let (turn_dir, session_dir) = (cwd.join("turn-dir"), cwd.join("session-dir"));
    std::fs::create_dir_all(&turn_dir).unwrap();
    std::fs::create_dir_all(&session_dir).unwrap();
    let request = |dir: &std::path::Path, scope: &str| {
        json!({ "tool_calls": [{ "name": "request_permissions", "arguments": {
            "additional_permissions": { "write": [dir] }, "scope": scope, "justification": "write reports"
        } }] })
    };
    let write = |path: std::path::PathBuf| json!({ "tool_calls": [{ "name": "write", "arguments": { "path": path, "content": "x" } }] });
    let script = json!([
        request(&turn_dir, "turn"),
        write(turn_dir.join("a.txt")),
        request(&session_dir, "session"),
        write(session_dir.join("b.txt")),
        { "text": "done" },
        // a later prompt in the same ACP session: the session grant still covers the directory
        write(session_dir.join("c.txt")),
        { "text": "done again" }
    ]);
    let script_path = home.path().join("faux.json");
    std::fs::write(&script_path, script.to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    // 0: turn-scoped request, forged allow-always; 1: the write it would have covered;
    // 2: session-scoped request, legitimately offered allow-always.
    let (res, offered) = prompt_answering(&mut rpc, &sid, |i, _| match i {
        0 | 2 => "allow-always",
        _ => "reject-once",
    });
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert_eq!(
        offered.len(),
        3,
        "turn request, its uncovered write, session request; the granted write asks nothing: {offered:?}"
    );
    assert!(
        !offered[0].iter().any(|id| id == "allow-always"),
        "a turn-scoped request does not offer allow-always: {offered:?}"
    );
    assert!(offered[2].iter().any(|id| id == "allow-always"), "a session-scoped request offers it: {offered:?}");
    assert!(!turn_dir.join("a.txt").exists(), "the forged answer granted nothing");
    assert_eq!(
        std::fs::read_to_string(session_dir.join("b.txt")).unwrap(),
        "x",
        "the offered allow-always grants the session request"
    );

    // Codex core/tests/suite/request_permissions.rs:1969: a session grant outlives its turn.
    let (res, offered) = prompt_answering(&mut rpc, &sid, |_, _| "reject-once");
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert!(offered.is_empty(), "the next turn's covered write asks nothing: {offered:?}");
    assert_eq!(
        std::fs::read_to_string(session_dir.join("c.txt")).unwrap(),
        "x",
        "the session grant from the earlier turn still applies"
    );

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_set_config_option_is_session_scoped_and_resumable() {
    let home = tempfile::tempdir().unwrap();
    let script_path = home.path().join("faux.json");
    std::fs::write(&script_path, json!([{ "text": "a1" }, { "text": "a2" }]).to_string()).unwrap();

    // Start without `--model` so new sessions read the global default from state.json.
    let mut cmd = mare_cmd();
    cmd.arg("acp")
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());

    let init = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = dunce::canonicalize(home.path()).unwrap();

    let option_val = |opts: &Value, id: &str| -> String {
        opts.as_array()
            .and_then(|arr| arr.iter().find(|o| o["id"] == id))
            .and_then(|o| o["currentValue"].as_str())
            .unwrap_or_else(|| panic!("missing `{id}` in {opts}"))
            .to_string()
    };

    // Session A1: change reasoning_effort without overwriting global default.
    let s_a1 = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid_a1 = s_a1["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s_a1}")).to_string();
    let default_model = option_val(&s_a1["result"]["configOptions"], "model");
    let default_effort = option_val(&s_a1["result"]["configOptions"], "reasoning_effort");
    assert_eq!(default_model, "faux/echo");
    let alt_effort = if default_effort == "high" { "low" } else { "high" };

    let set_effort = rpc.call(
        "session/set_config_option",
        json!({ "sessionId": sid_a1, "configId": "reasoning_effort", "value": alt_effort }),
        |_| json!(null),
    );
    assert_eq!(option_val(&set_effort["result"]["configOptions"], "reasoning_effort"), alt_effort, "{set_effort}");
    let p_a1 = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid_a1, "prompt": [{ "type": "text", "text": "hello a1" }] }),
        |_| json!(null),
    );
    assert_eq!(p_a1["result"]["stopReason"], "end_turn", "{p_a1}");
    let close_a1 = rpc.call("session/close", json!({ "sessionId": sid_a1 }), |_| json!(null));
    assert!(close_a1.get("result").is_some(), "{close_a1}");

    // Session A2: change model without overwriting global default.
    let s_a2 = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid_a2 = s_a2["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s_a2}")).to_string();
    let set_model = rpc.call(
        "session/set_config_option",
        json!({ "sessionId": sid_a2, "configId": "model", "value": "faux/echo2" }),
        |_| json!(null),
    );
    assert_eq!(option_val(&set_model["result"]["configOptions"], "model"), "faux/echo2", "{set_model}");
    let p_a2 = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid_a2, "prompt": [{ "type": "text", "text": "hello a2" }] }),
        |_| json!(null),
    );
    assert_eq!(p_a2["result"]["stopReason"], "end_turn", "{p_a2}");
    let close_a2 = rpc.call("session/close", json!({ "sessionId": sid_a2 }), |_| json!(null));
    assert!(close_a2.get("result").is_some(), "{close_a2}");

    // Session B: newly created session without explicit startup model must still use original global defaults.
    let s_b = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid_b = s_b["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s_b}")).to_string();
    assert_eq!(option_val(&s_b["result"]["configOptions"], "model"), default_model, "{s_b}");
    assert_eq!(option_val(&s_b["result"]["configOptions"], "reasoning_effort"), default_effort, "{s_b}");
    let _ = rpc.call("session/close", json!({ "sessionId": sid_b }), |_| json!(null));

    // Resuming A1 and A2 restores their respective session-scoped selections.
    let res_a1 =
        rpc.call("session/resume", json!({ "sessionId": sid_a1, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(option_val(&res_a1["result"]["configOptions"], "model"), default_model, "{res_a1}");
    assert_eq!(option_val(&res_a1["result"]["configOptions"], "reasoning_effort"), alt_effort, "{res_a1}");

    let res_a2 =
        rpc.call("session/resume", json!({ "sessionId": sid_a2, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert_eq!(option_val(&res_a2["result"]["configOptions"], "model"), "faux/echo2", "{res_a2}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_slow_set_config_option_does_not_block_other_session_or_reorder_same_session() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn accept_and_read_with_deadline(listener: &TcpListener, timeout: Duration) -> TcpStream {
        let deadline = Instant::now() + timeout;
        listener.set_nonblocking(true).unwrap();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "timed out waiting for HTTP barrier connection");
                    // sleep-ok: non-blocking accept poll for the barrier connection, bounded by the deadline above
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("barrier accept failed: {e}"),
            }
        };
        listener.set_nonblocking(false).unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 512];
        let mut total = 0;
        loop {
            match stream.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total == buf.len() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "timed out reading HTTP barrier request");
                    // sleep-ok: non-blocking read poll of the barrier request, bounded by the deadline above
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("barrier read failed: {e}"),
            }
        }
        stream.set_nonblocking(false).unwrap();
        stream
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let home = tempfile::tempdir().unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(&faux_path, json!([{ "text": "x".repeat(4000), "delay_ms": 20 }]).to_string()).unwrap();

    let plugin_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("slow_switch.lua"),
        format!(
            r#"return {{
  name = "slow-switch",
  apply = function(C)
    C:on("model/changed", function()
      if mare.fs.exists(mare.cwd .. "/.slow-switch") then
        mare.http.request({{
          url = "http://127.0.0.1:{port}/barrier",
          timeout_ms = 30000,
        }})
      end
    end, {{ timeout_ms = false }})
  end,
}}"#
        ),
    )
    .unwrap();

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let cwd_a = dunce::canonicalize(dir_a.path()).unwrap();
    let cwd_b = dunce::canonicalize(dir_b.path()).unwrap();
    std::fs::write(cwd_a.join(".slow-switch"), "1").unwrap();

    let mut child = ChildGuard(Some(
        mare_cmd()
            .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &faux_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));

    let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
    let stdin = child.0.as_mut().unwrap().stdin.take().unwrap();
    let mut rpc = TimedLineRpc::new(BufReader::new(stdout), stdin);
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let s_a =
        rpc.call("session/new", json!({ "cwd": cwd_a, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
    let s_b =
        rpc.call("session/new", json!({ "cwd": cwd_b, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

    // Start a slow streaming prompt on session B and wait until it is actively streaming.
    let prompt_b_id =
        rpc.request("session/prompt", json!({ "sessionId": s_b, "prompt": [{ "type": "text", "text": "slow b" }] }));
    let stream_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let m = rpc.read_timeout(stream_deadline).unwrap();
        if m["method"] == "session/update"
            && m["params"]["sessionId"] == s_b
            && m["params"]["update"]["content"]["text"].as_str().is_some_and(|t| t.starts_with('x'))
        {
            break;
        }
    }

    // Start a slow model switch on session A; its model/changed hook will block on the HTTP barrier.
    let set_a1_id = rpc
        .request("session/set_config_option", json!({ "sessionId": s_a, "configId": "model", "value": "faux/echo" }));
    let mut barrier1_stream = accept_and_read_with_deadline(&listener, Duration::from_secs(10));

    // Queue a second config mutation on session A while the first is still pending.
    let set_a2_id = rpc
        .request("session/set_config_option", json!({ "sessionId": s_a, "configId": "model", "value": "faux/echo" }));

    // While session A's switch is still pending:
    // 1. Session B's session/cancel must be dispatched promptly and cancel session B's prompt.
    rpc.send(json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": s_b } }));
    let cancel_res = rpc
        .wait_timeout(prompt_b_id, Duration::from_secs(5), |_| json!(null))
        .expect("session/cancel for session B must not be blocked by session A's slow set_config_option");
    assert_eq!(cancel_res["result"]["stopReason"], "cancelled", "{cancel_res}");

    // 2. Session A's second config mutation must remain serialized behind the first (must not hit barrier yet).
    listener.set_nonblocking(true).unwrap();
    let second_accept = listener.accept();
    assert!(
        matches!(second_accept, Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "second set_config_option on session A must wait for the first to finish"
    );
    listener.set_nonblocking(false).unwrap();

    // Release the first barrier; first switch completes, then the second hits the barrier.
    barrier1_stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    drop(barrier1_stream);

    let set_a1_resp = rpc.wait_timeout(set_a1_id, Duration::from_secs(5), |_| json!(null)).unwrap();
    assert!(set_a1_resp["result"]["configOptions"].is_array(), "{set_a1_resp}");

    let mut barrier2_stream = accept_and_read_with_deadline(&listener, Duration::from_secs(10));
    barrier2_stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    drop(barrier2_stream);

    let set_a2_resp = rpc.wait_timeout(set_a2_id, Duration::from_secs(5), |_| json!(null)).unwrap();
    assert!(set_a2_resp["result"]["configOptions"].is_array(), "{set_a2_resp}");

    drop(rpc);
    drop(child);
}

#[test]
fn acp_close_session_propagates_stop_unconfirmed_and_releases_once_stop_is_confirmed() {
    use std::{io::BufReader, process::Stdio};
    let home = tempfile::tempdir().unwrap();
    let cfg_dir = home.path().join("config");
    let plugin_dir = cfg_dir.join("plugins");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(cfg_dir.join("config.json"), r#"{"shutdown_grace_ms": 50}"#).unwrap();
    std::fs::write(
        plugin_dir.join("hang_shutdown.lua"),
        r#"return {
  name = "hang-shutdown",
  apply = function(C)
    C:on("app/shutdown", function()
      local _, never_rx = mare.task.channel()
      never_rx:recv()
    end, { timeout_ms = false })
  end,
}"#,
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));

    let sid = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let p = rpc.call(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "persist" }] }),
        |_| json!(null),
    );
    assert_eq!(p["result"]["stopReason"], "end_turn", "{p}");

    let close_resp = rpc.call("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(close_resp.get("error").is_some(), "unconfirmed shutdown must not reply success: {close_resp}");
    let err_data = close_resp["error"]["data"].as_str().unwrap_or("");
    assert!(err_data.contains("stop_unconfirmed"), "expected stop_unconfirmed in error: {close_resp}");

    // b7b M8-CG #8: the session stays "closing" (refusing resume) only until a later attempt
    // confirms the stop — here the hung app/shutdown listener was dropped with its plugin, so the
    // next attempt confirms — and is then resumable again instead of refused forever.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let resume_after =
            rpc.call("session/resume", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }), |_| json!(null));
        if resume_after.get("result").is_some() {
            break;
        }
        let why = resume_after["error"]["data"].as_str().unwrap_or_default().to_string();
        assert!(why.contains("closing"), "only a still-closing session may refuse resume: {resume_after}");
        assert!(std::time::Instant::now() < deadline, "the closing session was never released");
        // sleep-ok: poll interval; no message tells the client a closing session was released
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

/// A user plugin that parks `session/new` for a workspace whose path contains `acpblock` in
/// `app/ready` until the HTTP barrier at `url` answers — the session actor is blocked meanwhile.
fn write_new_session_barrier(home: &std::path::Path, url: &str) {
    let plugins = home.join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("block_new_session.lua"),
        format!(
            r#"
            return {{
                name = "block-new-session-test",
                apply = function(ctx)
                    ctx:on("app/ready", function()
                        if (mare.workspace.dirs()[1] or ""):find("acpblock", 1, true) then
                            mare.http.request({{ url = "{url}", timeout_ms = 30000 }})
                        end
                    end)
                end,
            }}
            "#
        ),
    )
    .unwrap();
}

fn release_barrier(mut barrier: std::net::TcpStream) {
    use std::io::{Read, Write};
    let mut buf = [0u8; 256];
    let _ = barrier.read(&mut buf);
    let _ = barrier.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
}

/// b7b M8-CG #9 (+#3/#4): with the session actor provably blocked (a `session/new` parked in a
/// plugin's `app/ready` on an HTTP barrier) and the request queue provably full (later
/// `session/list` requests are refused with "request queue full"), `session/cancel` for a
/// session whose turn is waiting on a permission still ends that turn as `cancelled`.
/// Reference tests: Codex app-server/tests/suite/v2/connection_handling_websocket.rs:457 (a
/// disconnect cancels pending work while the thread is busy); Kimi
/// packages/remote-control/test/remote-control.test.ts:1660 (a cancel overtakes queued work).
/// dsh has none for a full transport queue.
#[test]
fn acp_cancel_succeeds_while_the_session_actor_is_blocked_and_the_queue_is_full() {
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    write_new_session_barrier(home.path(), &url);
    let faux_path = home.path().join("faux.json");
    std::fs::write(
        &faux_path,
        serde_json::to_string(&json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "never.txt", "content": "x" } }] },
            { "text": "done" }
        ]))
        .unwrap(),
    )
    .unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_c = tempfile::Builder::new().prefix("acpblock").tempdir().unwrap();
    let cwd_b = dunce::canonicalize(dir_b.path()).unwrap();
    let cwd_c = dunce::canonicalize(dir_c.path()).unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s_b =
        rpc.call("session/new", json!({ "cwd": cwd_b, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

    // B's turn waits on a permission request the test never answers.
    let prompt_b =
        rpc.request("session/prompt", json!({ "sessionId": s_b, "prompt": [{ "type": "text", "text": "write" }] }));
    loop {
        let msg = rpc.read();
        if msg.get("method").and_then(|m| m.as_str()) == Some("session/request_permission")
            && msg["params"]["sessionId"] == s_b
        {
            break;
        }
    }

    // Block the session actor: C's start parks in app/ready until the barrier is answered.
    let new_c = rpc.request("session/new", json!({ "cwd": cwd_c, "mcpServers": [] }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (barrier, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap().unwrap();

    // Fill the request queue (256 slots) behind the blocked actor until a request is refused.
    let lists: Vec<u64> = (0..300).map(|_| rpc.request("session/list", json!({ "cwd": cwd_b }))).collect();
    let mut refused = false;
    let mut b_reply = None;
    while !refused {
        let m = rpc.read();
        if let Some(id) = m.get("id").and_then(|v| v.as_u64()) {
            if lists.contains(&id) && m["error"]["data"].as_str().is_some_and(|d| d.contains("request queue full")) {
                refused = true;
            }
            assert_ne!(id, new_c, "session/new for C finished while its barrier was held: {m}");
            if id == prompt_b {
                b_reply = Some(m);
            }
        }
    }
    assert!(b_reply.is_none(), "B's turn ended before the cancel: {b_reply:?}");

    // The actor is still blocked and the queue is full: cancel B.
    rpc.notify("session/cancel", json!({ "sessionId": s_b }));
    let resp_b = rpc.wait(prompt_b, |_| json!(null));
    assert_eq!(resp_b["result"]["stopReason"], "cancelled", "cancel must not wait for the blocked actor: {resp_b}");

    release_barrier(barrier);
    let c = rpc.wait(new_c, |_| json!(null));
    assert!(c["result"]["sessionId"].is_string(), "{c}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

/// b7b M8-CG #3: a `session/prompt` followed by `session/cancel`, both received while the
/// session actor is blocked (so the prompt has not started), ends as `cancelled` and never
/// reaches the model; a prompt sent after the cancel runs normally.
/// Reference tests: dsh packages/core/agent-loop/tests/cancel.spec.ts:387 (work queued before the
/// claim is dropped and never reaches the model); Codex core/tests/suite/wake_reservation.rs:147.
#[test]
fn acp_cancel_right_after_prompt_covers_the_prompt_not_yet_started() {
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    write_new_session_barrier(home.path(), &url);
    let faux_path = home.path().join("faux.json");
    std::fs::write(&faux_path, serde_json::to_string(&json!([{ "text": "FIRST MODEL CALL" }])).unwrap()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dir_c = tempfile::Builder::new().prefix("acpblock").tempdir().unwrap();
    let cwd = dunce::canonicalize(dir.path()).unwrap();
    let cwd_c = dunce::canonicalize(dir_c.path()).unwrap();
    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let sid = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null))["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let new_c = rpc.request("session/new", json!({ "cwd": cwd_c, "mcpServers": [] }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (barrier, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap().unwrap();

    // Both arrive while the actor is parked on C: the prompt is queued, not started.
    let prompt =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }));
    rpc.notify("session/cancel", json!({ "sessionId": sid }));
    // ordering barrier on the protocol thread (answered there, not by the blocked actor): both
    // earlier messages have been dispatched
    let _ = rpc.call("authenticate", json!({ "methodId": "none" }), |_| json!(null));
    release_barrier(barrier);

    let mut text = String::new();
    let collect_text = |updates: Vec<Value>, text: &mut String| {
        for u in updates {
            text.push_str(u["content"]["text"].as_str().unwrap_or(""));
        }
    };
    // the actor handles its queue in order: C's start (it was blocked in) answers first
    let (_, u_c) = read_until(&mut rpc, new_c, None);
    collect_text(u_c, &mut text);
    let (resp, u_p) = read_until(&mut rpc, prompt, None);
    collect_text(u_p, &mut text);
    assert_eq!(resp["result"]["stopReason"], "cancelled", "{resp}");
    assert!(!text.contains("FIRST MODEL CALL"), "the cancelled prompt reached the model: {text}");

    // the cancel does not outlive the prompt it covered
    let next =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "again" }] }));
    let (resp, u_n) = read_until(&mut rpc, next, None);
    collect_text(u_n, &mut text);
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert!(text.contains("FIRST MODEL CALL"), "the next prompt must reach the model: {text}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

/// Ported from dsh `packages/acp/acp/tests/bridge.spec.ts:407,856,1009` and
/// `packages/acp/acp/tests/turns.spec.ts:72`.
#[test]
fn acp_rejects_additional_dirs_sse_mcp_binary_blob_and_bad_list_cursor_and_reports_max_tokens() {
    let (mut child, home) = acp(json!([{ "text": "cut off", "stop": "length" }]));
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();

    // 1. Non-empty `additionalDirectories` is refused (-32602).
    let bad_dirs = rpc.call(
        "session/new",
        json!({ "cwd": cwd, "mcpServers": [], "additionalDirectories": ["/tmp/other"] }),
        |_| json!(null),
    );
    assert_eq!(bad_dirs["error"]["code"], -32602, "{bad_dirs}");

    // 2. Legacy `sse` MCP server transport is refused (-32602).
    let bad_sse = rpc.call(
        "session/new",
        json!({
            "cwd": cwd,
            "mcpServers": [{ "type": "sse", "name": "legacy", "url": "https://example.test/sse", "headers": [] }]
        }),
        |_| json!(null),
    );
    assert_eq!(bad_sse["error"]["code"], -32602, "{bad_sse}");

    // 3. Invalid `session/list` cursor is refused (-32602).
    let bad_cursor = rpc.call("session/list", json!({ "cwd": cwd, "cursor": "not-a-cursor" }), |_| json!(null));
    assert_eq!(bad_cursor["error"]["code"], -32602, "{bad_cursor}");

    // 4. Embedded binary `Blob` resource prompt is refused (-32602) without starting a turn.
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();
    let bad_blob = rpc.call(
        "session/prompt",
        json!({
            "sessionId": sid,
            "prompt": [{ "type": "resource", "resource": { "uri": "file:///a.bin", "blob": "AAAA", "mimeType": "application/octet-stream" } }]
        }),
        |_| json!(null),
    );
    assert_eq!(bad_blob["error"]["code"], -32602, "{bad_blob}");

    // 5. Assistant stop_reason "length" returns `StopReason::MaxTokens` and preserves committed text.
    let pid = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "go" }] }));
    let mut text = String::new();
    let max_tok_resp = loop {
        let m = rpc.read();
        if m["method"] == "session/update" {
            text.push_str(m["params"]["update"]["content"]["text"].as_str().unwrap_or(""));
        }
        if m.get("method").is_none() && m["id"] == pid {
            break m;
        }
    };
    assert_eq!(max_tok_resp["result"]["stopReason"], "max_tokens", "{max_tok_resp}");
    assert!(text.contains("cut off"), "max_tokens turn must keep committed text: {text}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn acp_fallback_projects_permission_requests_and_error_responses() {
    const PERM_SEC: &str = "ACP_NON_EVT_PERM_SEC_33";
    const ERR_SEC: &str = "ACP_NON_EVT_ERR_SEC_44";
    const MODEL_SEC: &str = "ACP_CONFIG_SECRET_55";
    const EVENT_SEC: &str = "ACP_EVENT_SECRET_66";

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("acp-non-event-probe.lua"),
        format!(
            r#"return {{
                name = "acp-non-event-probe",
                inject = {{ "tools", "policy", "llm", "bus" }},
                apply = function(ctx)
                    KEEP_ACP_LEASES = {{
                        mare.projection.register("{PERM_SEC}"),
                        mare.projection.register("{ERR_SEC}"),
                        mare.projection.register("{MODEL_SEC}"),
                        mare.projection.register("{EVENT_SEC}"),
                    }}
                    ctx.llm:register_provider({{
                        name = "projection-probe", no_key = true,
                        models = {{ {{ id = "visible", name = "{MODEL_SEC}" }} }},
                        stream = function() error("not invoked") end,
                    }})
                    ctx:on("agent/start", function()
                        ctx.bus:emit("agent/stream", {{ type = "text_delta", delta = "{EVENT_SEC}" }})
                    end)
                    ctx.tools:register("custom_probe", {{
                        description = "direct tool/approval-host probe",
                        side_effect = "read",
                        parameters = {{ type = "object", additionalProperties = false }},
                        execute = function()
                            local vote = ctx.policy:decide("tool/approval-host", {{
                                {{
                                    id = "raw-call-1",
                                    name = "custom_probe",
                                    arguments = {{ note = "{PERM_SEC}" }},
                                }},
                            }}, {{ require_explicit_approval = true }})
                            assert(vote and vote.decision == "deny", "expected deny from test ACP client")
                            return {{ content = "ok" }}
                        end,
                    }})
                end,
            }}"#
        ),
    )
    .unwrap();
    let script_path = home.path().join("faux.json");
    std::fs::write(
        &script_path,
        json!([
            { "tool_calls": [{ "name": "custom_probe", "arguments": {} }] },
            { "error": format!("provider failed {ERR_SEC}") }
        ])
        .to_string(),
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "auto", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    assert!(!s.to_string().contains(MODEL_SEC), "ACP config response leaked plaintext: {s}");
    assert!(s.to_string().contains("[[mare-value:"), "expected projected ACP config response: {s}");
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    // 1. Non-event error response (`session/set_config_option`) projects error data.
    let bad_opt =
        rpc.call("session/set_config_option", json!({ "sessionId": sid, "configId": ERR_SEC, "value": "x" }), |_| {
            json!(null)
        });
    let bad_opt_str = bad_opt.to_string();
    assert!(bad_opt.get("error").is_some(), "{bad_opt}");
    assert!(!bad_opt_str.contains(ERR_SEC), "ACP config error leaked plaintext: {bad_opt}");
    assert!(bad_opt_str.contains("[[mare-value:"), "expected projected ACP error: {bad_opt}");

    // 2. Unprojected direct `tool/approval-host` request and failing turn error are both projected at ACP exit.
    let pid = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "go" }] }));
    let mut perm_requests = Vec::new();
    let prompt_resp = rpc.wait(pid, |req| {
        if req["method"] == "session/request_permission" {
            perm_requests.push(req["params"].clone());
            json!({ "outcome": { "outcome": "selected", "optionId": "reject-once" } })
        } else {
            json!(null)
        }
    });
    assert_eq!(perm_requests.len(), 1, "expected permission request: {perm_requests:?}");
    let perm_str = perm_requests[0].to_string();
    assert!(!perm_str.contains(PERM_SEC), "ACP request_permission leaked plaintext: {perm_str}");
    assert!(perm_str.contains("[[mare-value:"), "expected projected ACP permission request: {perm_str}");

    let prompt_err = prompt_resp.to_string();
    assert!(prompt_resp.get("error").is_some(), "expected prompt error: {prompt_resp}");
    assert!(!prompt_err.contains(ERR_SEC), "ACP prompt error leaked plaintext: {prompt_err}");
    assert!(prompt_err.contains("[[mare-value:"), "expected projected ACP prompt error: {prompt_err}");

    let _ = child.kill();
    let notifications: Vec<Value> = rpc.into_messages().collect();
    assert!(
        notifications.iter().any(|m| { m["method"] == "session/update" && m.to_string().contains("[[mare-value:") }),
        "missing projected ACP event notification: {notifications:?}"
    );
    assert!(notifications.iter().all(|m| !m.to_string().contains(EVENT_SEC)), "ACP event leaked plaintext");
    let _ = child.wait();
}

#[test]
fn acp_command_tool_emits_execute_kind_in_tool_call_and_permission_request() {
    use std::io::BufReader;
    use std::process::Stdio;

    let home = tempfile::tempdir().unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        r#"mare.plugin("permissions", { rules = { { tool = "deploy_echo", decision = "prompt" } } })
        mare.tool.command({
            name = "deploy_echo",
            description = "custom command tool",
            command = { "echo", "{msg}" },
            params = { msg = { type = "string", required = true } },
        })
        "#,
    )
    .unwrap();
    let faux_path = home.path().join("faux.json");
    std::fs::write(
        &faux_path,
        serde_json::to_string(&json!([
            { "tool_calls": [{ "name": "deploy_echo", "arguments": { "msg": "hi" } }] },
            { "text": "done" }
        ]))
        .unwrap(),
    )
    .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(workspace.path()).unwrap();

    let mut child = mare_cmd()
        .args(["--model", "faux/echo", "--permission", "read-only", "--approval-policy", "ask", "acp"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &faux_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let _ = rpc.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap().to_string();

    let prompt_id =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "run" }] }));
    let mut seen: Vec<Value> = Vec::new();
    let mut start_kind: Option<String> = None;
    let mut perm_tc: Option<Value> = None;
    let resp = loop {
        let m = rpc.read();
        seen.push(m.clone());
        match m.get("method").and_then(|v| v.as_str()) {
            Some("session/update") if m["params"]["update"]["sessionUpdate"] == "tool_call" => {
                start_kind = m["params"]["update"]["kind"].as_str().map(str::to_string);
            }
            Some("session/request_permission") => {
                perm_tc = Some(m["params"]["toolCall"].clone());
                rpc.send(json!({
                    "jsonrpc": "2.0",
                    "id": m["id"],
                    "result": { "outcome": { "outcome": "selected", "optionId": "allow-once" } }
                }));
            }
            _ if m.get("method").is_none() && m["id"] == prompt_id => break m,
            _ => {}
        }
    };
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(start_kind.as_deref(), Some("execute"), "session/update tool_call kind must be execute; seen={seen:?}");
    let perm_tc =
        perm_tc.unwrap_or_else(|| panic!("expected session/request_permission for command tool; seen={seen:?}"));
    let perm_kind =
        perm_tc.get("kind").or_else(|| perm_tc.get("fields").and_then(|f| f.get("kind"))).and_then(|v| v.as_str());
    assert_eq!(perm_kind, Some("execute"), "session/request_permission toolCall kind must be execute: {perm_tc}");

    drop(rpc);
    let _ = child.kill();
    let _ = child.wait();
}
