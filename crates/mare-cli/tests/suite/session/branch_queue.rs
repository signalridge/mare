//! Input sent while `/tree` summarizes the branch being left: it is queued and runs on the new one.

use super::*;

fn msg(id: &str, parent: Option<&str>, role: &str, text: &str) -> Value {
    json!({ "type": "message", "entry_id": id, "parent_entry_id": parent,
            "message": { "role": role, "content": [{ "type": "text", "text": text }] } })
}

/// Run `/tree` back to "return here" with a summary, send a prompt while it summarizes (then Esc
/// when `esc`), and return the session entries once the queued turn has run.
async fn prompt_during_tree_summary(esc: bool) -> Vec<Value> {
    let env = TestEnv::new().await;
    let path = env.write_session(
        "2026-01-01T00-00-00_queue.jsonl",
        &[
            msg("u1", None, "user", "start"),
            msg("a1", Some("u1"), "assistant", "return here"),
            msg("u2", Some("a1"), "user", "new work"),
            msg("a2", Some("u2"), "assistant", &"abandoned answer ".repeat(600)),
        ],
    );
    let summary = json!({ "text": "new summary ".repeat(20), "delay_ms": if esc { 5000 } else { 300 } });
    let answer = json!({ "text": "queued answered" });
    let h = env.host().builtins(&["compact"]).faux(json!([summary, answer])).resume().build().await;
    expose(&h);
    fake_ui(&h).await;
    global(&h, "CM", h.service_table("commands").unwrap());
    global(&h, "K", h.service_table("compact").unwrap());
    exec(
        &h,
        r#"DONE = false
           mare.ui.select = function(o)
             if o.title:find("Session tree", 1, true) then
               for i, item in ipairs(o.items) do if item.label:find("return here", 1, true) then return i end end
             end
             return 2
           end
           mare.task.spawn(function() CM:run("/tree"); DONE = true end)"#,
    )
    .await;
    wait_until(WAIT_SECS, "the summary to start", || {
        let h = h.clone();
        async move { eval::<bool>(&h, "return K:busy() == true").await }
    })
    .await;
    let status: String = eval(&h, r#"return A:prompt("QUEUED-MSG").status"#).await;
    assert_eq!(status, "queued");
    if esc {
        h.kernel.emit_json("key/interrupt", json!({ "editor_empty": true })).await;
    }
    wait_until(WAIT_SECS, "/tree and the queued turn", || {
        let h = h.clone();
        async move {
            eval::<bool>(
                &h,
                r#"if not DONE or A:get().busy then return false end
                   local p = S:path_to()
                   return p[#p].type == "message" and p[#p].message.role == "assistant"
                     and p[#p].message.content[1].text == "queued answered""#,
            )
            .await
        }
    })
    .await;
    let notes = notices(&h).await;
    assert!(!notes.contains("Not moved"), "{notes}");
    h.shutdown().await;
    std::fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn queued_parent(entries: &[Value]) -> &str {
    let queued = entries.iter().find(|e| e["message"]["content"][0]["text"] == "QUEUED-MSG").unwrap();
    queued["parent_entry_id"].as_str().unwrap()
}

#[tokio::test]
async fn prompt_during_tree_summary_runs_on_the_new_branch() {
    local(async {
        let entries = prompt_during_tree_summary(false).await;
        let summary = entries.iter().find(|e| e["type"] == "branch_summary").unwrap();
        assert_eq!(summary["parent_entry_id"], "a1");
        assert_eq!(queued_parent(&entries), summary["entry_id"].as_str().unwrap());
    })
    .await
}

#[tokio::test]
async fn prompt_during_cancelled_tree_summary_runs_after_the_move() {
    local(async {
        let entries = prompt_during_tree_summary(true).await;
        assert!(entries.iter().all(|e| e["type"] != "branch_summary"));
        assert_eq!(queued_parent(&entries), "a1");
    })
    .await
}
