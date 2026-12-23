use super::*;

struct TestStream(Vec<u8>);
impl ByteStreamProjector for TestStream {
    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.0.extend_from_slice(chunk);
        Vec::new()
    }
    fn finish(&mut self) -> Vec<u8> {
        let s = String::from_utf8_lossy(&self.0).replace("SEC", "[REDACTED]");
        self.0.clear();
        s.into_bytes()
    }
}

#[test]
fn inactive_and_active_wire_projector_hooks_behave_as_expected() {
    let lua = Lua::new();
    let slot = hook_slot(&lua);
    assert!(hook(&lua).is_none());
    assert!(slot.active().is_none());
    assert!(active_projector(&lua).is_none());
    let mut plain = serde_json::json!({ "text": "raw" });
    project_json(&lua, &mut plain);
    assert_eq!(plain["text"], "raw");
    assert_eq!(project_str(&lua, "raw"), "raw");

    let flag = Arc::new(AtomicBool::new(false));
    let proj = WireProjector::new(
        Arc::clone(&flag),
        Arc::new(|v| {
            if let Some(s) = v.get("text").and_then(Value::as_str).map(str::to_owned) {
                v["text"] = Value::String(s.replace("SEC", "[REDACTED]"));
            }
        }),
        Arc::new(|s| s.replace("SEC", "[REDACTED]")),
        Arc::new(|b| String::from_utf8_lossy(b).replace("SEC", "[REDACTED]").into_bytes()),
        Arc::new(|| Box::new(TestStream(Vec::new()))),
    );
    install(&lua, proj.clone());
    assert!(hook(&lua).is_some());
    assert!(active_projector(&lua).is_none());
    assert_eq!(proj.project_bytes(b"SEC"), b"SEC");
    let mut dormant = proj.byte_stream();
    assert_eq!(dormant.push(b"plain"), b"plain");
    assert!(dormant.finish().is_empty());

    flag.store(true, Ordering::Release);
    assert!(slot.active().is_some());
    assert!(active_projector(&lua).is_some());
    let mut msg = serde_json::json!({ "text": "keep SEC" });
    project_json(&lua, &mut msg);
    assert_eq!(msg["text"], "keep [REDACTED]");
    assert_eq!(project_str(&lua, "keep SEC"), "keep [REDACTED]");
    assert_eq!(proj.project_bytes(b"keep SEC"), b"keep [REDACTED]");
    let mut active_stream = proj.byte_stream();
    assert!(active_stream.push(b"SE").is_empty());
    assert!(active_stream.push(b"C").is_empty());
    assert_eq!(active_stream.finish(), b"[REDACTED]");

    let checked = proj.with_key_check(Arc::new(|v| {
        if v.as_object().is_some_and(|m| m.keys().any(|k| k.contains("SEC"))) {
            Err("sensitive key".to_string())
        } else {
            Ok(())
        }
    }));
    assert!(checked.check_json_keys(&serde_json::json!({ "ok": "SEC" })).is_ok());
    assert!(checked.check_json_keys(&serde_json::json!({ "k-SEC": 1 })).is_err());

    let mut nested = serde_json::json!({
        "k-SEC": [{ "nested-SEC": "val-SEC" }],
        "[REDACTED]": "already",
        "SEC": "collides",
    });
    checked.project_json_with_keys(&mut nested);
    let obj = nested.as_object().unwrap();
    assert!(!obj.contains_key("k-SEC"));
    assert!(!obj.contains_key("SEC"));
    assert_eq!(obj["k-[REDACTED]"][0]["nested-[REDACTED]"], "val-[REDACTED]");
    assert_eq!(obj["[REDACTED]"], "already");
    assert_eq!(obj["[REDACTED]#2"], "collides");
}

#[test]
fn project_message_json_preserves_schema_and_projects_user_fields_and_freeform_maps() {
    let flag = Arc::new(AtomicBool::new(true));
    let redact = |s: &str| {
        s.replace("role", "[R_ROLE]")
            .replace("text", "[R_TEXT]")
            .replace("user", "[R_USER]")
            .replace("SECRET", "[R_SEC]")
    };
    let proj = WireProjector::new(
        flag,
        Arc::new(|_| {}),
        Arc::new(redact),
        Arc::new(|b| b.to_vec()),
        Arc::new(|| Box::new(TestStream(Vec::new()))),
    );

    let mut msgs = serde_json::json!([
        {
            "role": "user",
            "SECRET_EXTRA": "val role SECRET",
            "content": [
                { "type": "text", "text": "hello role SECRET" },
                { "type": "tool_use", "id": "call-SECRET", "name": "role_tool", "input": { "role": "user", "SECRET": "v" } }
            ]
        },
        {
            "role": "tool_result",
            "tool_name": "SECRET_tool",
            "output": "out role",
            "error": "err SECRET",
            "meta": { "role": "inner", "text": "inner text" },
            "content": "string content role SECRET"
        }
    ]);
    proj.project_message_json(&mut msgs);

    assert_eq!(msgs[0]["role"], "user");
    assert!(msgs[0].get("SECRET_EXTRA").is_none());
    assert_eq!(msgs[0]["[R_SEC]_EXTRA"], "val [R_ROLE] [R_SEC]");
    assert_eq!(msgs[0]["content"][0]["type"], "text");
    assert_eq!(msgs[0]["content"][0]["text"], "hello [R_ROLE] [R_SEC]");
    assert_eq!(msgs[0]["content"][1]["type"], "tool_use");
    assert_eq!(msgs[0]["content"][1]["id"], "call-[R_SEC]");
    assert_eq!(msgs[0]["content"][1]["name"], "[R_ROLE]_tool");
    assert_eq!(msgs[0]["content"][1]["input"]["[R_ROLE]"], "[R_USER]");
    assert_eq!(msgs[0]["content"][1]["input"]["[R_SEC]"], "v");
    assert!(msgs[0]["content"][1]["input"].get("role").is_none());

    assert_eq!(msgs[1]["role"], "tool_result");
    assert_eq!(msgs[1]["tool_name"], "[R_SEC]_tool");
    assert_eq!(msgs[1]["output"], "out [R_ROLE]");
    assert_eq!(msgs[1]["error"], "err [R_SEC]");
    assert_eq!(msgs[1]["meta"]["[R_ROLE]"], "inner");
    assert_eq!(msgs[1]["meta"]["[R_TEXT]"], "inner [R_TEXT]");
    assert_eq!(msgs[1]["content"], "string content [R_ROLE] [R_SEC]");
}

#[test]
fn project_message_json_preserves_extended_block_types_and_schema_keys() {
    let flag = Arc::new(AtomicBool::new(true));
    let redact = |s: &str| {
        s.replace("mention", "[R_MENTION]")
            .replace("reasoning", "[R_REASONING]")
            .replace("custom", "[R_CUSTOM]")
            .replace("compaction", "[R_COMPACTION]")
            .replace("input_text", "[R_IN_TEXT]")
            .replace("input_image", "[R_IN_IMG]")
            .replace("output_text", "[R_OUT_TEXT]")
            .replace("file", "[R_FILE]")
            .replace("refusal", "[R_REFUSAL]")
            .replace("SECRET", "[R_SEC]")
    };
    let proj = WireProjector::new(
        flag,
        Arc::new(|_| {}),
        Arc::new(redact),
        Arc::new(|b| b.to_vec()),
        Arc::new(|| Box::new(TestStream(Vec::new()))),
    );

    let mut msgs = serde_json::json!([
        {
            "role": "user",
            "turn_id": "turn-SECRET",
            "label": "lbl-SECRET",
            "task": "task-SECRET",
            "phase": "phase-SECRET",
            "input_context": { "SECRET": "v" },
            "image_markers": [{ "start": 0, "stop": 5 }],
            "content": [
                { "type": "mention", "path": "src/mention-SECRET.rs", "name": "mention" },
                { "type": "reasoning", "text": "reasoning SECRET" },
                { "type": "custom", "kind": "custom", "data": { "custom": "val" } },
                { "type": "compaction", "text": "compaction SECRET" },
                { "type": "input_text", "text": "input_text SECRET" },
                { "type": "input_image", "url": "https://example.com/SECRET.png", "detail": "high" },
                { "type": "output_text", "text": "output_text SECRET" },
                { "type": "file", "path": "file-SECRET.txt", "mime": "text/plain" },
                { "type": "refusal", "text": "refusal SECRET" }
            ]
        },
        {
            "role": "assistant",
            "provider_id": "prov-SECRET",
            "model_id": "model-SECRET",
            "compaction": true,
            "native": { "k": "SECRET" },
            "remote": { "items": [{ "type": "compaction", "text": "remote SECRET" }] },
            "content": []
        }
    ]);
    proj.project_message_json(&mut msgs);

    assert_eq!(msgs[0]["turn_id"], "turn-[R_SEC]");
    assert_eq!(msgs[0]["label"], "lbl-[R_SEC]");
    assert_eq!(msgs[0]["task"], "task-[R_SEC]");
    assert_eq!(msgs[0]["phase"], "phase-[R_SEC]");
    assert_eq!(msgs[0]["input_context"]["[R_SEC]"], "v");
    assert!(msgs[0]["image_markers"].is_array());

    let blocks = msgs[0]["content"].as_array().unwrap();
    let expected_types =
        ["mention", "reasoning", "custom", "compaction", "input_text", "input_image", "output_text", "file", "refusal"];
    for (idx, expected) in expected_types.iter().enumerate() {
        assert_eq!(blocks[idx]["type"], *expected, "block {idx} type overwritten: {}", blocks[idx]);
    }
    assert_eq!(blocks[0]["path"], "src/[R_MENTION]-[R_SEC].rs");
    assert_eq!(blocks[0]["name"], "[R_MENTION]");
    assert_eq!(blocks[1]["text"], "[R_REASONING] [R_SEC]");
    assert_eq!(blocks[2]["data"]["[R_CUSTOM]"], "val");
    assert_eq!(blocks[7]["path"], "[R_FILE]-[R_SEC].txt");
    assert_eq!(blocks[7]["mime"], "text/plain");

    assert_eq!(msgs[1]["provider_id"], "prov-[R_SEC]");
    assert_eq!(msgs[1]["model_id"], "model-[R_SEC]");
    assert_eq!(msgs[1]["compaction"], true);
    assert_eq!(msgs[1]["native"]["k"], "[R_SEC]");
    assert_eq!(msgs[1]["remote"]["items"][0]["type"], "compaction");
    assert_eq!(msgs[1]["remote"]["items"][0]["text"], "remote [R_SEC]");
}

#[test]
fn schema_tables_have_no_duplicates_and_preserve_custom_and_tool_roles_and_journal_helpers() {
    let assert_unique = |slice: &[&str], name: &str| {
        let mut seen = std::collections::HashSet::new();
        for item in slice {
            assert!(seen.insert(*item), "duplicate entry {item:?} in {name}");
        }
    };
    assert_unique(MESSAGE_SCHEMA_KEYS, "MESSAGE_SCHEMA_KEYS");

    assert!(is_protocol_role("custom"));
    assert!(is_protocol_role("tool"));
    assert!(!is_protocol_role("arbitrary"));
    for reason in ["stop", "tool_use", "length", "error", "aborted", "paused", "filtered", "other"] {
        assert!(is_protocol_stop_reason(reason), "expected stop_reason {reason} to be preserved");
    }
    assert!(!is_protocol_stop_reason("arbitrary"));

    assert!(is_journal_state_preserved_for_type(Some("state"), "running"));
    assert!(is_journal_state_preserved_for_type(Some("state"), "closed"));
    assert!(!is_journal_state_preserved_for_type(Some("state"), "started"));
    assert!(is_journal_state_preserved_for_type(Some("tool_state"), "prepared"));
    assert!(is_journal_state_preserved_for_type(Some("tool_state"), "started"));
    assert!(is_journal_state_preserved_for_type(Some("tool_state"), "completed"));
    assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "finished"));
    assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "cancelled"));
    assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "failed"));
    assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "closed"));
    assert!(!is_journal_state_preserved_for_type(Some("plugin/example"), "closed"));
    assert!(!is_journal_state_preserved_for_type(Some("custom"), "closed"));
    assert!(!is_journal_state_preserved_for_type(None, "closed"));

    assert!(is_known_journal_record_type("session"));
    assert!(is_known_journal_record_type("message"));
    assert!(is_known_journal_record_type("session_info"));
    assert!(!is_known_journal_record_type("plugin/example"));

    assert!(is_journal_schema_key_for_type(Some("message"), "entry_id"));
    assert!(is_journal_schema_key_for_type(Some("message"), "message"));
    assert!(!is_journal_schema_key_for_type(Some("message"), "state"));
    assert!(is_journal_schema_key_for_type(Some("state"), "state"));
    assert!(!is_journal_schema_key_for_type(Some("custom"), "state"));
    assert!(!is_journal_schema_key_for_type(Some("plugin/example"), "state"));
    assert!(!is_journal_schema_key_for_type(Some("plugin/example"), "message"));
    assert!(is_journal_schema_key_for_type(Some("plugin/example"), "type"));
    assert!(is_journal_schema_key_for_type(Some("plugin/example"), "entry_id"));
    assert!(is_journal_schema_key_for_type(None, "created_at_ms"));
    assert!(!is_journal_schema_key_for_type(None, "state"));

    let flag = Arc::new(AtomicBool::new(true));
    let redact = |s: &str| {
        s.replace("role", "[R_ROLE]")
            .replace("custom", "[R_CUSTOM]")
            .replace("tool", "[R_TOOL]")
            .replace("provider", "[R_PROVIDER]")
            .replace("filtered", "[R_FILTERED]")
            .replace("SECRET", "[R_SEC]")
    };
    let proj = WireProjector::new(
        flag,
        Arc::new(|_| {}),
        Arc::new(redact),
        Arc::new(|b| b.to_vec()),
        Arc::new(|| Box::new(TestStream(Vec::new()))),
    );

    let mut msgs = serde_json::json!([
        {
            "role": "custom",
            "custom_type": "note/custom",
            "display": true,
            "details": { "role": "inner" },
            "content": [{ "type": "text", "text": "custom role payload SECRET", "citations": [{ "url": "https://SECRET", "title": "custom" }] }]
        },
        {
            "role": "tool",
            "error_kind": "server",
            "error_code": "llm.server",
            "error_data": { "provider": "SECRET", "raw_code": "tool-SECRET" },
            "usage": { "cache_read": 10, "cost_unknown": false },
            "content": "tool role SECRET"
        },
        {
            "role": "assistant",
            "stop_reason": "filtered",
            "raw_stop_reason": "filtered",
            "content": []
        }
    ]);
    proj.project_message_json(&mut msgs);
    assert_eq!(msgs[0]["role"], "custom");
    assert_eq!(msgs[0]["custom_type"], "note/[R_CUSTOM]");
    assert_eq!(msgs[0]["details"]["[R_ROLE]"], "inner");
    assert_eq!(msgs[0]["content"][0]["type"], "text");
    assert_eq!(msgs[0]["content"][0]["text"], "[R_CUSTOM] [R_ROLE] payload [R_SEC]");
    assert_eq!(msgs[0]["content"][0]["citations"][0]["url"], "https://[R_SEC]");
    assert_eq!(msgs[0]["content"][0]["citations"][0]["title"], "[R_CUSTOM]");

    assert_eq!(msgs[1]["role"], "tool");
    assert_eq!(msgs[1]["error_data"]["provider"], "[R_SEC]");
    assert_eq!(msgs[1]["error_data"]["raw_code"], "[R_TOOL]-[R_SEC]");
    assert_eq!(msgs[1]["usage"]["cache_read"], 10);
    assert_eq!(msgs[1]["content"], "[R_TOOL] [R_ROLE] [R_SEC]");

    assert_eq!(msgs[2]["role"], "assistant");
    assert_eq!(msgs[2]["stop_reason"], "filtered");
    assert_eq!(msgs[2]["raw_stop_reason"], "[R_FILTERED]");
}

#[test]
fn project_message_json_scopes_stop_reason_and_role_to_top_level_message() {
    let flag = Arc::new(AtomicBool::new(true));
    let redact =
        |s: &str| s.replace("filtered", "[R_FILTERED]").replace("provider", "[R_PROVIDER]").replace("user", "[R_USER]");
    let proj = WireProjector::new(
        flag,
        Arc::new(|_| {}),
        Arc::new(redact),
        Arc::new(|b| b.to_vec()),
        Arc::new(|| Box::new(TestStream(Vec::new()))),
    );

    let mut msg = serde_json::json!({
        "role": "assistant",
        "stop_reason": "filtered",
        "error_data": { "stop_reason": "filtered" },
        "remote": {
            "stop_reason": "filtered",
            "items": [{ "type": "compaction", "stop_reason": "filtered" }]
        },
        "content": [
            { "type": "provider.ext", "stop_reason": "filtered", "role": "user" },
            {
                "type": "text",
                "text": "ok",
                "stop_reason": "filtered",
                "citations": [{ "url": "https://example.test", "stop_reason": "filtered" }]
            }
        ]
    });
    proj.project_message_json(&mut msg);

    assert_eq!(msg["role"], "assistant");
    assert_eq!(msg["stop_reason"], "filtered");
    assert_eq!(msg["error_data"]["stop_reason"], "[R_FILTERED]");
    assert_eq!(msg["remote"]["stop_reason"], "[R_FILTERED]");
    assert_eq!(msg["remote"]["items"][0]["type"], "compaction");
    assert_eq!(msg["remote"]["items"][0]["stop_reason"], "[R_FILTERED]");
    assert_eq!(msg["content"][0]["type"], "[R_PROVIDER].ext");
    assert_eq!(msg["content"][0]["stop_reason"], "[R_FILTERED]");
    assert_eq!(msg["content"][0]["role"], "[R_USER]");
    assert_eq!(msg["content"][1]["type"], "text");
    assert_eq!(msg["content"][1]["stop_reason"], "[R_FILTERED]");
    assert_eq!(msg["content"][1]["citations"][0]["stop_reason"], "[R_FILTERED]");
}
