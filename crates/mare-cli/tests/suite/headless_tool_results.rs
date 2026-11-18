//! End-to-end headless `--json` tests for empty and image-only tool results.

use std::process::Stdio;

use crate::common::*;
use serde_json::{Value, json};

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";

#[test]
fn headless_json_serializes_empty_and_image_only_tool_results_as_arrays() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("empty_tools.lua"),
        format!(
            r#"return {{
  name = "empty_tools",
  cordis = true,
  inject = {{ "tools" }},  apply = function(ctx)
    ctx.tools:register("empty_table_tool", {{
      description = "returns an untagged empty content table",
      parameters = {{ type = "object", properties = {{}} }},
      readonly = true,
      execute = function() return {{ content = {{}} }} end,
    }})
    ctx.tools:register("nil_content_tool", {{
      description = "returns a table without content",
      parameters = {{ type = "object", properties = {{}} }},
      readonly = true,
      execute = function() return {{}} end,
    }})
    ctx.tools:register("image_only_tool", {{
      description = "returns an image-only content list",
      parameters = {{ type = "object", properties = {{}} }},
      readonly = true,
      execute = function()
        return {{ content = {{ {{ type = "image", data = "{PNG_1X1_B64}", mime = "image/png" }} }} }}
      end,
    }})
  end,
}}"#
        ),
    )
    .unwrap();

    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            {
                "tool_calls": [
                    { "name": "empty_table_tool", "arguments": {} },
                    { "name": "nil_content_tool", "arguments": {} },
                    { "name": "image_only_tool", "arguments": {} }
                ]
            },
            { "text": "done" }
        ])
        .to_string(),
    )
    .unwrap();

    let out = mare_cmd()
        .args(["--json", "--yolo", "--model", "faux/echo", "run it"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSON line ({e}): {l}")))
        .collect();

    let session_rec = events.iter().find(|e| e["type"] == "session").expect("session event");
    let session_path = if let Some(p) = session_rec["data"]["path"].as_str() {
        std::path::PathBuf::from(p)
    } else {
        let id = session_rec["data"]["id"].as_str().expect("session event with id");
        let mut found = None;
        let mut stack = vec![home.path().to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "jsonl")
                    && std::fs::read_to_string(&p)
                        .ok()
                        .and_then(|t| t.lines().next().map(str::to_string))
                        .and_then(|l| serde_json::from_str::<Value>(&l).ok())
                        .is_some_and(|h| h["type"] == "session" && h["id"] == id)
                {
                    found = Some(p);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        found.expect("session jsonl file under MARE_HOME")
    };

    let expected_names = ["empty_table_tool", "nil_content_tool", "image_only_tool"];

    let expected_empty = json!([]);
    let expected_image_content = json!([{ "type": "image", "data": PNG_1X1_B64, "mime": "image/png" }]);
    let expected_content = |name: &str| {
        if name == "image_only_tool" { &expected_image_content } else { &expected_empty }
    };

    let tool_msg_events: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "agent/message" && e["data"]["message"]["role"] == "tool_result")
        .collect();
    let msg_names: Vec<&str> =
        tool_msg_events.iter().filter_map(|e| e["data"]["message"]["tool_name"].as_str()).collect();
    assert_eq!(msg_names, expected_names, "{tool_msg_events:?}");
    for ev in &tool_msg_events {
        let name = ev["data"]["message"]["tool_name"].as_str().unwrap();
        let content = &ev["data"]["message"]["content"];
        assert!(content.is_array(), "agent/message: {ev}");
        assert_eq!(content, expected_content(name), "agent/message: {ev}");
    }

    let tool_result_events: Vec<&Value> = events.iter().filter(|e| e["type"] == "agent/tool-result").collect();
    let res_names: Vec<&str> = tool_result_events.iter().filter_map(|e| e["data"]["call"]["name"].as_str()).collect();
    assert_eq!(res_names, expected_names, "{tool_result_events:?}");
    for ev in &tool_result_events {
        let name = ev["data"]["call"]["name"].as_str().unwrap();
        assert_eq!(ev["data"]["result_status"], "success", "{ev}");
        let content = &ev["data"]["message"]["content"];
        assert!(content.is_array(), "agent/tool-result: {ev}");
        assert_eq!(content, expected_content(name), "agent/tool-result: {ev}");
    }

    let empty_tool_end = events
        .iter()
        .find(|e| e["type"] == "agent/tool-end" && e["data"]["call"]["name"] == "empty_table_tool")
        .expect("agent/tool-end for empty_table_tool");
    assert_eq!(empty_tool_end["data"]["result"]["content"], json!([]), "{empty_tool_end}");

    let turn_end = events.iter().find(|e| e["type"] == "agent/turn-end").expect("agent/turn-end");
    let turn_results = turn_end["data"]["results"].as_array().expect("results array");
    assert_eq!(turn_results.len(), 3, "{turn_end}");
    for r in turn_results {
        let name = r["tool_name"].as_str().unwrap();
        assert_eq!(&r["content"], expected_content(name), "{r}");
    }

    let agent_end = events.iter().find(|e| e["type"] == "agent/end").expect("agent/end");
    let end_tool_results: Vec<&Value> = agent_end["data"]["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|m| m["role"] == "tool_result")
        .collect();
    assert_eq!(end_tool_results.len(), 3, "{agent_end}");
    for m in end_tool_results {
        let name = m["tool_name"].as_str().unwrap();
        assert_eq!(&m["content"], expected_content(name), "{m}");
    }

    // Image-only result stays inside tool_result without a synthetic user message.
    let has_image_user_msg = events.iter().any(|e| {
        e["type"] == "agent/message"
            && e["data"]["message"]["role"] == "user"
            && e["data"]["message"]["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "image" && b["data"] == PNG_1X1_B64))
    });
    assert!(!has_image_user_msg, "unexpected synthetic user message with extracted image");

    // Durable session JSONL entries must also preserve empty arrays and image blocks.
    let session_lines: Vec<Value> =
        std::fs::read_to_string(&session_path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let persisted_tool_results: Vec<&Value> =
        session_lines.iter().filter(|e| e["type"] == "message" && e["message"]["role"] == "tool_result").collect();
    assert_eq!(persisted_tool_results.len(), 3, "{persisted_tool_results:?}");
    for entry in persisted_tool_results {
        let name = entry["message"]["tool_name"].as_str().unwrap();
        assert_eq!(&entry["message"]["content"], expected_content(name), "{entry}");
    }
}
