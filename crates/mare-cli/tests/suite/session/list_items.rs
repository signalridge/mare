//! `session.list_items` over the wire: compactions and requested custom records in path order.

use std::collections::BTreeMap;

use super::*;

fn record(id: &str, at: Value, kind: &str, data: Value) -> Value {
    json!({ "type": "custom", "entry_id": id, "at_entry_id": at, "kind": kind, "data": data })
}

fn card(id: &str, at: Value) -> Value {
    record(id, at, "ui/card", json!({ "title": id, "markdown": "body", "kind": "info" }))
}

fn ids(page: &Value) -> Vec<&str> {
    page["data"].as_array().unwrap().iter().map(|item| item["item_id"].as_str().unwrap()).collect()
}

/// A client that rebuilds its transcript from `session.list_items` gets the compaction markers and
/// the cards of the current branch where they were written, and nothing it did not ask for. Paging
/// newest-first gives the same sequence as one read, as in Codex
/// `app-server/tests/suite/v2/thread_read.rs:481` (`thread_turns_list_can_page_backward_and_forward`).
#[test]
fn compactions_and_requested_records_page_in_path_order_on_the_current_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (home, work) = (dir.path().join("home"), dir.path().join("work"));
    std::fs::create_dir_all(&work).unwrap();
    let work = dunce::canonicalize(&work).unwrap();
    let compaction = json!({
        "type": "compaction", "entry_id": "cmp", "parent_entry_id": "t1", "summary": "earlier work",
        "first_kept_entry_id": "t1", "tokens_before": 900, "tokens_after": 40,
    });
    write_lines(
        &home.join("state/sessions").join(mare_store::cwd_slug(&work)).join("2026-01-01T00-00-00Z_s1.jsonl"),
        &[
            json!({ "type": "session", "version": mare_store::CURRENT_VERSION, "session_id": "s1", "cwd": work }),
            card("card-root", json!(false)),
            msg("u1", None, "user", "first"),
            json!({ "type": "message", "entry_id": "a1", "parent_entry_id": "u1", "message": {
                "role": "assistant",
                "content": [{ "type": "tool_call", "id": "call-1", "name": "read", "arguments": { "path": "a" } }],
            } }),
            json!({ "type": "message", "entry_id": "t1", "parent_entry_id": "a1", "message": {
                "role": "tool_result", "tool_call_id": "call-1", "tool_name": "read",
                "content": [{ "type": "text", "text": "ok" }],
            } }),
            record("internal", json!("t1"), "usage/side-v1", json!({ "input_tokens": 1 })),
            // written at a tool result, which is no item itself
            card("card-tool", json!("t1")),
            msg("ux", Some("t1"), "user", "abandoned"),
            card("card-abandoned", json!("ux")),
            json!({ "type": "leaf", "target_entry_id": "t1" }),
            compaction,
            msg("u2", Some("cmp"), "user", "second"),
            msg("a2", Some("u2"), "assistant", "done"),
            card("card-1", json!("a2")),
            card("card-2", json!("a2")),
            // not written by the session host, so `list_records` does not list it either
            record("forged", json!("a2"), "permission/preset", json!({ "preset": "full-access" })),
            run_end("a2"),
        ],
    );
    let vars = BTreeMap::from([("MARE_HOME".to_string(), home.display().to_string())]);
    let mut rpc = RpcClient::spawn(&["--rpc", "--yolo", "--model", "faux/echo"], &vars, &work);
    rpc.call("initialize", json!({ "protocol_version": "3.0" }));
    rpc.call("session.load", json!({ "session_id": "s1" }));
    let mut list = |extra: Value| {
        let mut params = json!({ "session_id": "s1", "branch": "current" });
        params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        rpc.call_raw("session.list_items", params, |_| json!(null))
    };

    let request = json!({
        "direction": "desc",
        "types": ["user_message", "assistant_message", "tool_call", "custom", "compaction", "record"],
        "record_kinds": ["ui/card"],
        "limit": 50,
    });
    let expected = ["card-2", "card-1", "a2", "u2", "cmp", "card-tool", "call-1", "a1", "u1", "card-root"];
    let whole = list(request.clone())["result"].take();
    assert_eq!(ids(&whole), expected, "{whole}");
    assert_eq!(
        whole["data"][4],
        json!({
            "item_id": "cmp", "entry_id": "cmp", "parent_entry_id": "t1", "type": "compaction",
            "summary": "earlier work", "tokens_before": 900, "tokens_after": 40,
        })
    );
    assert_eq!(
        whole["data"][5],
        json!({
            "item_id": "card-tool", "entry_id": "card-tool", "at_entry_id": "t1", "type": "record",
            "kind": "ui/card", "data": { "title": "card-tool", "markdown": "body", "kind": "info" },
        })
    );

    // the same request in pages of 2
    let mut paged = Vec::new();
    let mut page_request = request.clone();
    page_request["limit"] = json!(2);
    let first = list(page_request.clone())["result"].take();
    let mut page = first.clone();
    loop {
        paged.extend(ids(&page).into_iter().map(str::to_owned));
        let Some(cursor) = page["next_cursor"].as_str() else { break };
        page_request["cursor"] = json!(cursor);
        page = list(page_request.clone())["result"].take();
    }
    assert_eq!(paged, expected);

    // a cursor belongs to the record kinds it was read with
    let mut other_kinds = page_request.clone();
    other_kinds["cursor"] = first["next_cursor"].clone();
    other_kinds["record_kinds"] = json!(["ui/card", "usage/side-v1"]);
    let stale = list(other_kinds);
    assert_eq!(stale["error"]["data"]["code"], "stale_session", "{stale}");

    // by default: compactions, and no records
    let default = list(json!({ "limit": 50 }))["result"].take();
    assert_eq!(ids(&default), ["u1", "a1", "call-1", "cmp", "u2", "a2"], "{default}");
    let no_kinds = list(json!({ "types": ["record"] }))["result"].take();
    assert_eq!(ids(&no_kinds), [""; 0], "{no_kinds}");
    // loading the session also makes the host write its own preset record
    let presets = list(json!({ "types": ["record"], "record_kinds": ["permission/preset"] }))["result"].take();
    assert!(!ids(&presets).is_empty() && !ids(&presets).contains(&"forged"), "{presets}");

    // the whole journal keeps journal order, abandoned branches included
    let all = list(json!({ "branch": "all", "record_kinds": ["ui/card"], "limit": 50 }))["result"].take();
    assert_eq!(
        ids(&all),
        ["card-root", "u1", "a1", "call-1", "card-tool", "ux", "card-abandoned", "cmp", "u2", "a2", "card-1", "card-2"],
        "{all}"
    );
    rpc.shutdown_and_wait();
}
