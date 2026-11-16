use super::*;

#[test]
fn explicit_null_callback_result_is_present() {
    let result: Message =
        serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":"call","result":null})).unwrap();
    assert_eq!(result.result, Some(Value::Null));
    let missing: Message = serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":"call"})).unwrap();
    assert_eq!(missing.result, None);
    assert!(
        serde_json::from_value::<Message>(serde_json::json!({"jsonrpc":"2.0","id":"call","result":null,"error":null}))
            .is_err()
    );
}

#[test]
fn host_tool_results_require_typed_content() {
    for invalid in [
        r#"{}"#,
        "null",
        r#"{"content":null}"#,
        r#"{"content":42}"#,
        r#"{"content":{}}"#,
        r#"{"content":[{}]}"#,
        r#"{"content":[{"type":"text"}]}"#,
        r#"{"content":[{"type":"text","text":3}]}"#,
        r#"{"content":true}"#,
        r#"{"content":[null]}"#,
        r#"{"content":[{"type":"unknown","text":"x"}]}"#,
        r#"{"content":[{"type":"image","data":"AA=="}]}"#,
        r#"{"content":[{"type":"image","data":3,"mime":"image/png"}]}"#,
        r#"{"content":"ok","isError":"false"}"#,
    ] {
        assert!(serde_json::from_str::<ToolCallResult>(invalid).is_err(), "accepted {invalid}");
    }
    for valid in [
        r#"{"content":""}"#,
        r#"{"content":"ok"}"#,
        r#"{"content":[]}"#,
        r#"{"content":[{"type":"text","text":"ok"}]}"#,
        r#"{"content":[{"type":"image","data":"AA==","mime":"image/png"}]}"#,
    ] {
        assert!(serde_json::from_str::<ToolCallResult>(valid).is_ok(), "rejected {valid}");
    }
}

#[test]
fn envelopes_roundtrip() {
    let line = r#"{"jsonrpc":"2.0","id":7,"method":"prompt","params":{"text":"hi"}}"#;
    let m: Message = serde_json::from_str(line).unwrap();
    assert_eq!(m.id, Some(RequestId::Number(7)));
    let p: PromptParams = serde_json::from_value(m.params.unwrap()).unwrap();
    assert_eq!(p.text, "hi");
    assert!(compatible("2.0") && compatible("2.1") && !compatible("1.6"));
}

#[test]
fn protocol_version_requires_strict_major_minor() {
    assert_eq!(parse_version("2.0"), Some((2, 0)));
    assert_eq!(parse_version("2.12"), Some((2, 12)));
    assert!(compatible("2.0"));
    assert!(compatible("2.5"));
    for bad in [
        "1.7",
        "3.0",
        "2",
        "2.",
        ".0",
        "2.invalid",
        "2.0.1",
        "",
        " ",
        " 2.0",
        "2.0 ",
        "2. 0",
        "+2.0",
        "-2.0",
        "2.-1",
        "999999999999999999999999.0",
    ] {
        assert!(!compatible(bad), "unexpectedly accepted {bad:?}");
    }
}

#[test]
fn partial_permission_answers_are_typed_and_explicit_null_is_not_full_approval() {
    let full: ApprovalRequestResult = serde_json::from_value(serde_json::json!({"decision":"allow"})).unwrap();
    assert!(full.permissions.is_none());
    let empty: ApprovalRequestResult =
        serde_json::from_value(serde_json::json!({"decision":"allow", "permissions":{}, "scope":"turn"})).unwrap();
    assert!(empty.permissions.is_some());
    assert_eq!(empty.scope.unwrap().as_str(), "turn");
    for bad in [
        serde_json::json!({"decision":"allow", "permissions":null}),
        serde_json::json!({"decision":"allow", "scope":null}),
        serde_json::json!({"decision":"allow", "permissions":{"write":"all"}}),
        serde_json::json!({"decision":"allow", "permissions":{"all":true}}),
        serde_json::json!({"decision":"allow", "scope":"forever"}),
        serde_json::json!({"decision":"allow", "permission":{}}),
    ] {
        assert!(serde_json::from_value::<ApprovalRequestResult>(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn schema_includes_realtime_video_and_capabilities() {
    let cat = schema();
    for method in [methods::REALTIME_START, methods::REALTIME_APPEND, methods::REALTIME_STOP] {
        assert!(cat["methods"][method].is_object(), "missing method {method} in schema");
    }
    assert!(cat["notifications"][methods::REALTIME_AUDIO_DELTA].is_object());
    assert_eq!(cat["errors"]["unsupported"]["number"], codes::SERVER_ERROR);
    let server_caps = &cat["methods"]["initialize"]["result"]["$defs"]["ServerCapabilities"]["properties"];
    assert!(server_caps["video"].is_object());
    assert!(server_caps["realtime"].is_object());
    assert!(server_caps["media"].is_object());
    let attachment = &cat["methods"]["prompt"]["params"]["$defs"]["Attachment"]["properties"];
    assert!(attachment["kind"].is_object());
    assert!(attachment["url"].is_object());
}

#[test]
fn error_responses_always_carry_an_id() {
    let parse = serde_json::to_value(Message::error(None, codes::PARSE_ERROR, "bad")).unwrap();
    assert!(parse.as_object().unwrap().get("id").is_some_and(serde_json::Value::is_null), "{parse}");
    let notification = serde_json::to_value(Message::notification("event", serde_json::json!({}))).unwrap();
    assert!(notification.get("id").is_none(), "{notification}");
}

#[test]
fn envelope_schema_pins_the_version_and_requires_an_id_on_errors() {
    let schema = crate::schema();
    let envelope = &schema["envelope"];
    assert_eq!(envelope["properties"]["jsonrpc"]["const"], "2.0", "{envelope}");
    assert_eq!(envelope["if"]["required"], serde_json::json!(["error"]), "{envelope}");
    assert_eq!(envelope["then"]["required"], serde_json::json!(["id"]), "{envelope}");
}

/// Every error sent carries `data.code`, and its number follows from that code (SPEC 5.8.1):
/// a call site that gave only a number gets the code it stands for; its other `data` fields
/// move under `data.data`.
#[test]
fn every_sent_error_has_a_vocabulary_code() {
    let sent = |error: RpcError| {
        serde_json::to_value(Message::rpc_error(Some(RequestId::Number(1)), error)).unwrap()["error"].clone()
    };
    let plain = sent(RpcError { code: codes::INVALID_PARAMS, message: "bad".into(), data: None });
    assert_eq!(plain, serde_json::json!({ "code": -32602, "message": "bad", "data": { "code": "invalid_arguments" } }));
    let extra = sent(RpcError {
        code: codes::INTERNAL_ERROR,
        message: "x".into(),
        data: Some(serde_json::json!({ "path": "/p" })),
    });
    // internal: a fixed message, none of the original's data
    assert_eq!(
        extra,
        serde_json::json!({ "code": -32603, "message": "internal error (details are in the log)", "data": { "code": "internal" } })
    );
    let safe = sent(RpcError::coded("internal", "theme.get failed (details are in the log)"));
    assert_eq!(safe["message"], "theme.get failed (details are in the log)");
    let coded = sent(RpcError::coded("busy", "full").with_data(serde_json::json!([1])));
    assert_eq!(
        coded,
        serde_json::json!({ "code": -32000, "message": "full", "data": { "code": "busy", "data": [1] } })
    );
    assert_eq!(sent(RpcError::coded("cancelled", "c"))["code"], -32800);
    assert_eq!(sent(RpcError::coded("theme.not_found", "n"))["code"], -32000);
    // a code outside the vocabulary and without a service's shape is `internal`
    let unknown = sent(RpcError::coded("not_a_real_code", "x"));
    assert_eq!(
        (unknown["code"].clone(), unknown["data"]["code"].clone()),
        (serde_json::json!(-32603), serde_json::json!("internal"))
    );
    assert_eq!(sent(RpcError::coded("Theme.NotFound", "x"))["data"]["code"], "internal");
}
