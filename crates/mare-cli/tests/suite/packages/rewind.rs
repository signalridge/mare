//! Rewind and undo.

use super::*;

#[tokio::test]
async fn rewind_restores_files_to_before_a_turn_whatever_tool_wrote_them() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("a.txt");
        std::fs::write(&f, "v1\n").unwrap();
        let h = env.host().builtins(&["changes", "subagent", "agents"]).no_session().build().await;
        expose(&h);
        global(&h, "C", h.service_table("changes").unwrap());
        let call = |name: &str, args: serde_json::Value| {
            mare_shared::lua::json_to_lua(
                h.lua(),
                &json!({ "id": format!("c-{name}"), "name": name, "arguments": args }),
            )
            .unwrap()
        };
        exec(&h, r#"mare.snapshot.begin_turn("t1")"#).await;
        global(&h, "R", call("read", json!({ "path": "a.txt" })));
        exec(&h, "T:execute(R, {})").await;
        global(&h, "W", call("write", json!({ "path": "a.txt", "content": "v2\n" })));
        exec(&h, "T:execute(W, {})").await;
        exec(&h, r#"mare.snapshot.begin_turn("t2")"#).await;
        global(&h, "W2", call("write", json!({ "path": "new.txt", "content": "made\n" })));
        exec(&h, "T:execute(W2, {})").await;
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2\n");
        let turns: usize = eval(&h, "return #C:turns()").await;
        assert_eq!(turns, 2);
        // back to before t1: a.txt restored, the file created later removed
        let restored: usize = eval(&h, r#"return #C:rewind("t1", {}).restored"#).await;
        assert_eq!(restored, 2);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1\n");
        assert!(!env.cwd.join("new.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn undo_forks_before_the_nth_last_prompt_and_puts_it_back_in_the_editor() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["changes", "subagent", "agents"])
            .faux(json!([{ "text": "a" }, { "text": "b" }]))
            .build()
            .await;
        h.prompt("first prompt", json!({})).await.unwrap();
        h.prompt("second prompt", json!({})).await.unwrap();
        exec(&h, "mare.ui.set_editor = function(t) mare.g.editor = t end").await;
        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(&h, r#"CMD:run("/undo")"#).await;
        wait_until(WAIT_SECS, "/undo to put the prompt back", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return mare.g.editor").await.as_deref() == Some("second prompt") }
        })
        .await;
        // the conversation now ends before the second prompt (the old branch stays in the tree)
        global(&h, "A", h.service_table("agent").unwrap());
        let last_user: String = eval(
            &h,
            r#"local last
               for _, m in ipairs(A:list_messages().data) do
                 if m.role == "user" then last = m.content[1].text end
               end
               return last"#,
        )
        .await;
        assert_eq!(last_user, "first prompt");
        exec(&h, r#"CMD:run("/undo 1")"#).await;
        wait_until(WAIT_SECS, "/undo 1 to go back to the first prompt", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return mare.g.editor").await.as_deref() == Some("first prompt") }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn parent_and_child_subagent_snapshots_stay_isolated() {
    local(async {
        let env = TestEnv::new().await;
        let parent_file = env.cwd.join("parent.txt");
        let child_file = env.cwd.join("child.txt");
        std::fs::write(&parent_file, "parent-v1\n").unwrap();
        std::fs::write(&child_file, "child-v1\n").unwrap();

        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "child-new.txt", "content": "child-v2\n" } }] },
            { "text": "child done" }
        ]);
        let h = env.host().builtins(&["changes", "subagent", "agents"]).faux(script).no_session().build().await;
        expose(&h);
        global(&h, "C", h.service_table("changes").unwrap());
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let call = |name: &str, args: serde_json::Value| {
            mare_shared::lua::json_to_lua(
                h.lua(),
                &json!({ "id": format!("c-{name}"), "name": name, "arguments": args }),
            )
            .unwrap()
        };

        exec(&h, r#"mare.snapshot.begin_turn("parent-t1")"#).await;
        global(&h, "PR", call("read", json!({ "path": "parent.txt" })));
        exec(&h, "local r = T:execute(PR, {}); assert(not r.is_error, mare.json.encode(r))").await;
        global(&h, "PW", call("write", json!({ "path": "parent.txt", "content": "parent-v2\n" })));
        exec(&h, "local r = T:execute(PW, {}); assert(not r.is_error, mare.json.encode(r))").await;

        // Spawn a child subagent concurrently while the parent's snapshot turn is active.
        let child_ok: bool = eval(
            &h,
            r#"local a = mare.subagent.spawn({ cwd = CWD, prompt = "create child-new.txt", no_session = true })
               local ok = pcall(a.wait, a)
               return ok"#,
        )
        .await;
        assert!(child_ok);
        assert_eq!(std::fs::read_to_string(&parent_file).unwrap(), "parent-v2\n");
        assert_eq!(std::fs::read_to_string(env.cwd.join("child-new.txt")).unwrap(), "child-v2\n");

        // Parent's journal must only contain parent-t1 with parent.txt, and restore cleanly.
        let (turn_count, file_count): (usize, usize) = eval(
            &h,
            r#"local turns = C:turns()
               return #turns, #turns[1].files"#,
        )
        .await;
        assert_eq!(turn_count, 1);
        assert_eq!(file_count, 1);
        let restored: usize = eval(&h, r#"return #C:rewind("parent-t1", {}).restored"#).await;
        assert_eq!(restored, 1);
        assert_eq!(std::fs::read_to_string(&parent_file).unwrap(), "parent-v1\n");
        h.shutdown().await;
    })
    .await
}
