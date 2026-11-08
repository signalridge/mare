//! Session persistence: the JSONL tree (branch / fork), resume (ancestry across compactions,
//! interrupted turns, crash recovery), the persistence barrier, and sub-sessions
//! (pi agent-session-branching / tree-navigation, Codex compact_resume_fork).

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn set_leaf_branches_in_place_and_fork_copies_the_path() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        h.prompt("one", json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        expose(&h);
        // branch from before "two": move the leaf to the first answer
        let n: i64 =
            eval(&h, "local path = S:path_to(nil, nil); S:set_leaf(nil, path[2].id); return #A:messages(nil)").await;
        assert_eq!(n, 2, "context rebuilt from the chosen branch point");
        h.prompt("three", json!({})).await.unwrap();
        let (users, path_len, file): (i64, i64, String) = eval(
            &h,
            r#"local users = 0
               for _, e in ipairs(S:entries(nil)) do
                 if e.type == "message" and e.message.role == "user" then users = users + 1 end
               end
               return users, #S:path_to(nil, nil), S:info(nil).path"#,
        )
        .await;
        assert_eq!(users, 3, "both branches are kept in the tree");
        assert_eq!(path_len, 4, "current path: one, answer, three, answer");
        let (forked, msgs): (String, i64) = eval(
            &h,
            "local path = S:path_to(nil, nil); S:fork(nil, path[3].id); return S:info(nil).path, #A:messages(nil)",
        )
        .await;
        assert_ne!(forked, file);
        assert_eq!(msgs, 2, "the fork holds only the path before the fork point");
        assert!(std::path::Path::new(&forked).exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn every_entry_is_written_exactly_once() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        h.prompt("one", json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        expose(&h);
        let path: String = eval(&h, "return S:info(nil).path").await;
        h.shutdown().await;
        let ids: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| v["id"].as_str().map(str::to_string))
            .collect();
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(ids.len(), uniq.len(), "duplicate entries: {ids:?}");
    })
    .await
}

#[tokio::test]
async fn resume_keeps_branch_ancestry_across_another_branchs_compaction() {
    local(async {
        let env = TestEnv::new().await;
        // branch A: u1 a1 u2 a2 + compaction (keeps u2); back to a1, new branch u3 a3
        env.write_session(
            "2026-01-01T00-00-00_test.jsonl",
            &[
                msg("u1", None, "user", "original task"),
                msg("a1", Some("u1"), "assistant", "ack"),
                msg("u2", Some("a1"), "user", "branch A"),
                msg("a2", Some("u2"), "assistant", "on A"),
                json!({ "type": "compaction", "id": "c1", "parent": "a2", "summary": "A summary", "first_kept": "u2" }),
                json!({ "type": "leaf", "target": "a1" }),
                msg("u3", Some("a1"), "user", "branch B"),
                msg("a3", Some("u3"), "assistant", "on B"),
            ],
        );
        let h = env.host().resume().build().await;
        let st = h.state().await;
        assert_eq!(st["message_count"], 4, "u1 a1 u3 a3 must survive: {st}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn interrupted_turn_continues_without_a_new_prompt() {
    local(async {
        let env = TestEnv::new().await;
        env.write_session("2026-01-01T00-00-00_test.jsonl", &[msg("u1", None, "user", "do the thing")]);
        let h = env.host().resume().build().await;
        assert_eq!(h.state().await["message_count"], 1);
        let res = h.continue_turn().await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        assert_eq!(h.state().await["message_count"], 2, "continue adds the answer, no new user message");
        assert_eq!(h.continue_turn().await.unwrap()["error"], "nothing to continue");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn crash_mid_tool_resumes_as_outcome_unknown_not_replayed() {
    local(async {
        let env = TestEnv::new().await;
        let call = |id: &str, name: &str| json!({ "type": "tool_call", "id": id, "name": name, "arguments": {} });
        env.write_session(
            "2026-01-01T00-00-00_crash.jsonl",
            &[
                msg("u1", None, "user", "deploy"),
                json!({ "type": "message", "id": "a1", "parent": "u1",
                        "message": { "role": "assistant", "content": [call("c1", "bash"), call("c2", "read")] } }),
                json!({ "type": "tool_state", "call_id": "c1", "name": "bash", "state": "started",
                        "side_effect": "external", "idempotent": false }),
                json!({ "type": "tool_state", "call_id": "c2", "name": "read", "state": "started",
                        "side_effect": "read", "idempotent": true }),
            ],
        );
        let h = env.host().resume().build().await;
        expose(&h);
        exec(&h, r#"C:on("request/build", function(req) SEEN = mare.json.encode(req.messages) end)"#).await;
        h.prompt("what happened?", json!({})).await.unwrap();
        let seen: String = eval(&h, "return SEEN").await;
        assert!(seen.contains("outcome_unknown: this call may or may not have completed"), "{seen}");
        assert!(seen.contains("interrupted: this call did not finish"), "{seen}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn failed_session_write_blocks_side_effecting_tools() {
    local(async {
        let env = TestEnv::new().await;
        // a regular file where the sessions dir belongs: every session write fails (also as root)
        std::fs::create_dir_all(env.home.path().join("state")).unwrap();
        std::fs::write(env.home.path().join("state/sessions"), "").unwrap();
        let marker = env.cwd.join("tool-ran");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {}", marker.display()) } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).build().await;
        let res = h.prompt("touch it", json!({})).await.unwrap();
        assert!(res["error"].as_str().unwrap_or("").contains("session write failed"), "{res}");
        assert!(!marker.exists(), "a tool with side effects ran although the session could not be persisted");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn sub_session_is_a_normal_session_readable_while_written() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        global(&h, "U", h.service_table("ui").unwrap());
        let (path, listed, roles, parent, mh): (String, usize, String, String, i64) = eval(
            &h,
            r#"
            local c = S:child(C, { run_id = "run1", seq = 2, label = "review api" })
            c.append({ type = "message", message = { role = "user", content = { { type = "text", text = "check it" } } } })
            c.append({ type = "message", message = { role = "assistant", content = { { type = "text", text = "ok" } } } })
            local entries = mare.store.read(c.path)       -- still open for writing
            S:open_transcript(C, c.path)
            local roles = {}
            for _, e in ipairs(entries) do if e.type == "message" then roles[#roles + 1] = e.message.role end end
            local got
            U:widget(C, "probe", { render = function(w, max_h) got = max_h; return ui.Line({}) end })
            return c.path, #S:children(C, "run1"), table.concat(roles, ","), entries[1].parent_session, got
        "#,
        )
        .await;
        assert!(path.replace('\\', "/").contains("/agents/run1/002-review-api.jsonl"), "{path}");
        assert_eq!((listed, roles.as_str()), (1, "user,assistant"));
        let sid: String = eval(&h, "return S:info(nil).id").await;
        assert_eq!(parent, sid);
        assert!(mh >= 1, "widget render(width, max_height) got {mh}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn resume_restores_the_sessions_model_effort_and_queued_inputs() {
    local(async {
        let env = TestEnv::new().await;
        // no `model` in the host config: a config model would count as --model (which wins)
        let cfg = json!({ "plugins": { "provider-faux": { "script": [{ "text": "a" }, { "text": "b" }] } } });
        let h = env.host().config(cfg.clone()).build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("hi", json!({})).await.unwrap();
        exec(&h, r#"L:set_effort(nil, "high") L:set_model(nil, "faux/echo2") A:follow_up(nil, "queued while busy")"#)
            .await;
        h.shutdown().await;
        // the saved default moves on; the session keeps what it used
        let h = env.host().config(cfg.clone()).build().await;
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, r#"L:set_model(nil, "faux/echo") L:set_effort(nil, "low")"#).await;
        h.shutdown().await;

        let h = env.host().config(cfg).resume().build().await;
        expose(&h);
        global(&h, "L", h.service_table("llm").unwrap());
        let (model, effort, queued): (String, String, String) =
            eval(&h, "return L:current(nil).ref, L:raw_effort(nil), A:queued(nil).follow[1] or ''").await;
        assert_eq!((model.as_str(), effort.as_str()), ("faux/echo2", "high"));
        assert_eq!(queued, "queued while busy", "queued input restored after the restart");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fork_header_records_the_parent_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }])).build().await;
        expose(&h);
        h.prompt("one", json!({})).await.unwrap();
        h.prompt("two", json!({})).await.unwrap();
        let (parent, child_path): (String, String) =
            eval(&h, "local id = S:info(nil).id S:fork(nil, nil, true) return id, S:info(nil).path").await;
        h.shutdown().await;
        let header: serde_json::Value =
            serde_json::from_str(std::fs::read_to_string(&child_path).unwrap().lines().next().unwrap()).unwrap();
        assert_eq!(header["parent_session"], parent.as_str(), "{header}");
    })
    .await
}

#[tokio::test]
async fn branch_summary_entry_is_part_of_the_resumed_context() {
    local(async {
        let env = TestEnv::new().await;
        env.write_session(
            "2026-01-01T00-00-00_bs.jsonl",
            &[
                msg("u1", None, "user", "start"),
                msg("a1", Some("u1"), "assistant", "ok"),
                json!({ "type": "branch_summary", "id": "bs1", "parent": "a1", "from_id": "x9",
                        "summary": "BRANCH-MARKER tried X, failed", "files": ["src/x.rs"] }),
                msg("u2", Some("bs1"), "user", "go on"),
            ],
        );
        let h = env.host().faux(json!([{ "text": "fine" }])).resume().build().await;
        expose(&h);
        exec(&h, r#"C:on("request/build", function(req) LAST = mare.json.encode(req.messages) end)"#).await;
        h.continue_turn().await.unwrap();
        let last: String = eval(&h, "return LAST").await;
        assert!(last.contains("BRANCH-MARKER"), "{last}");
        h.shutdown().await;
    })
    .await
}
