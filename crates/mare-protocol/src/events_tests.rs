use super::test_fixtures::{invalid_tool_result_cases, valid_tool_result_cases};
use super::*;
use serde_json::json;

#[test]
fn approval_audit_is_closed_and_never_accepts_execution_data() {
    let result = json!({"call":{"tool_call_id":"call-1","name":"effect"},"decision":"allow","source":"user"});
    let resolved = json!({
        "approval_id": "ap-1",
        "category": "tool",
        "tool_call_id": "call-1",
        "result": result
    });
    assert!(validate_protocol("approval/resolved", &resolved).is_ok());
    for field in ["arguments", "schema", "cwd", "snapshot", "origin"] {
        let mut invalid = resolved.clone();
        invalid["result"]["call"][field] = json!("private execution data");
        assert!(validate_protocol("approval/resolved", &invalid).is_err(), "accepted result.call.{field}");
    }
    for field in ["info", "permissions", "amendment", "reason", "human_approval"] {
        let mut invalid = resolved.clone();
        invalid["result"][field] = json!("private execution data");
        assert!(validate_protocol("approval/resolved", &invalid).is_err(), "accepted result.{field}");
    }
    let requested = json!({
        "approval_id": "ap-1",
        "category": "tool",
        "tool_call_id": "call-1",
        "snapshot": "sha256:abc"
    });
    assert!(validate_protocol("approval/requested", &requested).is_ok());
    let mut bad_req = requested.clone();
    bad_req["arguments"] = json!({"secret": "x"});
    assert!(validate_protocol("approval/requested", &bad_req).is_err(), "accepted unexpected request field");

    // Non-item and closed (`deny_unknown_fields`) events accept boolean root `truncated` and reject non-boolean.
    let catalog = crate::schema();
    for (name, mut payload) in [
        ("turn/started", json!({"turn_id": "t-1", "trigger": "prompt"})),
        ("step/completed", json!({"turn_id": "t-1", "step_id": "s-1", "status": "completed"})),
        ("host/notice", json!({"level": "info", "text": "trimmed"})),
        ("approval/requested", requested),
        ("approval/resolved", resolved),
    ] {
        payload["truncated"] = json!(true);
        validate_protocol(name, &payload).unwrap_or_else(|e| panic!("{name} must accept truncated=true: {e}"));
        let env = json!({ "type": name, "data": payload });
        crate::validate_schema_at(&catalog, "#/notifications/event", &env)
            .unwrap_or_else(|e| panic!("{name} schema must accept truncated=true: {e}"));
        let mut bad = payload.clone();
        bad["truncated"] = json!("yes");
        assert!(validate_protocol(name, &bad).is_err(), "{name} must reject non-boolean truncated");
        let bad_env = json!({ "type": name, "data": bad });
        assert!(
            crate::validate_schema_at(&catalog, "#/notifications/event", &bad_env).is_err(),
            "{name} schema must reject non-boolean truncated"
        );
    }
}

#[test]
fn builtins_validate_and_preserve_unknown_fields() {
    let input = json!({
        "type": "item/completed",
        "data": {
            "turn_id": "t-1",
            "item_id": "m-1",
            "status": "completed",
            "item": { "type": "assistant_message", "message": { "role": "assistant" } },
            "future": { "x": 1 }
        }
    });
    let parsed: ProtocolEvent = serde_json::from_value(input.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), input);
    assert!(validate_protocol("item/completed", &json!({"item_id": "m-1", "status": "completed"})).is_err());
    for cause in ["user", "parent", "hook", "disposed"] {
        assert!(
            validate_protocol(
                "turn/completed",
                &json!({
                    "turn_id": "t-1",
                    "status": "cancelled",
                    "termination_reason": "interrupted",
                    "cancellation_cause": cause,
                }),
            )
            .is_ok(),
            "turn/completed must accept cancellation_cause={cause}"
        );
    }
    assert!(
        validate_protocol("item/completed", &json!({"item_id": "m-1", "status": "completed", "item_omitted": true}))
            .is_ok()
    );
    assert!(validate_protocol("plugin/future", &json!({"anything": [1, 2]})).is_ok());
    assert!(
        validate_protocol(
            "item/delta",
            &json!({"turn_id": "t-1", "item_id": "m-1", "kind": "text", "delta": 12, "offset": 0})
        )
        .is_err()
    );
}

#[test]
fn tool_result_enforces_nested_contract_and_id_correspondence() {
    for (label, payload) in valid_tool_result_cases() {
        validate_protocol(
            "item/completed",
            &json!({
                "turn_id": "t-1",
                "item_id": "call_1",
                "status": "completed",
                "item": payload,
            }),
        )
        .unwrap_or_else(|e| panic!("{label} must validate: {e}"));
        let parsed: ToolResult =
            serde_json::from_value(payload.clone()).unwrap_or_else(|e| panic!("{label} must deserialize: {e}"));
        assert_eq!(parsed.tool_call_id, parsed.message.tool_call_id, "{label}");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), payload, "{label} roundtrip");
    }

    for (label, payload, _) in invalid_tool_result_cases() {
        assert!(
            validate_protocol(
                "item/completed",
                &json!({
                    "turn_id": "t-1",
                    "item_id": "call_1",
                    "status": "failed",
                    "item": payload,
                })
            )
            .is_err(),
            "{label} must be rejected by validate_protocol"
        );
        assert!(
            serde_json::from_value::<ToolResult>(payload).is_err(),
            "{label} must be rejected by ToolResult::deserialize"
        );
    }
}

#[test]
fn all_public_events_have_typed_builtin_contracts() {
    for def in crate::event_registry::PROTOCOL_EVENTS {
        let mut payload = (def.example)();
        if !matches!(def.name, "approval/requested" | "approval/resolved")
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("_ext".to_string(), json!(1));
        }
        validate_protocol(def.name, &payload).unwrap_or_else(|e| panic!("{} must validate: {e}", def.name));
    }

    // Key negative contracts: missing required fields or wrong types must be rejected.
    for (name, bad) in [
        ("turn/started", json!({"turn_id": "", "trigger": "prompt"})),
        ("turn/completed", json!({"turn_id": "t-1", "status": "unknown"})),
        ("turn/completed", json!({"turn_id": "t-1", "status": "cancelled", "cancellation_cause": "bogus"})),
        ("step/started", json!({"turn_id": "t-1", "step_id": ""})),
        ("step/completed", json!({"turn_id": "t-1", "step_id": "s-1"})),
        ("item/started", json!({"item_id": "m-1", "item": "not-an-object"})),
        ("item/delta", json!({"turn_id": "t-1", "item_id": "m-1", "kind": "text", "delta": 12, "offset": 0})),
        ("item/completed", json!({})),
        ("queue/changed", json!({})),
    ] {
        assert!(validate_protocol(name, &bad).is_err(), "{name} must reject invalid payload {bad}");
    }
}

#[test]
fn interaction_and_ui_event_payloads_enforce_closed_variants_and_fields() {
    assert!(
        validate_protocol(
            "interaction/requested",
            &json!({"interaction_id": "int-1", "kind": "select", "title": "Pick"})
        )
        .is_ok()
    );
    assert!(
        validate_protocol(
            "interaction/resolved",
            &json!({"interaction_id": "int-1", "kind": "confirm", "outcome": "answered"})
        )
        .is_ok()
    );

    for (name, bad) in [
        ("interaction/requested", json!({"interaction_id": "", "kind": "select"})),
        ("interaction/requested", json!({"interaction_id": "int-1", "kind": "bogus"})),
        ("interaction/resolved", json!({"interaction_id": "int-1", "kind": "select", "outcome": "unknown"})),
        ("interaction/resolved", json!({"interaction_id": "int-1", "kind": "select", "outcome": "disconnected"})),
    ] {
        assert!(validate_protocol(name, &bad).is_err(), "{name} must reject invalid payload {bad}");
    }
}

#[test]
fn tool_call_id_mismatch_and_reasoning_delta_are_validated() {
    let non_empty: NonEmptyString = serde_json::from_value(json!("abc")).unwrap();
    assert_eq!(non_empty.as_ref(), "abc");

    // item/delta accepts kind="reasoning" and rejects legacy kind="thinking".
    assert!(
        validate_protocol(
            "item/delta",
            &json!({"turn_id": "t-1", "item_id": "m-1", "kind": "reasoning", "delta": "step", "offset": 0})
        )
        .is_ok()
    );
    assert!(
        validate_protocol(
            "item/delta",
            &json!({"turn_id": "t-1", "item_id": "m-1", "kind": "thinking", "delta": "step", "offset": 0})
        )
        .is_err()
    );

    // item/completed tool_call rejects mismatched message.tool_call_id vs tool_call_id.
    let mismatch = json!({
        "turn_id": "t-1",
        "item_id": "call_1",
        "status": "completed",
        "item": {
            "type": "tool_call",
            "tool_call_id": "call_1",
            "name": "read",
            "status": "completed",
            "message": {"role": "tool_result", "tool_call_id": "other_call", "content": [{"type": "text", "text": "ok"}]},
            "result_status": "success",
            "execution_status": "unknown"
        }
    });
    let err = validate_protocol("item/completed", &mismatch).unwrap_err().to_string();
    assert!(err.contains("must match tool_call_id"), "{err}");
}
