//! Shared positive and negative tests for `item/completed` (`item.type == "tool_call"`) across
//! Rust validation, `schema.json`, Lua kernel payloads, headless `--json`, and `--rpc`.

use std::io::BufReader;
use std::process::Stdio;

use crate::common::*;
use serde_json::{Value, json};

pub(crate) fn assert_valid_tool_result_payload(catalog: &Value, item: &Value) {
    let payload = json!({
        "turn_id": "t-1",
        "item_id": item["id"],
        "status": item["status"],
        "item": item,
    });
    mare_protocol::events::validate_builtin("item/completed", &payload)
        .unwrap_or_else(|e| panic!("validate_builtin rejected {payload}: {e}"));
    let parsed: mare_protocol::events::ToolResult =
        serde_json::from_value(item.clone()).unwrap_or_else(|e| panic!("ToolResult::deserialize rejected {item}: {e}"));
    assert_eq!(parsed.call.id, parsed.message.tool_call_id, "{item}");
    assert!(!parsed.call.id.is_empty(), "{item}");
    assert!(!parsed.call.name.is_empty(), "{item}");

    let envelope = json!({ "type": "item/completed", "data": payload });
    for pointer in ["#/notifications/event", "#/headless/line", "#/headless/builtinEvent"] {
        mare_protocol::validate_schema_at(catalog, pointer, &envelope)
            .unwrap_or_else(|e| panic!("schema {pointer} rejected {envelope}: {e}"));
    }
}

#[test]
fn headless_json_tool_result_satisfies_typed_schema_and_id_correspondence() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "alpha").unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "missing.txt" } }] },
            { "text": "done" }
        ])
        .to_string(),
    )
    .unwrap();

    let out = mare_cmd()
        .args(["--json", "--model", "faux/echo", "--no-session", "run"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let catalog = mare_protocol::schema();
    let results: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|e| e["type"] == "item/completed" && e["data"]["item"]["type"] == "tool_call")
        .map(|e| e["data"]["item"].clone())
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[0]["result_status"], "success");
    assert_eq!(results[1]["result_status"], "error");
    for item in &results {
        assert_valid_tool_result_payload(&catalog, item);
    }
}

#[test]
fn rpc_tool_result_satisfies_typed_schema_and_id_correspondence() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "alpha").unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "missing.txt" } }] },
            { "text": "done" }
        ])
        .to_string(),
    )
    .unwrap();

    let mut child = mare_cmd()
        .args(["--rpc", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call_raw("initialize", json!({}), |_| json!(null));
    c.call_raw("events.subscribe", json!({"include": ["item/completed"]}), |_| json!(null));

    let prompt = c.request("prompt", json!({"text": "go", "wait": true}));
    let catalog = mare_protocol::schema();
    let mut results = Vec::new();
    loop {
        let line = c.read();
        if line["method"] == "event"
            && line["params"]["type"] == "item/completed"
            && line["params"]["data"]["item"]["type"] == "tool_call"
        {
            mare_protocol::validate_schema_at(&catalog, "#/notifications/event", &line["params"])
                .unwrap_or_else(|e| panic!("RPC event failed schema: {e}: {line}"));
            assert_valid_tool_result_payload(&catalog, &line["params"]["data"]["item"]);
            results.push(line["params"]["data"]["item"].clone());
        } else if line.get("id").and_then(Value::as_u64) == Some(prompt) {
            assert!(line.get("result").is_some(), "{line}");
            break;
        }
    }
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[0]["result_status"], "success");
    assert_eq!(results[1]["result_status"], "error");
    c.call_raw("shutdown", json!({}), |_| json!(null));
    drop(c);
    assert!(child.wait().unwrap().success());
}

#[test]
fn runtime_rejects_invalid_tool_result_payloads_in_headless_and_rpc() {
    let cases = [
        (
            "empty_objects",
            r#"{item_id="c1", status="completed", item={type="tool_call", id="c1", call_id="c1", name="read", status="completed", call={}, message={}, result_status="success", execution_status="unknown"}}"#,
            json!({"item_id": "c1", "status": "completed", "item": {"type": "tool_call", "id": "c1", "call_id": "c1", "name": "read", "status": "completed", "call": {}, "message": {}, "result_status": "success", "execution_status": "unknown"}}),
            true,
        ),
        (
            "missing_call_id",
            r#"{item_id="c1", status="completed", item={type="tool_call", id="c1", call_id="c1", name="read", status="completed", call={name="read"}, message={role="tool_result", tool_call_id="c1", content=mare.json.array()}, result_status="success", execution_status="unknown"}}"#,
            json!({"item_id": "c1", "status": "completed", "item": {"type": "tool_call", "id": "c1", "call_id": "c1", "name": "read", "status": "completed", "call": {"name": "read"}, "message": {"role": "tool_result", "tool_call_id": "c1", "content": []}, "result_status": "success", "execution_status": "unknown"}}),
            true,
        ),
        (
            "non_array_content",
            r#"{item_id="c1", status="completed", item={type="tool_call", id="c1", call_id="c1", name="read", status="completed", call={id="c1", name="read"}, message={role="tool_result", tool_call_id="c1", content={}}, result_status="success", execution_status="unknown"}}"#,
            json!({"item_id": "c1", "status": "completed", "item": {"type": "tool_call", "id": "c1", "call_id": "c1", "name": "read", "status": "completed", "call": {"id": "c1", "name": "read"}, "message": {"role": "tool_result", "tool_call_id": "c1", "content": {}}, "result_status": "success", "execution_status": "unknown"}}),
            true,
        ),
        (
            "mismatched_tool_call_id",
            r#"{item_id="c1", status="completed", item={type="tool_call", id="c1", call_id="c1", name="read", status="completed", call={id="c1", name="read"}, message={role="tool_result", tool_call_id="c2", content=mare.json.array()}, result_status="success", execution_status="unknown"}}"#,
            json!({"item_id": "c1", "status": "completed", "item": {"type": "tool_call", "id": "c1", "call_id": "c1", "name": "read", "status": "completed", "call": {"id": "c1", "name": "read"}, "message": {"role": "tool_result", "tool_call_id": "c2", "content": []}, "result_status": "success", "execution_status": "unknown"}}),
            false,
        ),
    ];

    let catalog = mare_protocol::schema();
    for (label, lua_payload, json_payload, schema_rejects) in cases {
        assert!(
            mare_protocol::events::validate_builtin("item/completed", &json_payload).is_err(),
            "{label} must fail validate_builtin"
        );
        if schema_rejects {
            assert!(
                mare_protocol::validate_schema_at(
                    &catalog,
                    "#/notifications/event",
                    &json!({"type": "item/completed", "data": json_payload}),
                )
                .is_err(),
                "{label} must fail JSON Schema validation"
            );
        }

        let home = tempfile::tempdir().unwrap();
        let plugins = home.path().join("config/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("bad_tool_result.lua"),
            format!(
                r#"return {{name="bad_tool_result", inject={{"bus"}}, apply=function(ctx)
                ctx:on("request/prepare", function() ctx.bus:emit("item/completed", {lua_payload}) end)
            end}}"#
            ),
        )
        .unwrap();
        let script = home.path().join("script.json");
        std::fs::write(&script, json!([{ "text": "finished" }]).to_string()).unwrap();

        // Headless --json rejects the invalid payload with turn.failed and non-zero exit code.
        let out = mare_cmd()
            .args(["--json", "--model", "faux/echo", "--no-session", "go"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .current_dir(home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{label}: headless unexpectedly succeeded");
        let lines: Vec<Value> =
            String::from_utf8(out.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert!(lines.iter().any(|line| line["type"] == "turn.failed"), "{label}: {lines:?}");
        assert_ne!(lines.last().unwrap()["data"]["exit_code"], 0, "{label}: {lines:?}");

        // RPC --rpc fails the stream cleanly with stream.failed.
        let mut child = mare_cmd()
            .args(["--rpc", "--model", "faux/echo", "--no-session"])
            .env("MARE_HOME", home.path())
            .env("MARE_FAUX_SCRIPT", &script)
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut c = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
        c.call_raw("initialize", json!({}), |_| json!(null));
        c.call_raw("events.subscribe", json!({"include": ["item/completed"]}), |_| json!(null));
        let prompt = c.request("prompt", json!({"text": "go", "wait": true}));
        loop {
            let line = c.read();
            assert_ne!(
                line.get("id").and_then(Value::as_u64),
                Some(prompt),
                "{label}: invalid item/completed tool_call did not fail RPC stream: {line}"
            );
            if line["method"] == "stream.failed" {
                break;
            }
        }
        drop(c);
        let _ = child.wait();
    }
}
