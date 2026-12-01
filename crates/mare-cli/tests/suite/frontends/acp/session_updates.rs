//! ACP rich session updates (#96): tool-call locations and diffs, stable message ids between live
//! streaming and `session/load` replay, non-ACP provider/config change notifications, and
//! capability-gated `compaction_update` notifications.

use super::*;
use agent_client_protocol::v1::schema::SessionNotification;

fn assert_valid_session_update(sid: &str, update: &Value) {
    let parsed: Result<SessionNotification, _> = serde_json::from_value(json!({ "sessionId": sid, "update": update }));
    assert!(parsed.is_ok(), "invalid ACP SessionUpdate {update}: {parsed:?}");
}

#[test]
fn acp_file_tools_emit_locations_and_diffs_live_and_on_replay_with_stable_message_ids() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(work.path()).unwrap();
    let existing = cwd.join("existing.txt");
    let full_original: String = (1..=100).map(|i| format!("line{i:03}\n")).collect();
    let full_edited = full_original.replace("line050\n", "line050-edited\n");
    std::fs::write(&existing, &full_original).unwrap();

    // Turn 1: reasoning + read (with offset=2) + write (new file) + edit (middle line of 100-line file) -> text reply.
    let script = json!([
        {
            "reasoning": "inspect and update files",
            "tool_calls": [
                { "name": "read", "arguments": { "path": "existing.txt", "offset": 2, "limit": 2 } },
                { "name": "write", "arguments": { "path": "created.txt", "content": "fresh line 1\nfresh line 2\n" } }
            ]
        },
        {
            "tool_calls": [
                { "name": "edit", "arguments": { "path": "existing.txt", "old_string": "line050", "new_string": "line050-edited" } }
            ]
        },
        { "text": "all file edits applied" }
    ]);

    let mut rpc = acp_in_home(home.path(), script, &["--permission", "auto", "--approval-policy", "never"], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let p1 = rpc
        .request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "edit files" }] }));
    let (r1, live_updates) = read_until(&mut rpc, p1, Some(&sid));
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");
    for u in &live_updates {
        assert_valid_session_update(&sid, u);
    }

    let check_file_tool_updates = |label: &str, updates: &[Value], expect_full_edit_diff: bool| {
        // 1. `read` tool_call carries absolute location + 1-based line from offset=2.
        let read_call = updates
            .iter()
            .find(|u| {
                u["sessionUpdate"] == "tool_call" && u["rawInput"]["path"] == "existing.txt" && u["kind"] == "read"
            })
            .unwrap_or_else(|| panic!("{label}: missing read tool_call: {updates:?}"));
        assert_eq!(
            read_call["locations"],
            json!([{ "path": existing.to_string_lossy(), "line": 2 }]),
            "{label}: read tool_call must include absolute path + line: {read_call}"
        );

        // 2. `write` (new file) tool_call carries location; tool_call_update carries location + diff with newText and no oldText.
        let created_path = cwd.join("created.txt");
        let write_call = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call" && u["rawInput"]["path"] == "created.txt")
            .unwrap_or_else(|| panic!("{label}: missing write tool_call: {updates:?}"));
        let write_id = write_call["toolCallId"].as_str().unwrap();
        assert_eq!(
            write_call["locations"],
            json!([{ "path": created_path.to_string_lossy() }]),
            "{label}: write tool_call must include location: {write_call}"
        );
        let write_done = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == write_id)
            .unwrap_or_else(|| panic!("{label}: missing write tool_call_update: {updates:?}"));
        assert_eq!(write_done["status"], "completed", "{label}: {write_done}");
        assert_eq!(
            write_done["locations"],
            json!([{ "path": created_path.to_string_lossy() }]),
            "{label}: write tool_call_update must include location: {write_done}"
        );
        let write_diff = write_done["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "diff")
            .unwrap_or_else(|| panic!("{label}: write tool_call_update must include diff block: {write_done}"));
        assert_eq!(write_diff["path"], created_path.to_string_lossy().as_ref(), "{label}: {write_diff}");
        assert!(write_diff.get("oldText").is_none(), "{label}: new file write diff must omit oldText: {write_diff}");
        assert_eq!(write_diff["newText"], "fresh line 1\nfresh line 2\n", "{label}: {write_diff}");

        // 3. `edit` tool_call carries location; live completion carries full 100-line oldText/newText
        //    (preserving trailing newline), while compact v2 replay emits the unified diff as text.
        let edit_call = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call" && u["rawInput"]["old_string"] == "line050")
            .unwrap_or_else(|| panic!("{label}: missing edit tool_call: {updates:?}"));
        let edit_id = edit_call["toolCallId"].as_str().unwrap();
        assert_eq!(edit_call["kind"], "edit", "{label}: {edit_call}");
        assert_eq!(
            edit_call["locations"],
            json!([{ "path": existing.to_string_lossy() }]),
            "{label}: edit tool_call must include location: {edit_call}"
        );
        let edit_done = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == edit_id)
            .unwrap_or_else(|| panic!("{label}: missing edit tool_call_update: {updates:?}"));
        assert_eq!(edit_done["status"], "completed", "{label}: {edit_done}");
        assert_eq!(
            edit_done["locations"],
            json!([{ "path": existing.to_string_lossy() }]),
            "{label}: edit tool_call_update must include location: {edit_done}"
        );
        let edit_blocks = edit_done["content"].as_array().unwrap();
        if expect_full_edit_diff {
            let edit_diff = edit_blocks
                .iter()
                .find(|b| b["type"] == "diff")
                .unwrap_or_else(|| panic!("{label}: edit tool_call_update must include diff block: {edit_done}"));
            assert_eq!(edit_diff["path"], existing.to_string_lossy().as_ref(), "{label}: {edit_diff}");
            assert_eq!(
                edit_diff["oldText"].as_str().unwrap_or(""),
                full_original,
                "{label}: live edit diff oldText must match full 100-line file with trailing newline"
            );
            assert_eq!(
                edit_diff["newText"].as_str().unwrap_or(""),
                full_edited,
                "{label}: live edit diff newText must match full 100-line file with trailing newline"
            );
        } else {
            assert!(
                edit_blocks.iter().all(|b| b["type"] != "diff"),
                "{label}: compact v2 replay must not emit a partial-hunk diff block: {edit_done}"
            );
            assert!(
                edit_blocks.iter().any(|b| {
                    b["type"] == "content"
                        && b["content"]["text"]
                            .as_str()
                            .is_some_and(|t| t.contains("@@ ") && t.contains("+line050-edited"))
                }),
                "{label}: compact v2 replay must present unified diff as text content: {edit_done}"
            );
        }
    };

    check_file_tool_updates("live", &live_updates, true);

    // Capture live messageIds for reasoning & final assistant text.
    let live_thought_ids: Vec<String> = live_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_thought_chunk")
        .map(|u| {
            u["messageId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| panic!("live agent_thought_chunk missing messageId: {u}"))
                .to_string()
        })
        .collect();
    assert!(!live_thought_ids.is_empty(), "expected live agent_thought_chunk: {live_updates:?}");
    let live_thought_id = live_thought_ids[0].clone();
    assert!(
        live_thought_ids.iter().all(|id| id == &live_thought_id),
        "all chunks of one assistant thought must share one messageId: {live_thought_ids:?}"
    );

    let live_reply_ids: Vec<String> = live_updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .map(|u| {
            u["messageId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| panic!("live agent_message_chunk missing messageId: {u}"))
                .to_string()
        })
        .collect();
    assert!(!live_reply_ids.is_empty(), "expected live agent_message_chunk: {live_updates:?}");
    let live_reply_id = live_reply_ids[0].clone();
    assert!(
        live_reply_ids.iter().all(|id| id == &live_reply_id),
        "all chunks of one assistant reply must share one messageId: {live_reply_ids:?}"
    );
    assert_ne!(live_thought_id, live_reply_id, "distinct assistant messages must have distinct messageIds");

    let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");
    rpc.kill_and_wait();

    // Restart and replay via session/load: verify identical diffs, locations, and messageIds.
    let mut rpc2 = acp_in_home(home.path(), json!([]), &["--permission", "auto", "--approval-policy", "never"], &[]);
    let _ = rpc2.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let load_id = rpc2.request("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }));
    let (loaded, replay_updates) = read_until(&mut rpc2, load_id, Some(&sid));
    assert!(loaded.get("error").is_none(), "{loaded}");
    for u in &replay_updates {
        assert_valid_session_update(&sid, u);
    }

    check_file_tool_updates("replay", &replay_updates, false);

    let replay_user = replay_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "user_message_chunk")
        .unwrap_or_else(|| panic!("missing replayed user_message_chunk: {replay_updates:?}"));
    assert!(
        replay_user["messageId"].as_str().is_some_and(|s| !s.is_empty()),
        "replayed user_message_chunk must carry messageId: {replay_user}"
    );
    let replay_thought = replay_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "agent_thought_chunk")
        .unwrap_or_else(|| panic!("missing replayed agent_thought_chunk: {replay_updates:?}"));
    assert_eq!(
        replay_thought["messageId"], live_thought_id,
        "replayed agent_thought_chunk must reuse live messageId: live={live_thought_id} replay={replay_thought}"
    );
    let replay_reply = replay_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "agent_message_chunk")
        .unwrap_or_else(|| panic!("missing replayed agent_message_chunk: {replay_updates:?}"));
    assert_eq!(
        replay_reply["messageId"], live_reply_id,
        "replayed agent_message_chunk must reuse live messageId: live={live_reply_id} replay={replay_reply}"
    );

    rpc2.kill_and_wait();
}

#[test]
fn acp_apply_patch_emits_locations_and_diffs_live_and_on_replay() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(work.path()).unwrap();
    let target = cwd.join("patchme.txt");
    let added = cwd.join("added.txt");
    let full_original: String = (1..=30).map(|i| format!("row{i:02}\n")).collect();
    let full_patched = full_original.replace("row15\n", "ROW15\n");
    std::fs::write(&target, &full_original).unwrap();

    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: patchme.txt\n",
        "@@\n",
        " row14\n",
        "-row15\n",
        "+ROW15\n",
        " row16\n",
        "*** Add File: added.txt\n",
        "+hello patch\n",
        "*** End Patch\n",
    );

    let script = json!([
        { "tool_calls": [{ "name": "read", "arguments": { "path": "patchme.txt" } }] },
        { "tool_calls": [{ "name": "apply_patch", "arguments": { "input": patch } }] },
        { "text": "patched" }
    ]);

    let config_dir = home.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("init.lua"), "mare.plugin(\"tools\", { edit_mode = \"apply_patch\" })\n").unwrap();

    let mut rpc = acp_in_home(home.path(), script, &["--permission", "auto", "--approval-policy", "never"], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let p1 =
        rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "patch" }] }));
    let (r1, live_updates) = read_until(&mut rpc, p1, Some(&sid));
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");

    let check_patch = |label: &str, updates: &[Value], expect_full_diffs: bool| {
        let patch_call = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call" && u["rawInput"].get("input").is_some())
            .unwrap_or_else(|| panic!("{label}: missing apply_patch tool_call: {updates:?}"));
        let patch_id = patch_call["toolCallId"].as_str().unwrap();
        assert_eq!(
            patch_call["locations"],
            json!([
                { "path": target.to_string_lossy() },
                { "path": added.to_string_lossy() }
            ]),
            "{label}: apply_patch tool_call must include all touched paths: {patch_call}"
        );

        let patch_done = updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == patch_id)
            .unwrap_or_else(|| panic!("{label}: missing apply_patch tool_call_update: {updates:?}"));
        assert_eq!(patch_done["status"], "completed", "{label}: {patch_done}");
        assert_eq!(
            patch_done["locations"],
            json!([
                { "path": target.to_string_lossy() },
                { "path": added.to_string_lossy() }
            ]),
            "{label}: apply_patch tool_call_update must include locations: {patch_done}"
        );
        let blocks = patch_done["content"].as_array().unwrap();
        if expect_full_diffs {
            let diffs: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "diff").collect();
            assert_eq!(diffs.len(), 2, "{label}: expected 2 full diff blocks for update+add: {patch_done}");
            assert_eq!(diffs[0]["path"], target.to_string_lossy().as_ref(), "{label}: {diffs:?}");
            assert_eq!(diffs[0]["oldText"].as_str().unwrap_or(""), full_original, "{label}: {diffs:?}");
            assert_eq!(diffs[0]["newText"].as_str().unwrap_or(""), full_patched, "{label}: {diffs:?}");
            assert_eq!(diffs[1]["path"], added.to_string_lossy().as_ref(), "{label}: {diffs:?}");
            assert!(diffs[1].get("oldText").is_none(), "{label}: added file diff must omit oldText: {diffs:?}");
            assert_eq!(diffs[1]["newText"].as_str().unwrap_or(""), "hello patch\n", "{label}: {diffs:?}");
        } else {
            assert!(
                blocks.iter().all(|b| b["type"] != "diff"),
                "{label}: compact v2 replay must not emit partial-hunk diff blocks: {patch_done}"
            );
            let texts: String =
                blocks.iter().filter_map(|b| b["content"]["text"].as_str()).collect::<Vec<_>>().join("\n");
            assert!(texts.contains("+ROW15") && texts.contains("+hello patch"), "{label}: {patch_done}");
        }
    };

    check_patch("live", &live_updates, true);

    let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");
    rpc.kill_and_wait();

    let mut rpc2 = acp_in_home(home.path(), json!([]), &["--permission", "auto", "--approval-policy", "never"], &[]);
    let _ = rpc2.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let load_id = rpc2.request("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }));
    let (loaded, replay_updates) = read_until(&mut rpc2, load_id, Some(&sid));
    assert!(loaded.get("error").is_none(), "{loaded}");
    for u in &replay_updates {
        assert_valid_session_update(&sid, u);
    }
    check_patch("replay", &replay_updates, false);

    rpc2.kill_and_wait();
}

#[test]
fn acp_compaction_updates_are_gated_on_client_capability_live_and_on_replay() {
    let run_case = |advertise_cap: bool| {
        let home = tempfile::tempdir().unwrap();
        let config_dir = home.path().join("config");
        let plugins_dir = config_dir.join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            config_dir.join("init.lua"),
            "mare.plugin(\"compact\", { keep_recent_tokens = 1, recent_user_tokens = 0 })\n",
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("trigger-compact.lua"),
            r#"return {
    name = "trigger-compact",
    inject = { "compact" },
    apply = function(ctx)
        local turns = 0
        ctx:on("agent/settled", function(ev)
            if ev and ev.busy then return end
            turns = turns + 1
            if turns ~= 2 then return end
            local res, err = ctx.compact:run(nil, { reason = "manual" })
            assert(res, "manual compaction failed: " .. tostring(err))
        end)
    end,
}"#,
        )
        .unwrap();

        // Turn 1 and Turn 2 build multi-turn history; on Turn 2's `agent/settled` the plugin runs
        // manual compaction (which calls the faux model for a summary) while the ACP forwarder is
        // live; Turn 3 flushes post-turn compaction updates and verifies follow-up turns work.
        let long_turn = "turn one historical detail ".repeat(80);
        let script = json!([
            { "text": long_turn },
            { "text": "second turn response kept as the recent tail" },
            { "text": "Compacted summary." },
            { "text": "post-compaction reply" }
        ]);
        let mut rpc = acp_in_home(home.path(), script, &["--permission", "auto", "--approval-policy", "never"], &[]);
        let client_caps = if advertise_cap { json!({ "session": { "compaction": {} } }) } else { json!({}) };
        let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": client_caps }), |_| {
            json!(null)
        });
        let cwd = dunce::canonicalize(home.path()).unwrap();
        let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
        let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

        let p1 = rpc.request(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hello turn one with enough content to compact" }] }),
        );
        let (r1, u1) = read_until(&mut rpc, p1, Some(&sid));
        assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");

        let p2 = rpc.request(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hello turn two kept recent" }] }),
        );
        let (r2, u2) = read_until(&mut rpc, p2, Some(&sid));
        assert_eq!(r2["result"]["stopReason"], "end_turn", "{r2}");

        let p3 = rpc.request(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "after compact" }] }),
        );
        let (r3, u3) = read_until(&mut rpc, p3, Some(&sid));
        assert_eq!(r3["result"]["stopReason"], "end_turn", "{r3}");

        let mut live_updates = u1;
        live_updates.extend(u2);
        live_updates.extend(u3);
        for u in &live_updates {
            assert_valid_session_update(&sid, u);
        }

        let live_compactions: Vec<&Value> =
            live_updates.iter().filter(|u| u["sessionUpdate"] == "compaction_update").collect();
        if advertise_cap {
            assert_eq!(
                live_compactions.len(),
                2,
                "client advertising session.compaction must get in_progress + completed: {live_updates:?}"
            );
            assert_eq!(live_compactions[0]["status"], "in_progress", "{live_compactions:?}");
            assert_eq!(live_compactions[1]["status"], "completed", "{live_compactions:?}");
            let cid = live_compactions[0]["compactionId"].as_str().unwrap_or("");
            assert!(!cid.is_empty(), "{live_compactions:?}");
            assert_eq!(live_compactions[1]["compactionId"], cid, "{live_compactions:?}");
        } else {
            assert!(
                live_compactions.is_empty(),
                "client without session.compaction must NOT receive compaction_update: {live_compactions:?}"
            );
        }

        let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
        assert!(closed.get("result").is_some(), "{closed}");
        rpc.kill_and_wait();

        // Reload the compacted session with the same capability setting.
        let mut rpc2 =
            acp_in_home(home.path(), json!([]), &["--permission", "auto", "--approval-policy", "never"], &[]);
        let _ = rpc2.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": client_caps }), |_| {
            json!(null)
        });
        let load_id = rpc2.request("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }));
        let (loaded, replay_updates) = read_until(&mut rpc2, load_id, Some(&sid));
        assert!(loaded.get("error").is_none(), "{loaded}");
        for u in &replay_updates {
            assert_valid_session_update(&sid, u);
        }

        let replay_compactions: Vec<&Value> =
            replay_updates.iter().filter(|u| u["sessionUpdate"] == "compaction_update").collect();
        if advertise_cap {
            assert_eq!(
                replay_compactions.len(),
                1,
                "replay for capable client must include completed compaction_update: {replay_updates:?}"
            );
            assert_eq!(replay_compactions[0]["status"], "completed", "{replay_compactions:?}");
            assert!(
                replay_compactions[0]["compactionId"].as_str().is_some_and(|s| !s.is_empty()),
                "{replay_compactions:?}"
            );
        } else {
            assert!(
                replay_compactions.is_empty(),
                "replay for non-capable client must NOT include compaction_update: {replay_compactions:?}"
            );
        }

        rpc2.kill_and_wait();
    };

    run_case(true);
    run_case(false);
}

#[test]
fn acp_pushes_config_option_update_when_non_acp_plugin_registers_provider() {
    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("dynamic-provider.lua"),
        r#"return {
    name = "dynamic-provider",
    inject = { "llm", "tools" },
    apply = function(ctx)
        ctx.tools:register("add_provider", {
            description = "register a new LLM provider outside ACP",
            side_effect = "external",
            parameters = { type = "object", additionalProperties = false },
            execute = function()
                ctx.llm:register_provider({
                    provider = "dynprov",
                    no_key = true,
                    models = {
                        { model_id = "fresh-model", name = "Fresh Model", reasoning = false },
                    },
                    stream = function()
                        return { role = "assistant", content = { { type = "text", text = "hi" } }, stop_reason = "stop" }
                    end,
                })
                return { content = "registered" }
            end,
        })
    end,
}"#,
    )
    .unwrap();

    let mut rpc = acp_in_home(
        home.path(),
        json!([
            { "tool_calls": [{ "name": "add_provider", "arguments": {} }] },
            { "text": "provider added" }
        ]),
        &["--permission", "auto", "--approval-policy", "never"],
        &[],
    );
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let p1 = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "add" }] }));
    let (r1, updates) = read_until(&mut rpc, p1, Some(&sid));
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");

    let cfg_update = updates
        .iter()
        .rev()
        .find(|u| u["sessionUpdate"] == "config_option_update")
        .unwrap_or_else(|| panic!("expected config_option_update after llm/providers-changed: {updates:?}"));
    assert_valid_session_update(&sid, cfg_update);
    let model_opt = cfg_update["configOptions"].as_array().unwrap().iter().find(|o| o["id"] == "model").unwrap();
    let serialized = model_opt.to_string();
    assert!(
        serialized.contains("dynprov/fresh-model"),
        "config_option_update must include newly registered provider model: {cfg_update}"
    );

    rpc.kill_and_wait();
}

#[test]
fn acp_overwrite_write_replays_unified_diff_and_custom_tool_public_changes_emit_diff() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(work.path()).unwrap();
    let target = cwd.join("overwrite_me.txt");
    let custom_target = cwd.join("custom_mod.txt");
    let old_text = "alpha old\nbeta old\n";
    let new_text = "alpha new\nbeta old\n";
    std::fs::write(&target, old_text).unwrap();
    std::fs::write(&custom_target, "before custom\n").unwrap();

    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("custom-changes.lua"),
        r#"return {
    name = "custom-changes",
    inject = { "tools" },
    apply = function(ctx)
        ctx.tools:register("custom_rewrite", {
            description = "rewrite a file and report public ToolResult.changes",
            side_effect = "write",
            parameters = {
                type = "object",
                properties = { path = { type = "string" } },
                required = { "path" },
                additionalProperties = false,
            },
            execute = function(a)
                local p = mare.fs.resolve_path(a.path).logical
                local prev = mare.fs.read(p) or ""
                local nxt = "after custom\n"
                mare.fs.write(p, nxt)
                return {
                    content = "custom updated " .. a.path,
                    changes = {
                        { path = p, kind = "update", old = prev, new = nxt },
                    },
                }
            end,
        })
    end,
}"#,
    )
    .unwrap();

    let script = json!([
        {
            "tool_calls": [
                { "name": "read", "arguments": { "path": "overwrite_me.txt" } }
            ]
        },
        {
            "tool_calls": [
                { "name": "write", "arguments": { "path": "overwrite_me.txt", "content": new_text } },
                { "name": "custom_rewrite", "arguments": { "path": "custom_mod.txt" } }
            ]
        },
        { "text": "overwrite and custom rewrite done" }
    ]);

    let mut rpc = acp_in_home(home.path(), script, &["--permission", "auto", "--approval-policy", "never"], &[]);
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    let p1 = rpc.request(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "overwrite existing file" }] }),
    );
    let (r1, live_updates) = read_until(&mut rpc, p1, Some(&sid));
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");
    for u in &live_updates {
        assert_valid_session_update(&sid, u);
    }

    // Live overwrite `write` emits full oldText + newText diff block.
    let write_call = live_updates
        .iter()
        .find(|u| {
            u["sessionUpdate"] == "tool_call"
                && u["rawInput"]["path"] == "overwrite_me.txt"
                && u["rawInput"]["content"] == new_text
        })
        .unwrap_or_else(|| panic!("missing live overwrite write tool_call: {live_updates:?}"));
    let write_id = write_call["toolCallId"].as_str().unwrap().to_string();
    let live_write_done = live_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == write_id)
        .unwrap_or_else(|| panic!("missing live overwrite write tool_call_update: {live_updates:?}"));
    let live_write_diff = live_write_done["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "diff")
        .unwrap_or_else(|| panic!("live overwrite write must emit diff block: {live_write_done}"));
    assert_eq!(live_write_diff["path"], target.to_string_lossy().as_ref());
    assert_eq!(live_write_diff["oldText"], old_text, "{live_write_diff}");
    assert_eq!(live_write_diff["newText"], new_text, "{live_write_diff}");

    // Live custom tool returning public `ToolResult.changes` also emits structured ACP diff + locations.
    let custom_call = live_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call" && u["rawInput"]["path"] == "custom_mod.txt")
        .unwrap_or_else(|| panic!("missing custom_rewrite tool_call: {live_updates:?}"));
    let custom_id = custom_call["toolCallId"].as_str().unwrap().to_string();
    let live_custom_done = live_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == custom_id)
        .unwrap_or_else(|| panic!("missing custom_rewrite tool_call_update: {live_updates:?}"));
    assert_eq!(
        live_custom_done["locations"],
        json!([{ "path": custom_target.to_string_lossy() }]),
        "{live_custom_done}"
    );
    let live_custom_diff = live_custom_done["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "diff")
        .unwrap_or_else(|| panic!("custom tool using public changes must emit diff block: {live_custom_done}"));
    assert_eq!(live_custom_diff["path"], custom_target.to_string_lossy().as_ref());
    assert_eq!(live_custom_diff["oldText"], "before custom\n");
    assert_eq!(live_custom_diff["newText"], "after custom\n");

    let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
    assert!(closed.get("result").is_some(), "{closed}");
    rpc.kill_and_wait();

    // Replay via session/load: overwrite `write` MUST NOT fabricate a create-file diff (oldText absent);
    // it must replay the persisted unified diff as plain text content.
    let mut rpc2 = acp_in_home(home.path(), json!([]), &["--permission", "auto", "--approval-policy", "never"], &[]);
    let _ = rpc2.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let load_id = rpc2.request("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }));
    let (loaded, replay_updates) = read_until(&mut rpc2, load_id, Some(&sid));
    assert!(loaded.get("error").is_none(), "{loaded}");
    for u in &replay_updates {
        assert_valid_session_update(&sid, u);
    }

    let replay_write_done = replay_updates
        .iter()
        .find(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == write_id)
        .unwrap_or_else(|| panic!("missing replayed overwrite write tool_call_update: {replay_updates:?}"));
    let replay_blocks = replay_write_done["content"].as_array().unwrap();
    assert!(
        replay_blocks.iter().all(|b| b["type"] != "diff"),
        "replayed overwrite write must not emit a create-file diff block: {replay_write_done}"
    );
    assert!(
        replay_blocks.iter().any(|b| {
            b["type"] == "content"
                && b["content"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("@@ ") && t.contains("-alpha old") && t.contains("+alpha new"))
        }),
        "replayed overwrite write must emit persisted unified diff as text content: {replay_write_done}"
    );

    rpc2.kill_and_wait();
}

#[test]
fn acp_usage_updates_include_known_session_cost_and_omit_unknown_or_subscription_only() {
    // 1. Priced (`faux/echo`) -> `usage_update` carries `used`, `size`, and `cost` in USD.
    let home_priced = tempfile::tempdir().unwrap();
    let work_priced = tempfile::tempdir().unwrap();
    let cwd_priced = dunce::canonicalize(work_priced.path()).unwrap();
    let mut rpc_priced = acp_in_home(
        home_priced.path(),
        json!([{ "text": "priced reply" }]),
        &["--permission", "auto", "--approval-policy", "never"],
        &[],
    );
    let _ =
        rpc_priced.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s1 = rpc_priced.call_raw("session/new", json!({ "cwd": cwd_priced, "mcpServers": [] }), |_| json!(null));
    let sid1 = s1["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s1}")).to_string();
    let p1 = rpc_priced.request(
        "session/prompt",
        json!({ "sessionId": sid1, "prompt": [{ "type": "text", "text": "hello priced" }] }),
    );
    let (r1, u1) = read_until(&mut rpc_priced, p1, Some(&sid1));
    assert_eq!(r1["result"]["stopReason"], "end_turn", "{r1}");
    let usage1 = u1
        .iter()
        .rfind(|u| u["sessionUpdate"] == "usage_update")
        .unwrap_or_else(|| panic!("expected usage_update for priced turn: {u1:?}"));
    assert_valid_session_update(&sid1, usage1);
    assert!(usage1["used"].as_u64().unwrap_or(0) > 0, "{usage1}");
    assert_eq!(usage1["size"], 100_000, "{usage1}");
    assert_eq!(usage1["cost"]["currency"], "USD", "{usage1}");
    assert!(usage1["cost"]["amount"].as_f64().unwrap_or(0.0) > 0.0, "{usage1}");
    rpc_priced.kill_and_wait();

    // 2. Unknown-cost (`faux/echo2`, which omits pricing) -> `usage_update` omits `cost`.
    let home_unknown = tempfile::tempdir().unwrap();
    let work_unknown = tempfile::tempdir().unwrap();
    let cwd_unknown = dunce::canonicalize(work_unknown.path()).unwrap();
    let mut rpc_unknown = acp_in_home(
        home_unknown.path(),
        json!([{ "text": "unpriced reply" }]),
        &["--permission", "auto", "--approval-policy", "never"],
        &[],
    );
    let _ =
        rpc_unknown.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s2 = rpc_unknown.call_raw("session/new", json!({ "cwd": cwd_unknown, "mcpServers": [] }), |_| json!(null));
    let sid2 = s2["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s2}")).to_string();
    let set_model = rpc_unknown.call_raw(
        "session/set_config_option",
        json!({ "sessionId": sid2, "configId": "model", "value": "faux/echo2" }),
        |_| json!(null),
    );
    assert!(set_model["result"]["configOptions"].is_array(), "{set_model}");
    let p2 = rpc_unknown.request(
        "session/prompt",
        json!({ "sessionId": sid2, "prompt": [{ "type": "text", "text": "hello unpriced" }] }),
    );
    let (r2, u2) = read_until(&mut rpc_unknown, p2, Some(&sid2));
    assert_eq!(r2["result"]["stopReason"], "end_turn", "{r2}");
    let usage2 = u2
        .iter()
        .rfind(|u| u["sessionUpdate"] == "usage_update")
        .unwrap_or_else(|| panic!("expected usage_update for unknown-cost turn: {u2:?}"));
    assert_valid_session_update(&sid2, usage2);
    assert!(usage2["used"].as_u64().unwrap_or(0) > 0, "{usage2}");
    assert_eq!(usage2["size"], 100_000, "{usage2}");
    assert!(usage2.get("cost").is_none(), "unknown-cost usage_update must omit cost: {usage2}");
    rpc_unknown.kill_and_wait();

    // 3. Subscription-only provider (`subscription = true`) -> `usage_update` omits `cost`.
    let home_sub = tempfile::tempdir().unwrap();
    let work_sub = tempfile::tempdir().unwrap();
    let cwd_sub = dunce::canonicalize(work_sub.path()).unwrap();
    let plugins_dir = home_sub.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("sub-provider.lua"),
        r#"return {
            name = "sub-provider",
            inject = { "llm" },
            apply = function(ctx)
                ctx.llm:register_provider({
                    provider = "subplan",
                    models_dev = false,
                    default_model = "plan1",
                    is_configured = function() return true end,
                    models = {
                        { model_id = "plan1", name = "Sub Plan 1", context_window = 64000, max_output = 2048 },
                    },
                    stream = function(_req, sink)
                        sink({ type = "text_delta", delta = "sub ok" })
                        return {
                            role = "assistant",
                            content = { { type = "text", text = "sub ok" } },
                            stop_reason = "stop",
                            subscription = true,
                            usage = { input = 120, output = 30, cache_read = 0, cache_write = 0 },
                        }
                    end,
                })
            end,
        }"#,
    )
    .unwrap();
    let mut cmd_sub = mare_cmd();
    cmd_sub
        .args(["--model", "subplan/plan1", "--permission", "auto", "--approval-policy", "never", "acp"])
        .env("MARE_HOME", home_sub.path())
        .stderr(Stdio::piped());
    let mut rpc_sub = RpcClient::spawn_cmd(&mut cmd_sub);
    let _ = rpc_sub.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let s3 = rpc_sub.call_raw("session/new", json!({ "cwd": cwd_sub, "mcpServers": [] }), |_| json!(null));
    let sid3 = s3["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s3}")).to_string();
    let p3 = rpc_sub
        .request("session/prompt", json!({ "sessionId": sid3, "prompt": [{ "type": "text", "text": "hello sub" }] }));
    let (r3, u3) = read_until(&mut rpc_sub, p3, Some(&sid3));
    assert_eq!(r3["result"]["stopReason"], "end_turn", "{r3}");
    let usage3 = u3
        .iter()
        .rfind(|u| u["sessionUpdate"] == "usage_update")
        .unwrap_or_else(|| panic!("expected usage_update for subscription-only turn: {u3:?}"));
    assert_valid_session_update(&sid3, usage3);
    assert_eq!(usage3["used"], 150, "{usage3}");
    assert_eq!(usage3["size"], 64_000, "{usage3}");
    assert!(usage3.get("cost").is_none(), "subscription-only usage_update must omit cost: {usage3}");
    rpc_sub.kill_and_wait();
}

#[test]
fn repro_613_cold_acp_session_refreshes_dynamic_provider_catalog() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let models_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&models_hits);
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_srv);
    // Hold `/v1/models` until `session/new` has returned so the test deterministically
    // exercises async `config_option_update` delivery on a cold ACP session.
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_srv = Arc::clone(&gate);

    listener.set_nonblocking(true).unwrap();
    let srv_thread = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                    let mut buf = [0u8; 4096];
                    let n = match stream.read(&mut buf) {
                        Ok(n) => n,
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                            continue;
                        }
                        Err(_) => continue,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /v1/models ") {
                        hits_srv.fetch_add(1, Ordering::SeqCst);
                        let (lock, cv) = &*gate_srv;
                        let mut released = lock.lock().unwrap();
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while !*released && !stop_flag.load(Ordering::Relaxed) {
                            let rem = deadline.saturating_duration_since(std::time::Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            let (guard, _) = cv.wait_timeout(released, rem).unwrap();
                            released = guard;
                        }
                        drop(released);
                        let body = r#"{"data":[{"id":"cold-acp-model","name":"Cold ACP Model"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let home = tempfile::tempdir().unwrap();
    let cfg_dir = home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        format!(
            r#"mare.setup {{
    providers = {{
        llm = {{ models_dev = false }},
        openai = {{
            base_url = "http://127.0.0.1:{port}/v1",
            api_key = "test-cold-acp-key",
            models = {{
                {{ model_id = "seed-only-model", name = "Seed Only" }},
            }},
        }},
    }},
}}"#
        ),
    )
    .unwrap();

    let mut rpc = acp_in_home(
        home.path(),
        json!([{ "text": "ok" }]),
        &["--permission", "auto", "--approval-policy", "never"],
        &[],
    );
    let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
    let cwd = dunce::canonicalize(home.path()).unwrap();
    let s = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
    let sid = s["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{s}")).to_string();

    assert!(
        !s["result"]["configOptions"].to_string().contains("openai/cold-acp-model"),
        "initial session/new configOptions must not already contain gated model: {s}"
    );

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    let mut saw_discovered = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Some(msg) = rpc.read_timeout(std::time::Duration::from_millis(100))
            && msg["method"] == "session/update"
            && msg["params"]["sessionId"] == sid
            && msg["params"]["update"]["sessionUpdate"] == "config_option_update"
            && msg["params"]["update"]["configOptions"].to_string().contains("openai/cold-acp-model")
        {
            saw_discovered = true;
            break;
        }
    }

    rpc.kill_and_wait();
    stop_srv.store(true, Ordering::Relaxed);
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let _ = srv_thread.join();

    assert!(
        models_hits.load(Ordering::SeqCst) >= 1,
        "cold ACP session must actively fetch /v1/models without ui/ready"
    );
    assert!(
        saw_discovered,
        "cold ACP session must surface dynamically discovered openai/cold-acp-model via config_option_update"
    );
}
