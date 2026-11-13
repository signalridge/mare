//! Branching: set_leaf, forks, branch summaries, retry and undo.

use super::*;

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

#[tokio::test]
async fn branch_summary_preserves_earlier_files_and_reports_dropped_history() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_branch_files.jsonl",
            &[
                msg("u1", None, "user", "start"),
                msg("a1", Some("u1"), "assistant", "ok"),
                json!({ "type": "branch_summary", "id": "bs1", "parent": "a1", "from_id": "x9",
                        "summary": "earlier work", "files": ["src/previous.rs"] }),
                msg("u2", Some("bs1"), "user", "new work"),
            ],
        );
        let overflow = json!({ "error": "context length exceeded", "kind": "context_overflow", "retryable": false });
        let h = env.host().faux(json!([overflow, { "text": "new summary" }])).resume().build().await;
        expose(&h);
        fake_ui(&h).await;
        let ok: bool = eval(&h, r#"return S:rewind_conversation(nil, "a1", { summarize = true }) == true"#).await;
        assert!(ok);
        let entries: Vec<serde_json::Value> =
            std::fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let summary = entries.iter().rev().find(|entry| entry["type"] == "branch_summary").unwrap();
        assert_eq!(summary["parent"], "a1");
        assert_eq!(summary["files"], json!(["src/previous.rs"]));
        let text = summary["summary"].as_str().unwrap();
        assert!(text.contains("new summary") && text.contains("oldest 1") && text.contains("u2"), "{text}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tree_branch_summary_carries_files_from_an_abandoned_summary() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_tree_files.jsonl",
            &[
                msg("u1", None, "user", "start"),
                msg("a1", Some("u1"), "assistant", "return here"),
                json!({ "type": "branch_summary", "id": "bs1", "parent": "a1", "from_id": "x9",
                        "summary": "earlier work", "files": ["src/previous.rs"] }),
                msg("u2", Some("bs1"), "user", "new work"),
            ],
        );
        let h = env.host().faux(json!([{ "text": "new summary" }])).resume().build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"mare.ui.select = function(o)
                 if o.title:find("Session tree", 1, true) then
                   for i, item in ipairs(o.items) do if item.label:find("return here", 1, true) then return i end end
                 end
                 return 2
               end
               CM:run(nil, "/tree")"#,
        )
        .await;
        wait_until(WAIT_SECS, "the branch summary", || {
            let h = h.clone();
            async move {
                eval::<bool>(&h, r#"local p = S:path_to(nil, nil) return p[#p] and p[#p].type == "branch_summary" and p[#p].id ~= "bs1""#).await
            }
        })
        .await;
        let entries: Vec<Value> =
            std::fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let summary = entries.iter().rev().find(|entry| entry["type"] == "branch_summary").unwrap();
        assert_eq!(summary["parent"], "a1");
        assert_eq!(summary["files"], json!(["src/previous.rs"]));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn forking_a_session_that_is_still_being_written_is_refused() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_durable_session("2026-01-01T00-00-00_busy.jsonl", &[msg("m1", None, "user", "hello")]);
        // another writer holds the session and keeps appending (a real process)
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        // the file changes during every read (deterministic: a real background writer races the
        // read and can look stable on a loaded machine)
        // SAFETY: env-dependent tests are serialized by TestEnv's global lock
        unsafe { std::env::set_var("MARE_TEST_UNSTABLE_READ", "2026-01-01T00-00-00_busy.jsonl") };
        let h = env.host().build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        // the user picks "Fork into a new session"
        let (ok, err): (bool, String) = eval(
            &h,
            r#"mare.ui.connected = function() return true end
               mare.ui.select = function() return 1 end
               local ok, e = pcall(S.load, S, nil, PATH); return ok, tostring(e)"#,
        )
        .await;
        assert!(!ok && err.contains("no recorded completed turn"), "{err}");
        // A read-only view whose source keeps changing is refused without switching.
        let (ok, err, readonly): (bool, String, bool) = eval(
            &h,
            r#"mare.ui.select = function() return 2 end
               local ok, e = pcall(S.load, S, nil, PATH)
               local info = S:info(nil)
               return ok, tostring(e), info.readonly == true"#,
        )
        .await;
        unsafe { std::env::remove_var("MARE_TEST_UNSTABLE_READ") };
        assert!(!ok && err.contains("changed") && !readonly, "{err}");
        drop(lock);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn retry_branches_at_the_last_user_message_and_sends_it_again() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "first answer" }, { "text": "second answer" }])).build().await;
        h.prompt("hello", json!({})).await.unwrap();
        expose(&h);
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run(nil, "/retry")"#).await;
        wait_until(WAIT_SECS, "the retried answer", || {
            let h = h.clone();
            async move {
                let n: i64 = eval(
                    &h,
                    r#"local n = 0
                       for _, e in ipairs(S:entries(nil)) do
                         if e.type == "message" and e.message.role == "assistant" then n = n + 1 end
                       end
                       return n"#,
                )
                .await;
                n == 2 && !h.is_busy().await
            }
        })
        .await;
        let (path_users, last, tree_users): (i64, String, i64) = eval(
            &h,
            r#"local path, users = S:path_to(nil, nil), 0
               for _, e in ipairs(path) do
                 if e.type == "message" and e.message.role == "user" then users = users + 1 end
               end
               local tree = 0
               for _, e in ipairs(S:entries(nil)) do
                 if e.type == "message" and e.message.role == "user" then tree = tree + 1 end
               end
               local m = path[#path].message
               return users, m.content[1].text, tree"#,
        )
        .await;
        assert_eq!(path_users, 1, "the current path holds the message once");
        assert_eq!(last, "second answer");
        assert_eq!(tree_users, 2, "the old branch (with the first answer) is kept in the tree");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_fork_keeps_labels_prunes_the_model_and_the_message_count() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "2026-01-01T00-00-00_fk.jsonl",
            &[
                msg("m1", None, "user", "first prompt"),
                msg("m2", Some("m1"), "tool_result", "a very long tool output"),
                msg("m3", Some("m2"), "assistant", "done"),
                json!({"type":"custom", "kind":"agent/run-end", "data":{"session_id":"s1", "run_id":"r1", "leaf":"m3"}}),
                json!({ "type": "label", "target": "m3", "label": "good point" }),
                json!({ "type": "prune", "targets": { "m2": [{ "type": "text", "text": "[pruned]" }] } }),
                json!({ "type": "model", "model": "faux/echo", "effort": "high", "at": "m3" }),
                json!({ "type": "custom", "kind": "sandbox/mode", "data": { "level": "read-only" } }),
            ],
        );
        let h = env.host().build().await;
        expose(&h);
        global(&h, "P", path.to_string_lossy().to_string());
        let fork: String = eval(&h, "S.load(S, nil, P) S:fork(nil, nil, true) return S:info(nil).path").await;
        h.shutdown().await;
        let entries: Vec<Value> =
            std::fs::read_to_string(&fork).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let has = |f: &dyn Fn(&Value) -> bool| entries.iter().any(f);
        assert!(has(&|e| e["type"] == "label" && e["target"] == "m3" && e["label"] == "good point"), "{entries:?}");
        assert!(has(&|e| e["type"] == "prune" && e["targets"]["m2"][0]["text"] == "[pruned]"), "pruned stays pruned");
        assert!(has(&|e| e["type"] == "model" && e["effort"] == "high"));
        assert!(has(&|e| e["kind"] == "sandbox/mode"));
        let fork = mare_store::index::norm(std::path::Path::new(&fork));
        let line = index_rows().into_iter().find(|l| l["path"] == fork.as_str()).expect("the fork is indexed");
        assert_eq!((line["messages"].as_i64(), line["preview"].as_str()), (Some(3), Some("first prompt")), "{line}");
        assert_eq!(line["parent_session"], "s1");
    })
    .await
}

#[tokio::test]
async fn set_leaf_checks_its_target_and_ids_resist_collisions_and_cycles() {
    local(async {
        let env = TestEnv::new().await;
        // two entries that name each other as parents (an old 8-char id collision)
        let path = env.write_session(
            "2026-01-01T00-00-00_cy.jsonl",
            &[msg("aa", Some("bb"), "user", "one"), msg("bb", Some("aa"), "assistant", "two")],
        );
        let h = env.host().faux(json!([{ "text": "x" }])).build().await;
        expose(&h);
        global(&h, "P", path.to_string_lossy().to_string());
        let n: i64 = eval(&h, "S.load(S, nil, P) return #S:path_to(nil, nil)").await;
        assert!(n <= 2, "a parent cycle ends the walk");
        let (ok, err, leaf): (Option<bool>, String, String) = eval(
            &h,
            r#"local before = S:leaf(nil)
               local ok, err = S:set_leaf(nil, "no-such-entry")
               return ok, tostring(err), tostring(S:leaf(nil) == before)"#,
        )
        .await;
        assert_eq!((ok, leaf.as_str()), (None, "true"), "{err}");
        assert!(err.contains("no such session entry"));
        h.prompt("next", json!({})).await.unwrap();
        let id: String = eval(&h, "return S:leaf(nil)").await;
        assert_eq!(id.len(), 16, "new ids are 16 hex chars: {id}");
        h.shutdown().await;
    })
    .await
}

/// `/fork` without an argument forks from your latest message (agents-ui lua-batch, user
/// decision 2026-11-12): a new session holding what came before it, the message back in the
/// input (without overwriting a draft).
#[tokio::test]
async fn fork_without_an_argument_forks_from_the_latest_message() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        for p in ["one", "two"] {
            h.prompt(p, json!({})).await.unwrap();
        }
        exec(&h, "OLD = S:info().id; CM:run(nil, '/fork')").await;
        let (ed, keep, same, users): (String, bool, bool, String) = eval(
            &h,
            r#"local users = {}
               for _, e in ipairs(S:path_to(nil, nil)) do
                 if e.type == "message" and e.message.role == "user" then
                   users[#users + 1] = e.message.content[1].text
                 end
               end
               return ED, ED_KEEP == true, S:info().id == OLD, table.concat(users, ",")"#,
        )
        .await;
        assert_eq!((ed.as_str(), keep, same, users.as_str()), ("two", true, false, "one"));
        h.shutdown().await;
    })
    .await
}

/// SE bug 2 (Lua side): /undo, /tree and /fork never put text over a draft — they ask for
/// `keep_draft`, which the TUI honours (suite::tui::keys::double_esc_never_overwrites_a_draft).
#[tokio::test]
async fn undo_asks_to_keep_a_draft_and_without_a_count_opens_a_picker() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "a" }, { "text": "b" }, { "text": "c" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        for p in ["one", "two", "three"] {
            h.prompt(p, json!({})).await.unwrap();
        }
        // the picker lists your prompts newest first; pick the second → back to before "two"
        exec(&h, r#"mare.ui.select = function(o) ITEMS = o.items return 2 end CM:run(nil, "/undo")"#).await;
        wait_until(WAIT_SECS, "the rewind", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return ED").await.is_some() }
        })
        .await;
        let (first, ed, keep, users): (String, String, bool, i64) = eval(
            &h,
            r#"local users = 0
               for _, e in ipairs(S:path_to(nil, nil)) do
                 if e.type == "message" and e.message.role == "user" then users = users + 1 end
               end
               return ITEMS[1].label, ED, ED_KEEP == true, users"#,
        )
        .await;
        assert_eq!((first.as_str(), ed.as_str(), keep, users), ("three", "two", true, 1));
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn locked_fork_copies_last_recorded_completed_turn() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_durable_session("locked-fork.jsonl", &[
            msg("u1", None, "user", "finished question"),
            msg("a1", Some("u1"), "assistant", "finished answer"),
            json!({"type":"custom", "kind":"agent/run-end", "data":{"session_id":"s1", "run_id":"run1", "leaf":"a1"}}),
            msg("u2", Some("a1"), "user", "unfinished question"),
        ]);
        let source = std::fs::read(&path).unwrap();
        let mut child = Command::new("flock")
            .args(["-x", mare_store::lock_path(&path).to_str().unwrap(), "sh", "-c", "echo ready; read done || true"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "ready");
        let h = env.host().build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        let fork: String = eval(
            &h,
            r#"mare.ui.connected = function() return true end
            mare.ui.select = function() return 1 end
            S:load(nil, PATH); return S:info(nil).path"#,
        )
        .await;
        let contents = std::fs::read_to_string(fork).unwrap();
        assert!(contents.contains("finished answer"));
        assert!(!contents.contains("unfinished question"));
        assert_eq!(std::fs::read(&path).unwrap(), source);
        h.shutdown().await;
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    })
    .await;
}

#[tokio::test]
async fn fork_rejects_corruption_added_after_open_and_does_not_skip_later_lines() {
    use std::io::Write;
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "done" }])).build().await;
        h.prompt("original", json!({})).await.unwrap();
        expose(&h);
        let path: String = eval(&h, "return S:info(nil).path").await;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "invalid json").unwrap();
        writeln!(file, "{{\"type\":\"name\",\"name\":\"after bad line\"}}").unwrap();
        let (ok, err): (bool, String) =
            eval(&h, "local ok, e = pcall(S.fork, S, nil, nil, true); return ok, tostring(e)").await;
        assert!(!ok && err.contains("session file is corrupt") && err.contains(&path), "{err}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn fork_rejects_a_completion_marker_owned_by_another_session() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("wrong-owner.jsonl", &[
            msg("u", None, "user", "hello"),
            msg("a", Some("u"), "assistant", "done"),
            json!({"type":"custom", "kind":"agent/run-end", "data":{"session_id":"other", "run_id":"r", "leaf":"a"}}),
        ]);
        let h = env.host().build().await;
        expose(&h);
        global(&h, "PATH", path.to_string_lossy().to_string());
        let (ok, err): (bool, String) =
            eval(&h, "S:load(nil, PATH); local ok, e = pcall(S.fork, S, nil, nil, true); return ok, tostring(e)").await;
        assert!(!ok && err.contains("invalid completed turn") && err.contains("wrong-owner.jsonl"), "{err}");
        h.shutdown().await;
    })
    .await;
}
