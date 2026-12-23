use serde_json::{Value, json};

pub(crate) fn valid_tool_result_with(status: &str, content: Value) -> Value {
    json!({
        "type": "tool_call",
        "tool_call_id": "call_1",
        "name": "read",
        "status": "completed",
        "arguments": { "path": "a.txt" },
        "message": {
            "role": "tool_result",
            "tool_call_id": "call_1",
            "tool_name": "read",
            "content": content,
            "is_error": status != "success",
            "plugin_msg_tag": 1
        },
        "result_status": status,
        "execution_status": "unknown",
        "plugin_top_tag": true
    })
}

pub(crate) fn valid_tool_result_cases() -> Vec<(String, Value)> {
    let mut cases: Vec<(String, Value)> = ["success", "error", "denied", "cancelled", "persist_failed"]
        .into_iter()
        .map(|status| {
            (format!("status_{status}"), valid_tool_result_with(status, json!([{ "type": "text", "text": "ok" }])))
        })
        .collect();
    cases.push(("empty_content_array".into(), valid_tool_result_with("success", json!([]))));
    cases.push((
        "truncated_text_block".into(),
        valid_tool_result_with("success", json!([{ "type": "text", "text": "prefix", "truncated": true }])),
    ));
    cases.push((
        "inline_image_block".into(),
        valid_tool_result_with("success", json!([{ "type": "image", "mime": "image/png", "data": "iVBORw0KGgo=" }])),
    ));
    cases.push((
        "truncated_image_ref_with_path".into(),
        valid_tool_result_with(
            "success",
            json!([{
                "type": "image",
                "mime": "image/png",
                "path": "shot.png",
                "bytes": 430_080,
                "truncated": true
            }]),
        ),
    ));
    cases.push((
        "truncated_image_ref_without_path".into(),
        valid_tool_result_with(
            "success",
            json!([{
                "type": "image",
                "mime": "image/png",
                "bytes": 430_080,
                "truncated": true
            }]),
        ),
    ));
    let mut with_output_truncated = valid_tool_result_with("success", json!([{ "type": "text", "text": "ok" }]));
    with_output_truncated["result"] = json!({ "is_error": false, "output_truncated": true });
    cases.push(("result_with_output_truncated".into(), with_output_truncated));
    cases
}

/// `(label, payload, schema_rejects)`. `mismatched_tool_call_id` is enforced in Rust
/// deserialization (`ToolResult` / `ItemCompleted`) because JSON Schema cannot express cross-field equality.
pub(crate) fn invalid_tool_result_cases() -> Vec<(&'static str, Value, bool)> {
    vec![
        (
            "empty_message",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": {},
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "missing_item_tool_call_id",
            json!({
                "type": "tool_call",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "empty_item_tool_call_id",
            json!({
                "type": "tool_call",
                "tool_call_id": "",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "missing_call_name",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "empty_call_name",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "missing_message_role",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "wrong_message_role_assistant",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "assistant", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "wrong_message_role_camel",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "toolResult", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "missing_message_content",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1" },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "object_message_content",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": {} },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "string_message_content",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": "ok" },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "null_message_content",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": null },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "missing_tool_call_id",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "empty_tool_call_id",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "mismatched_tool_call_id",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_2", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            false,
        ),
        (
            "invalid_result_status",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "not-a-status",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "invalid_execution_status",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "failed",
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "completed"
            }),
            true,
        ),
        (
            "image_truncated_with_inline_data",
            valid_tool_result_with(
                "success",
                json!([{
                    "type": "image",
                    "mime": "image/png",
                    "data": "iVBORw0KGgo=",
                    "bytes": 8,
                    "truncated": true
                }]),
            ),
            true,
        ),
        (
            "image_truncated_missing_bytes",
            valid_tool_result_with(
                "success",
                json!([{
                    "type": "image",
                    "mime": "image/png",
                    "truncated": true
                }]),
            ),
            true,
        ),
        (
            "image_missing_data_and_truncated",
            valid_tool_result_with(
                "success",
                json!([{
                    "type": "image",
                    "mime": "image/png"
                }]),
            ),
            true,
        ),
        (
            "text_non_boolean_truncated",
            valid_tool_result_with(
                "success",
                json!([{
                    "type": "text",
                    "text": "ok",
                    "truncated": "yes"
                }]),
            ),
            true,
        ),
        (
            "result_carrying_duplicate_content",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "completed",
                "result": { "content": [] },
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "result_carrying_duplicate_details",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "completed",
                "result": { "details": {} },
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
        (
            "result_carrying_wire_truncated",
            json!({
                "type": "tool_call",
                "tool_call_id": "call_1",
                "name": "read",
                "status": "completed",
                "result": { "truncated": true },
                "message": { "role": "tool_result", "tool_call_id": "call_1", "content": [] },
                "result_status": "success",
                "execution_status": "unknown"
            }),
            true,
        ),
    ]
}
