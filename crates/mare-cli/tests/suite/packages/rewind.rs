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
                 if m.role == "user" and not m.context_disclosure then last = m.content[1].text end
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
async fn subagent_shares_parent_turn_without_clobbering_or_clearing_journal() {
    local(async {
        let env = TestEnv::new().await;
        let parent_file = env.cwd.join("parent.txt");
        let child_new = env.cwd.join("child-new.txt");
        std::fs::write(&parent_file, "parent-v1\n").unwrap();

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

        // Spawn a child subagent while the parent's snapshot turn is active.
        let child_ok: bool = eval(
            &h,
            r#"local a = mare.subagent.start({ cwd = CWD, prompt = "create child-new.txt", no_session = true })
               local ok = pcall(a.wait, a)
               return ok"#,
        )
        .await;
        assert!(child_ok);
        assert_eq!(std::fs::read_to_string(&parent_file).unwrap(), "parent-v2\n");
        assert_eq!(std::fs::read_to_string(&child_new).unwrap(), "child-v2\n");

        // Parent's journal must still have only parent-t1 (not overwritten or cleared by child exit),
        // covering both parent.txt and child-new.txt, and restore both cleanly.
        let (turn_count, file_count): (usize, usize) = eval(
            &h,
            r#"local turns = C:turns()
               return #turns, #turns[1].files"#,
        )
        .await;
        assert_eq!(turn_count, 1);
        assert_eq!(file_count, 2);
        let restored: usize = eval(&h, r#"return #C:rewind("parent-t1", {}).restored"#).await;
        assert_eq!(restored, 2);
        assert_eq!(std::fs::read_to_string(&parent_file).unwrap(), "parent-v1\n");
        assert!(!child_new.exists(), "child-created file must be removed on parent rewind");
        h.shutdown().await;
    })
    .await
}

/// If another turn edits files while /rewind's conflict confirmation dialog is open,
/// confirming the stale dialog must NOT overwrite the new edits or rewind the conversation, and
/// conflict preflight must not modify non-conflicting files before confirmation.
#[tokio::test]
async fn rewind_confirm_refuses_stale_selection_after_new_turn_edit() {
    local(async {
        let env = TestEnv::new().await;
        let fa = env.cwd.join("a.txt");
        let fb = env.cwd.join("b.txt");
        std::fs::write(&fa, "v1-a\n").unwrap();
        std::fs::write(&fb, "v1-b\n").unwrap();

        let script = json!([
            // Turn 1: read then overwrite a.txt and b.txt
            { "tool_calls": [
                { "name": "read", "arguments": { "path": "a.txt" } },
                { "name": "read", "arguments": { "path": "b.txt" } }
            ] },
            { "tool_calls": [
                { "name": "write", "arguments": { "path": "a.txt", "content": "turn1-a\n" } },
                { "name": "write", "arguments": { "path": "b.txt", "content": "turn1-b\n" } }
            ] },
            { "text": "turn1 done" },
            // Turn 2 (inserted while /rewind confirm is open): read then overwrite a.txt and b.txt
            { "tool_calls": [
                { "name": "read", "arguments": { "path": "a.txt" } },
                { "name": "read", "arguments": { "path": "b.txt" } }
            ] },
            { "tool_calls": [
                { "name": "write", "arguments": { "path": "a.txt", "content": "turn2-a\n" } },
                { "name": "write", "arguments": { "path": "b.txt", "content": "turn2-b\n" } }
            ] },
            { "text": "turn2 done" }
        ]);

        let h = env.host().builtins(&["changes", "subagent", "agents"]).faux(script).build().await;
        h.prompt("first edit", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "turn1-a\n");
        assert_eq!(std::fs::read_to_string(&fb).unwrap(), "turn1-b\n");

        // External edit on a.txt triggers conflict confirmation; b.txt has no conflict.
        std::fs::write(&fa, "outside-a\n").unwrap();

        global(&h, "CMD", h.service_table("commands").unwrap());
        global(&h, "A", h.service_table("agent").unwrap());
        exec(
            &h,
            r#"
            NOTES = {}
            mare.g.select_calls = 0
            mare.g.confirm_done = false
            mare.g.b_during_confirm = nil
            mare.ui.notify = function(msg, level)
                NOTES[#NOTES + 1] = tostring(level or "info") .. ":" .. tostring(msg)
            end
            mare.ui.set_editor = function(t) mare.g.editor = t end
            mare.ui.select = function()
                mare.g.select_calls = mare.g.select_calls + 1
                if mare.g.select_calls == 1 then return 1 end -- pick turn 1
                return 2 -- "Restore files and the conversation" (both)
            end
            mare.ui.confirm = function()
                mare.g.b_during_confirm = mare.fs.read("b.txt")
                -- Intervening turn while the confirmation prompt is open: wait until it finishes
                -- editing a.txt and b.txt BEFORE returning `true` to confirm the stale dialog.
                local submitted = A:prompt("second edit", {})
                assert(submitted and submitted.turn_id, mare.json.encode(submitted))
                A:wait(submitted.turn_id)
                mare.g.confirm_done = true
                return true
            end
            CMD:run("/rewind")
            "#,
        )
        .await;

        wait_until(WAIT_SECS, "/rewind confirmation flow to finish", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return mare.g.confirm_done == true and #NOTES > 0").await }
        })
        .await;

        let b_during: String = eval(&h, "return mare.g.b_during_confirm or ''").await;
        assert_eq!(
            b_during, "turn1-b\n",
            "conflict preflight must not touch non-conflicting b.txt before confirmation"
        );

        assert_eq!(
            std::fs::read_to_string(&fa).unwrap(),
            "turn2-a\n",
            "stale /rewind confirmation must not overwrite turn 2 edits to a.txt"
        );
        assert_eq!(
            std::fs::read_to_string(&fb).unwrap(),
            "turn2-b\n",
            "stale /rewind confirmation must not overwrite turn 2 edits to b.txt"
        );

        let last_user: String = eval(
            &h,
            r#"local last = ""
               for _, m in ipairs(A:list_messages().data) do
                   if m.role == "user" and not m.context_disclosure then last = m.content[1].text end
               end
               return last"#,
        )
        .await;
        assert_eq!(last_user, "second edit", "stale /rewind confirmation must not rewind conversation");

        let notes: Vec<String> = eval(&h, "return NOTES").await;
        assert!(
            notes.iter().any(|n| n.contains("session changed while /rewind was open")),
            "expected stale-session warning notification, got {notes:?}"
        );
        h.shutdown().await;
    })
    .await
}

/// Declining conflict confirmation leaves all files and conversation untouched; confirming with
/// no intervening changes restores all files and rewinds the conversation cleanly.
#[tokio::test]
async fn rewind_confirm_decline_leaves_disk_untouched_and_fresh_confirm_restores() {
    local(async {
        let env = TestEnv::new().await;
        let fa = env.cwd.join("a.txt");
        let fb = env.cwd.join("b.txt");
        std::fs::write(&fa, "v1-a\n").unwrap();
        std::fs::write(&fb, "v1-b\n").unwrap();

        let script = json!([
            { "tool_calls": [
                { "name": "read", "arguments": { "path": "a.txt" } },
                { "name": "read", "arguments": { "path": "b.txt" } }
            ] },
            { "tool_calls": [
                { "name": "write", "arguments": { "path": "a.txt", "content": "turn1-a\n" } },
                { "name": "write", "arguments": { "path": "b.txt", "content": "turn1-b\n" } }
            ] },
            { "text": "turn1 done" }
        ]);

        let h = env.host().builtins(&["changes", "subagent", "agents"]).faux(script).build().await;
        h.prompt("first edit", json!({})).await.unwrap();
        std::fs::write(&fa, "outside-a\n").unwrap();

        global(&h, "CMD", h.service_table("commands").unwrap());
        global(&h, "A", h.service_table("agent").unwrap());

        // 1. Decline confirmation: neither a.txt nor b.txt changes, conversation stays.
        exec(
            &h,
            r#"
            NOTES = {}
            mare.g.select_calls = 0
            mare.g.confirm_calls = 0
            mare.ui.notify = function(msg, level)
                NOTES[#NOTES + 1] = tostring(level or "info") .. ":" .. tostring(msg)
            end
            mare.ui.set_editor = function(t) mare.g.editor = t end
            mare.ui.select = function()
                mare.g.select_calls = mare.g.select_calls + 1
                if mare.g.select_calls % 2 == 1 then return 1 end
                return 2 -- "both"
            end
            mare.ui.confirm = function()
                mare.g.confirm_calls = mare.g.confirm_calls + 1
                return false
            end
            CMD:run("/rewind")
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "declined /rewind to finish", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return mare.g.confirm_calls == 1 and #NOTES > 0").await }
        })
        .await;
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "outside-a\n");
        assert_eq!(std::fs::read_to_string(&fb).unwrap(), "turn1-b\n");
        let msg_count: usize = eval(&h, "return #A:list_messages().data").await;
        assert!(msg_count > 0, "declining confirm must not rewind conversation");

        // 2. Confirm cleanly without intervening changes: both files restored & conversation rewound.
        exec(
            &h,
            r#"
            NOTES = {}
            mare.ui.confirm = function()
                mare.g.confirm_calls = mare.g.confirm_calls + 1
                return true
            end
            CMD:run("/rewind")
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "confirmed /rewind to finish", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return mare.g.confirm_calls == 2 and mare.g.editor == 'first edit'").await }
        })
        .await;
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "v1-a\n");
        assert_eq!(std::fs::read_to_string(&fb).unwrap(), "v1-b\n");
        let msg_count_after: usize = eval(&h, "return #A:list_messages().data").await;
        assert_eq!(msg_count_after, 0, "confirmed both-mode /rewind must rewind conversation");
        h.shutdown().await;
    })
    .await
}

/// If the agent becomes busy (e.g. a turn starts) while /rewind's conflict confirmation is
/// open, confirming must be refused without touching disk.
#[tokio::test]
async fn rewind_confirm_refuses_when_agent_becomes_busy_during_confirm() {
    local(async {
        let env = TestEnv::new().await;
        let fa = env.cwd.join("a.txt");
        std::fs::write(&fa, "v1-a\n").unwrap();

        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "turn1-a\n" } }] },
            { "text": "turn1 done" },
            { "text": "slow turn 2", "delay_ms": 400 }
        ]);

        let h = env.host().builtins(&["changes", "subagent", "agents"]).faux(script).build().await;
        h.prompt("first edit", json!({})).await.unwrap();
        std::fs::write(&fa, "outside-a\n").unwrap();

        global(&h, "CMD", h.service_table("commands").unwrap());
        global(&h, "A", h.service_table("agent").unwrap());
        exec(
            &h,
            r#"
            NOTES = {}
            mare.g.select_calls = 0
            mare.g.confirm_done = false
            mare.ui.notify = function(msg, level)
                NOTES[#NOTES + 1] = tostring(level or "info") .. ":" .. tostring(msg)
            end
            mare.ui.select = function()
                mare.g.select_calls = mare.g.select_calls + 1
                if mare.g.select_calls == 1 then return 1 end
                return 1 -- "Restore files" (files-only mode)
            end
            mare.ui.confirm = function()
                -- Start a concurrent turn so agent:activity().busy == true at confirm return.
                mare.task.spawn(function() A:prompt("concurrent turn", {}) end)
                local deadline = mare.task.now() + 5000
                while not A:activity().busy and mare.task.now() < deadline do
                    mare.task.sleep(10)
                end
                mare.g.confirm_done = true
                return true
            end
            CMD:run("/rewind")
            "#,
        )
        .await;

        wait_until(WAIT_SECS, "busy /rewind rejection to finish", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return mare.g.confirm_done == true and #NOTES > 0").await }
        })
        .await;

        assert_eq!(
            std::fs::read_to_string(&fa).unwrap(),
            "outside-a\n",
            "confirming /rewind while a turn is busy must not overwrite files"
        );
        let notes: Vec<String> = eval(&h, "return NOTES").await;
        assert!(
            notes.iter().any(|n| n.contains("A turn is running") || n.contains("session changed")),
            "expected busy or stale-session rejection, got {notes:?}"
        );
        wait_until(WAIT_SECS, "concurrent turn to settle", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return not A:activity().busy").await }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_shell_warning_persists_across_session_reopen() {
    local(async {
        let env = TestEnv::new().await;
        let file = env.cwd.join("shell-warn.txt");
        std::fs::write(&file, "v1\n").unwrap();

        let h = env
            .host()
            .builtins(&["changes"])
            .faux(json!([
                {
                    "tool_calls": [
                        { "name": "write", "arguments": { "path": "shell-warn-new.txt", "content": "v2\n" } },
                        { "name": "bash", "arguments": { "command": "echo ran-shell" } }
                    ]
                },
                { "text": "done" }
            ]))
            .build()
            .await;
        h.prompt("edit with shell", json!({})).await.unwrap();
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());
        let (session_path, shell_before): (String, bool) = eval(
            &h,
            r#"
            local turns = CH:turns()
            return S:info().path, (#turns == 1 and turns[1].shell == true)
            "#,
        )
        .await;
        assert!(shell_before, "shell flag should be set during original session");
        h.shutdown().await;

        let h2 = env.host().builtins(&["changes"]).faux(json!([])).build().await;
        expose(&h2);
        global(&h2, "CH", h2.service_table("changes").unwrap());
        global(&h2, "P", session_path);
        let (turn_count, shell_after): (usize, bool) = eval(
            &h2,
            r#"
            S:load({ path = P })
            local turns = CH:turns()
            return #turns, (#turns >= 1 and turns[1].shell == true)
            "#,
        )
        .await;
        assert_eq!(turn_count, 1);
        assert!(shell_after, "/rewind shell warning must persist across session reopen");
        h2.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_menu_offers_three_modes_warns_on_shell_edits_and_refreshes_read_records() {
    local(async {
        let env = TestEnv::new().await;
        let fa = env.cwd.join("a.txt");
        std::fs::write(&fa, "v1-a\n").unwrap();

        let script = json!([
            { "tool_calls": [
                { "name": "read", "arguments": { "path": "a.txt" } },
                { "name": "bash", "arguments": { "command": "echo shell-ran" } }
            ] },
            { "tool_calls": [
                { "name": "write", "arguments": { "path": "a.txt", "content": "v2-a\n" } }
            ] },
            { "text": "done" },
            { "tool_calls": [
                { "name": "edit", "arguments": { "path": "a.txt", "old_string": "v1-a", "new_string": "v3-a" } }
            ] },
            { "text": "edited after rewind" }
        ]);
        let h = env.host().builtins(&["changes", "subagent", "agents"]).faux(script).build().await;
        expose(&h);
        h.prompt("edit with shell", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "v2-a\n");

        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"
            NOTES = {}
            SELECT_ITEMS = {}
            mare.g.select_calls = 0
            mare.g.rewind_done = false
            mare.ui.notify = function(msg, level)
                NOTES[#NOTES + 1] = tostring(level or "info") .. ":" .. tostring(msg)
                if tostring(msg):find("Rewound files", 1, true) then
                    mare.g.rewind_done = true
                end
            end
            mare.ui.select = function(opts)
                mare.g.select_calls = mare.g.select_calls + 1
                local labels = {}
                for _, it in ipairs(opts.items or {}) do
                    labels[#labels + 1] = (it.label or "") .. "|" .. (it.detail or "")
                end
                SELECT_ITEMS[mare.g.select_calls] = table.concat(labels, "\n")
                return 1 -- turn 1, then "Restore files" (files-only)
            end
            CMD:run("/rewind")
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "/rewind files-only flow to finish", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return mare.g.rewind_done == true").await }
        })
        .await;

        let (turn_menu, mode_menu, notes): (String, String, Vec<String>) =
            eval(&h, "return SELECT_ITEMS[1] or '', SELECT_ITEMS[2] or '', NOTES").await;
        assert!(turn_menu.contains("shell commands ran"), "turn menu must flag shell usage: {turn_menu}");
        assert!(
            mode_menu.contains("Restore files")
                && mode_menu.contains("Restore files and the conversation")
                && mode_menu.contains("Summarize from here"),
            "mode menu must offer all three choices:\n{mode_menu}"
        );
        assert!(
            notes.iter().any(|n| n.contains("This turn ran shell commands")),
            "expected shell warning notice: {notes:?}"
        );
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "v1-a\n");

        // Post-rewind read records must be refreshed so an edit against the restored content succeeds
        // without requiring a separate re-read.
        let r2 = h.prompt("edit after rewind", json!({})).await.unwrap();
        assert!(r2["error"].is_null(), "edit prompt after /rewind failed: {r2}");
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "v3-a\n");
        h.shutdown().await;
    })
    .await
}

/// `commands:run("/rewind")` in `both` mode must finish both the file restore and the session
/// leaf switch before returning so an immediate `S:create()` never races an active switch lease.
#[tokio::test]
async fn commands_run_rewind_completes_session_switch_before_returning() {
    local(async {
        let env = TestEnv::new().await;
        let fa = env.cwd.join("a.txt");
        std::fs::write(&fa, "v1-a\n").unwrap();

        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "v2-a\n" } }] },
            { "text": "done" }
        ]);
        let h = env.host().builtins(&["changes", "commands"]).faux(script).build_exposed().await;
        h.prompt("edit a", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "v2-a\n");

        global(&h, "CMD", h.service_table("commands").unwrap());
        let (switching_after, msg_count, created_id): (bool, usize, String) = eval(
            &h,
            r#"
            local step = 0
            mare.ui.connected = function() return true end
            mare.ui.notify = function() end
            mare.ui.set_editor = function() end
            mare.ui.select = function()
                step = step + 1
                if step == 1 then return 1 end
                return 2 -- Restore files and the conversation
            end
            CMD:run("/rewind")
            local sw = S:switching()
            local count = #A:list_messages().data
            local created = S:create()
            return sw, count, tostring(created and created.session_id or "")
            "#,
        )
        .await;
        assert!(!switching_after, "session switch must already be settled when commands.run(/rewind) returns");
        assert_eq!(msg_count, 0, "conversation must already be rewound before commands.run(/rewind) returns");
        assert!(!created_id.is_empty(), "immediate S:create() after /rewind must succeed without busy error");
        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "v1-a\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn subagent_edits_appear_in_diff_and_rewind_restores_disk() {
    local(async {
        let env = TestEnv::new().await;

        let existing = env.cwd.join("existing.txt");
        let shared = env.cwd.join("shared.txt");
        let created = env.cwd.join("subagent-new.txt");
        std::fs::write(&existing, "original existing\n").unwrap();
        std::fs::write(&shared, "original shared\n").unwrap();

        let parent_script = json!([
            {
                "tool_calls": [{
                    "name": "subagent",
                    "arguments": {
                        "prompt": "edit existing.txt, shared.txt, and create subagent-new.txt",
                        "name": "editor-worker",
                        "wait": true
                    }
                }]
            },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "shared.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "shared.txt", "content": "parent after subagent\n" } }] },
            { "text": "parent turn 1 done" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "after-child.txt", "content": "turn 2 file\n" } }] },
            { "text": "parent turn 2 done" }
        ]);
        let child_script = json!([
            {
                "tool_calls": [
                    { "name": "read", "arguments": { "path": "existing.txt" } },
                    { "name": "read", "arguments": { "path": "shared.txt" } }
                ]
            },
            {
                "tool_calls": [
                    { "name": "edit", "arguments": { "path": "existing.txt", "old_string": "original existing", "new_string": "edited by subagent" } },
                    { "name": "write", "arguments": { "path": "shared.txt", "content": "subagent middle\n" } },
                    { "name": "write", "arguments": { "path": "subagent-new.txt", "content": "created by subagent\n" } }
                ]
            },
            { "text": "child done" }
        ]);

        let h = env
            .host()
            .builtins(&["changes", "subagent", "agents", "commands"])
            .faux(parent_script)
            .build_exposed()
            .await;
        global(&h, "CHILD_SCRIPT", child_script.to_string());
        exec(
            &h,
            r#"
            local spawn = mare.subagent.start
            mare.subagent.start = function(opts)
                opts.config = { plugins = { ["provider-faux"] = { script_json = CHILD_SCRIPT } } }
                return spawn(opts)
            end
            "#,
        )
        .await;

        let res = h.prompt("delegate edits to subagent", json!({})).await.unwrap();
        assert_eq!(res["text"], "parent turn 1 done", "parent prompt failed: {res}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "edited by subagent\n");
        assert_eq!(std::fs::read_to_string(&created).unwrap(), "created by subagent\n");
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "parent after subagent\n");

        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CMD", h.service_table("commands").unwrap());

        // 1. changes:diffs() and /diff overlay must list all three files under the parent turn.
        let diff_summary: String = eval(
            &h,
            r#"
            local diffs = CH:diffs()
            assert(#diffs == 1, "expected 1 turn in diffs, got " .. #diffs)
            local by_name = {}
            for _, f in ipairs(diffs[1].files) do
                local name = f.path:match("([^/\\]+)$")
                by_name[name] = (f.old or "") .. "=>" .. (f.new or "")
            end
            return table.concat({
                "existing:" .. tostring(by_name["existing.txt"]),
                "created:" .. tostring(by_name["subagent-new.txt"]),
                "shared:" .. tostring(by_name["shared.txt"]),
            }, "|")
            "#,
        )
        .await;
        assert_eq!(
            diff_summary,
            "existing:original existing\n=>edited by subagent\n|created:=>created by subagent\n|shared:original shared\n=>parent after subagent\n"
        );

        exec(
            &h,
            r#"
            mare.g.overlay_text = nil
            mare.ui.overlay = function(title, node)
                mare.g.overlay_text = tostring(title) .. "\n" .. mare.json.encode(node)
            end
            CMD:run("/diff")
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "/diff overlay to render", || {
            let h = h.clone();
            async move { eval::<Option<String>>(&h, "return mare.g.overlay_text").await.is_some() }
        })
        .await;
        let overlay_text: String = eval(&h, "return mare.g.overlay_text or ''").await;
        assert!(overlay_text.contains("existing.txt"), "/diff overlay missing existing.txt: {overlay_text}");
        assert!(overlay_text.contains("subagent-new.txt"), "/diff overlay missing subagent-new.txt: {overlay_text}");
        assert!(overlay_text.contains("shared.txt"), "/diff overlay missing shared.txt: {overlay_text}");

        // 2. /rewind in the parent must restore modified files and delete subagent-created files on disk.
        exec(
            &h,
            r#"
            mare.g.rewind_done = false
            mare.ui.notify = function(msg)
                if tostring(msg):find("Rewound files", 1, true) then
                    mare.g.rewind_done = true
                end
            end
            mare.ui.select = function() return 1 end -- turn 1, then "Restore files"
            CMD:run("/rewind")
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "/rewind to restore subagent files", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return mare.g.rewind_done == true").await }
        })
        .await;

        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "original existing\n");
        assert!(!created.exists(), "subagent-created file must be removed by /rewind");
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "original shared\n");

        // 3. Parent snapshot journal must remain active after child shutdown.
        let res2 = h.prompt("write after child shutdown", json!({})).await.unwrap();
        assert_eq!(res2["text"], "parent turn 2 done");
        let after_child = env.cwd.join("after-child.txt");
        assert_eq!(std::fs::read_to_string(&after_child).unwrap(), "turn 2 file\n");
        let turn_count: usize = eval(&h, "return #CH:turns()").await;
        assert_eq!(turn_count, 2, "parent journal must continue recording turns after child exits");
        h.shutdown().await;
    })
    .await
}

/// A user plugin providing `write_gate`, which parks a subagent until the test creates the gate
/// file, so the test controls when that subagent writes.
fn install_write_gate_plugin(env: &TestEnv) {
    let plugins = env.config_dir().join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("write-gate.lua"),
        r#"
        return {
          name = "write-gate",
          inject = { "tools" },
          apply = function(ctx)
            ctx.tools:register("write_gate", {
              description = "wait until the gate file exists",
              side_effect = "read",
              parameters = { type = "object", properties = { gate = { type = "string" } }, required = { "gate" } },
              execute = function(args)
                for _ = 1, 6000 do
                  if mare.fs.exists(args.gate) then return { content = "released" } end
                  mare.task.sleep(5)
                end
                return { content = "gate timeout", is_error = true }
              end,
            })
            -- the same path apply_patch's Delete File uses
            ctx.tools:register("delete_file", {
              description = "remove a file through mare.fs.remove",
              side_effect = "write",
              parameters = { type = "object", properties = { path = { type = "string" } }, required = { "path" } },
              execute = function(args)
                local ok, err = mare.fs.remove(args.path)
                if not ok then return { content = tostring(err), is_error = true } end
                return { content = "removed" }
              end,
            })
            ctx.tools:register("create_file", {
              description = "write a file through mare.fs.write",
              side_effect = "write",
              parameters = {
                type = "object",
                properties = { path = { type = "string" }, content = { type = "string" } },
                required = { "path", "content" },
              },
              execute = function(args)
                local ok, err = mare.fs.write(args.path, args.content)
                if not ok then return { content = tostring(err), is_error = true } end
                return { content = "written" }
              end,
            })
          end,
        }
        "#,
    )
    .unwrap();
}

/// A background subagent's writes belong to the parent turn that started it, however far the
/// parent has advanced since: `/diff` lists them under that turn and `/rewind` of it undoes them,
/// while later turns stay empty.
#[tokio::test]
async fn background_subagent_writes_stay_in_the_turn_that_started_it() {
    local(async {
        let env = TestEnv::new().await;
        let a = env.cwd.join("a.txt");
        let b = env.cwd.join("b.txt");
        let gate = env.cwd.join("child-gate");
        std::fs::write(&a, "a-v1\n").unwrap();
        std::fs::write(&b, "b-v1\n").unwrap();
        // the child parks on `write_gate` until the test creates the gate file, so the parent's
        // later turn is guaranteed to start before the child writes
        install_write_gate_plugin(&env);

        let child_script = json!([
            { "tool_calls": [{ "name": "write_gate", "arguments": { "gate": gate } }] },
            { "tool_calls": [
                { "name": "read", "arguments": { "path": "a.txt" } },
                { "name": "read", "arguments": { "path": "b.txt" } }
            ] },
            { "tool_calls": [
                { "name": "write", "arguments": { "path": "a.txt", "content": "a-v2\n" } },
                { "name": "write", "arguments": { "path": "b.txt", "content": "b-v2\n" } }
            ] },
            { "text": "child done" }
        ]);
        let parent_script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": {
                "prompt": "wait, then write a.txt and b.txt", "name": "bg-writer", "wait": false } }] },
            { "text": "parent turn 1 done" },
            { "text": "parent turn 2 done" }
        ]);
        let h =
            env.host().builtins(&["changes", "subagent", "agents"]).user_plugins().faux(parent_script).build().await;
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CHILD_SCRIPT", child_script.to_string());
        exec(
            &h,
            r#"
            local spawn = mare.subagent.start
            mare.subagent.start = function(opts)
                opts.config = { plugins = { ["provider-faux"] = { script_json = CHILD_SCRIPT } } }
                return spawn(opts)
            end
            "#,
        )
        .await;

        let first = h.prompt("start the background writer", json!({})).await.unwrap();
        assert_eq!(first["text"], "parent turn 1 done", "{first}");
        let second = h.prompt("advance the parent turn", json!({})).await.unwrap();
        assert_eq!(second["text"], "parent turn 2 done", "{second}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a-v1\n", "the child must not have written before the gate");

        let id: String = eval(
            &h,
            r#"
            local id
            for _, info in ipairs(mare.subagent.list()) do
                if info.status == "running" then id = info.subagent_id end
            end
            assert(id, "the background subagent is not running")
            return id
            "#,
        )
        .await;
        std::fs::write(&gate, "go").unwrap();
        let (status, messages): (String, String) = eval(
            &h,
            &format!(
                r#"
                local res = mare.subagent.wait({id:?}, {{ timeout_ms = 30000 }})
                return res.status, mare.json.encode(res.messages or {{}})
                "#
            ),
        )
        .await;
        assert_eq!(status, "completed", "background subagent {id} did not complete: {messages}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a-v2\n", "child messages: {messages}");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b-v2\n", "child messages: {messages}");

        // both writes are in the first (originating) turn, not the parent's later turn
        let (turns, first_files, later_files, diffs, diff_turn_is_first, diff_files, raw_json): (
            usize,
            usize,
            usize,
            usize,
            bool,
            usize,
            String,
        ) = eval(
            &h,
            r#"
            local raw = mare.snapshot.turns()
            assert(#raw == 2, "expected 2 parent turns, got " .. #raw)
            local diffs = CH:diffs()
            return #raw, #raw[1].files, #raw[2].files, #diffs,
                diffs[1].turn == raw[1].turn, #diffs[1].files, mare.json.encode(raw)
            "#,
        )
        .await;
        assert_eq!(turns, 2);
        assert_eq!(first_files, 2, "both subagent writes must belong to the originating turn: {raw_json}");
        assert_eq!(later_files, 0, "the parent's later turn must not receive the subagent's writes");
        assert_eq!(
            (diffs, diff_turn_is_first, diff_files),
            (1, true, 2),
            "/diff must list the writes under the originating turn"
        );

        let (restored, rewind): (usize, String) = eval(
            &h,
            r#"local t = mare.snapshot.turns()[1].turn
               local r = CH:rewind(t, {})
               return #r.restored, mare.json.encode(r) .. " turn=" .. tostring(t)"#,
        )
        .await;
        assert_eq!(restored, 2, "{rewind}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a-v1\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b-v1\n");
        h.shutdown().await;
    })
    .await
}

/// Reverse write order: turn 1 writes A -> B, turn 2 writes B -> C, then the background
/// subagent started in turn 1 writes C -> D. `/diff` must show each turn's own result (turn 1:
/// A -> D, turn 2: B -> C) even though C was never a later turn's baseline, and rewinding only
/// turn 2 must report the interleaved earlier-turn write instead of calling it an outside edit
/// or overwriting it. Rewinding turn 1 covers both turns and restores A.
#[tokio::test]
async fn cross_turn_subagent_write_diffs_and_rewinds_in_operation_order() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("f.txt");
        let gate = env.cwd.join("child-gate");
        std::fs::write(&f, "A\n").unwrap();
        install_write_gate_plugin(&env);

        let child_script = json!([
            { "tool_calls": [{ "name": "write_gate", "arguments": { "gate": gate } }] },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "f.txt", "content": "D\n" } }] },
            { "text": "child done" }
        ]);
        let parent_script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": {
                "prompt": "wait, then change f.txt", "name": "bg-writer", "wait": false } }] },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "f.txt", "content": "B\n" } }] },
            { "text": "parent turn 1 done" },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "f.txt", "content": "C\n" } }] },
            { "text": "parent turn 2 done" }
        ]);
        let h =
            env.host().builtins(&["changes", "subagent", "agents"]).user_plugins().faux(parent_script).build().await;
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CHILD_SCRIPT", child_script.to_string());
        exec(
            &h,
            r#"
            local spawn = mare.subagent.start
            mare.subagent.start = function(opts)
                opts.config = { plugins = { ["provider-faux"] = { script_json = CHILD_SCRIPT } } }
                return spawn(opts)
            end
            "#,
        )
        .await;

        let first = h.prompt("start the background writer", json!({})).await.unwrap();
        assert_eq!(first["text"], "parent turn 1 done", "{first}");
        let second = h.prompt("change f.txt in the parent", json!({})).await.unwrap();
        assert_eq!(second["text"], "parent turn 2 done", "{second}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "C\n", "the parent's turns must have written C");

        let id: String = eval(
            &h,
            r#"
            local id
            for _, info in ipairs(mare.subagent.list()) do
                if info.status == "running" then id = info.subagent_id end
            end
            assert(id, "the background subagent is not running")
            return id
            "#,
        )
        .await;
        std::fs::write(&gate, "go").unwrap();
        let (status, messages): (String, String) = eval(
            &h,
            &format!(
                r#"
                local res = mare.subagent.wait({id:?}, {{ timeout_ms = 30000 }})
                return res.status, mare.json.encode(res.messages or {{}})
                "#
            ),
        )
        .await;
        assert_eq!(status, "completed", "background subagent {id} did not complete: {messages}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "D\n", "child messages: {messages}");

        // each turn's diff is its own recorded result, including turn 2's C that no later
        // turn backed up as a baseline
        let (diffs, first_old, first_new, second_old, second_new): (usize, String, String, String, String) = eval(
            &h,
            r#"
            local list = CH:diffs()
            assert(#list == 2, "expected 2 turns with changes, got " .. #list)
            return #list, list[1].files[1].old, list[1].files[1].new,
                list[2].files[1].old, list[2].files[1].new
            "#,
        )
        .await;
        assert_eq!(diffs, 2);
        assert_eq!(
            (first_old.as_str(), first_new.as_str()),
            ("A\n", "D\n"),
            "turn 1's diff must end with the subagent's own result"
        );
        assert_eq!(
            (second_old.as_str(), second_new.as_str()),
            ("B\n", "C\n"),
            "turn 2's diff must be its own B -> C change, not C -> D or B -> D"
        );

        // rewinding only turn 2 cannot undo the earlier turn's write that happened afterwards:
        // report it as interleaved, never as an outside edit and never overwrite it (even forced)
        for force in ["", "force = true"] {
            let (restored, conflicts, interleaved, kept): (usize, usize, usize, String) = eval(
                &h,
                &format!(
                    r#"local t = mare.snapshot.turns()[2].turn
                       local r = CH:rewind(t, {{ {force} }})
                       return #r.restored, #r.conflicts, #r.interleaved, mare.fs.read({:?}) or """#,
                    f
                ),
            )
            .await;
            assert_eq!(conflicts, 0, "force={force}: not an outside edit");
            assert_eq!(interleaved, 1, "force={force}: the interleaved write must be reported");
            assert_eq!(restored, 0, "force={force}: it must not be restored");
            assert_eq!(kept, "D\n", "force={force}: the subagent's write must stay");
        }

        // rewinding turn 1 covers both turns and restores the original A
        let (restored, conflicts, interleaved, body): (usize, usize, usize, String) = eval(
            &h,
            r#"local r = CH:rewind(mare.snapshot.turns()[1].turn, {})
               return #r.restored, #r.conflicts, #r.interleaved, mare.fs.read(mare.snapshot.turns()[1].files[1].path) or """#,
        )
        .await;
        assert_eq!((restored, conflicts, interleaved), (1, 0, 0));
        assert_eq!(body, "A\n");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "A\n");
        h.shutdown().await;
    })
    .await
}

/// A subagent delete after a later parent write is a completed write of the originating turn:
/// `/diff` shows the deletion there and rewinding only the later turn reports it as interleaved
/// (not an outside edit) and leaves the file deleted, even when forced.
#[tokio::test]
async fn cross_turn_subagent_delete_is_interleaved_and_diffed() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("f.txt");
        let gate = env.cwd.join("child-gate");
        std::fs::write(&f, "A\n").unwrap();
        install_write_gate_plugin(&env);

        let child_script = json!([
            { "tool_calls": [{ "name": "write_gate", "arguments": { "gate": gate } }] },
            { "tool_calls": [{ "name": "delete_file", "arguments": { "path": "f.txt" } }] },
            { "text": "child done" }
        ]);
        let parent_script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": {
                "prompt": "wait, then delete f.txt", "name": "bg-deleter", "wait": false } }] },
            { "text": "parent turn 1 done" },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "f.txt", "content": "B\n" } }] },
            { "text": "parent turn 2 done" }
        ]);
        let h =
            env.host().builtins(&["changes", "subagent", "agents"]).user_plugins().faux(parent_script).build().await;
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CHILD_SCRIPT", child_script.to_string());
        exec(
            &h,
            r#"
            local spawn = mare.subagent.start
            mare.subagent.start = function(opts)
                opts.config = { plugins = { ["provider-faux"] = { script_json = CHILD_SCRIPT } } }
                return spawn(opts)
            end
            "#,
        )
        .await;

        let first = h.prompt("start the background deleter", json!({})).await.unwrap();
        assert_eq!(first["text"], "parent turn 1 done", "{first}");
        let second = h.prompt("change f.txt in the parent", json!({})).await.unwrap();
        assert_eq!(second["text"], "parent turn 2 done", "{second}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "B\n");

        let id: String = eval(
            &h,
            r#"
            local id
            for _, info in ipairs(mare.subagent.list()) do
                if info.status == "running" then id = info.subagent_id end
            end
            assert(id, "the background subagent is not running")
            return id
            "#,
        )
        .await;
        std::fs::write(&gate, "go").unwrap();
        let (status, messages): (String, String) = eval(
            &h,
            &format!(
                r#"
                local res = mare.subagent.wait({id:?}, {{ timeout_ms = 30000 }})
                return res.status, mare.json.encode(res.messages or {{}})
                "#
            ),
        )
        .await;
        assert_eq!(status, "completed", "background subagent {id} did not complete: {messages}");
        assert!(!f.exists(), "the subagent must have deleted the file: {messages}");

        // turn 1 shows the deletion, turn 2 its own write
        let (diffs, first_old, first_new, second_old, second_new): (usize, String, String, String, String) = eval(
            &h,
            r#"
            local list = CH:diffs()
            assert(#list == 2, "expected 2 turns with changes, got " .. #list)
            return #list, list[1].files[1].old, list[1].files[1].new,
                list[2].files[1].old, list[2].files[1].new
            "#,
        )
        .await;
        assert_eq!(diffs, 2);
        assert_eq!((first_old.as_str(), first_new.as_str()), ("B\n", ""), "turn 1 must show the deletion");
        assert_eq!((second_old.as_str(), second_new.as_str()), ("A\n", "B\n"), "turn 2 must show its own write");

        for force in ["", "force = true"] {
            let (restored, conflicts, interleaved, kept): (usize, usize, usize, bool) = eval(
                &h,
                &format!(
                    r#"local r = CH:rewind(mare.snapshot.turns()[2].turn, {{ {force} }})
                       return #r.restored, #r.conflicts, #r.interleaved, mare.fs.exists({:?})"#,
                    f
                ),
            )
            .await;
            assert_eq!(conflicts, 0, "force={force}: a delete is not an outside edit");
            assert_eq!(interleaved, 1, "force={force}: the interleaved delete must be reported");
            assert_eq!(restored, 0, "force={force}: it must not be restored");
            assert!(!kept, "force={force}: the subagent's delete must stay");
        }
        let (restored, body): (usize, String) = eval(
            &h,
            &format!(
                r#"local r = CH:rewind(mare.snapshot.turns()[1].turn, {{}})
                   return #r.restored, mare.fs.read({:?}) or """#,
                f
            ),
        )
        .await;
        assert_eq!(restored, 1);
        assert_eq!(body, "A\n");
        h.shutdown().await;
    })
    .await
}

/// The reverse: a later turn deletes, then the earlier-turn subagent recreates. Rewinding the
/// later turn cannot remove a file it did not write; the recreation is reported as interleaved.
#[tokio::test]
async fn cross_turn_subagent_recreate_after_later_delete_is_interleaved() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("f.txt");
        let gate = env.cwd.join("child-gate");
        std::fs::write(&f, "A\n").unwrap();
        install_write_gate_plugin(&env);

        let child_script = json!([
            { "tool_calls": [{ "name": "write_gate", "arguments": { "gate": gate } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "f.txt", "content": "C\n" } }] },
            { "text": "child done" }
        ]);
        let parent_script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": {
                "prompt": "wait, then recreate f.txt", "name": "bg-writer", "wait": false } }] },
            { "text": "parent turn 1 done" },
            { "tool_calls": [{ "name": "delete_file", "arguments": { "path": "f.txt" } }] },
            { "text": "parent turn 2 done" }
        ]);
        let h =
            env.host().builtins(&["changes", "subagent", "agents"]).user_plugins().faux(parent_script).build().await;
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CHILD_SCRIPT", child_script.to_string());
        exec(
            &h,
            r#"
            local spawn = mare.subagent.start
            mare.subagent.start = function(opts)
                opts.config = { plugins = { ["provider-faux"] = { script_json = CHILD_SCRIPT } } }
                return spawn(opts)
            end
            "#,
        )
        .await;

        let first = h.prompt("start the background writer", json!({})).await.unwrap();
        assert_eq!(first["text"], "parent turn 1 done", "{first}");
        let second = h.prompt("delete f.txt in the parent", json!({})).await.unwrap();
        assert_eq!(second["text"], "parent turn 2 done", "{second}");
        assert!(!f.exists(), "the parent's later turn must have deleted the file");

        let id: String = eval(
            &h,
            r#"
            local id
            for _, info in ipairs(mare.subagent.list()) do
                if info.status == "running" then id = info.subagent_id end
            end
            assert(id, "the background subagent is not running")
            return id
            "#,
        )
        .await;
        std::fs::write(&gate, "go").unwrap();
        let (status, messages): (String, String) = eval(
            &h,
            &format!(
                r#"
                local res = mare.subagent.wait({id:?}, {{ timeout_ms = 30000 }})
                return res.status, mare.json.encode(res.messages or {{}})
                "#
            ),
        )
        .await;
        assert_eq!(status, "completed", "background subagent {id} did not complete: {messages}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "C\n", "child messages: {messages}");

        let (diffs, first_old, first_new, second_old, second_new): (usize, String, String, String, String) = eval(
            &h,
            r#"
            local list = CH:diffs()
            assert(#list == 2, "expected 2 turns with changes, got " .. #list)
            return #list, list[1].files[1].old, list[1].files[1].new,
                list[2].files[1].old, list[2].files[1].new
            "#,
        )
        .await;
        assert_eq!(diffs, 2);
        assert_eq!((first_old.as_str(), first_new.as_str()), ("", "C\n"), "turn 1 must show the recreation");
        assert_eq!((second_old.as_str(), second_new.as_str()), ("A\n", ""), "turn 2 must show the deletion");

        for force in ["", "force = true"] {
            let (restored, conflicts, interleaved, kept): (usize, usize, usize, String) = eval(
                &h,
                &format!(
                    r#"local r = CH:rewind(mare.snapshot.turns()[2].turn, {{ {force} }})
                       return #r.restored, #r.conflicts, #r.interleaved, mare.fs.read({:?}) or """#,
                    f
                ),
            )
            .await;
            assert_eq!(conflicts, 0, "force={force}: not an outside edit");
            assert_eq!(interleaved, 1, "force={force}: the recreated file must be reported");
            assert_eq!(restored, 0, "force={force}: it must not be removed");
            assert_eq!(kept, "C\n", "force={force}: the subagent's file must stay");
        }
        let (restored, body): (usize, String) = eval(
            &h,
            &format!(
                r#"local r = CH:rewind(mare.snapshot.turns()[1].turn, {{}})
                   return #r.restored, mare.fs.read({:?}) or """#,
                f
            ),
        )
        .await;
        assert_eq!(restored, 1);
        assert_eq!(body, "A\n");
        h.shutdown().await;
    })
    .await
}

/// A delete followed by a recreate in the same turn ends as content: `/diff` must show A -> B,
/// not A -> empty, and neither `deleted` nor `unavailable` may survive the later record.
#[tokio::test]
async fn same_turn_delete_then_recreate_diffs_the_final_content() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("f.txt");
        std::fs::write(&f, "A\n").unwrap();
        install_write_gate_plugin(&env);
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "delete_file", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "create_file", "arguments": { "path": "f.txt", "content": "B\n" } }] },
            { "text": "done" }
        ]);
        let h = env.host().builtins(&["changes", "subagent", "agents"]).user_plugins().faux(script).build().await;
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());

        let res = h.prompt("delete then recreate f.txt", json!({})).await.unwrap();
        assert_eq!(res["text"], "done", "{res}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "B\n");

        let (turns, old, new, deleted, unavailable): (usize, String, String, bool, bool) = eval(
            &h,
            r#"
            local list = CH:diffs()
            assert(#list == 1, "expected 1 turn with changes, got " .. #list)
            local d = mare.snapshot.turns()[1].files[1]
            return #list, list[1].files[1].old, list[1].files[1].new,
                d.deleted == true, d.unavailable == true
            "#,
        )
        .await;
        assert_eq!(turns, 1);
        assert_eq!((old.as_str(), new.as_str()), ("A\n", "B\n"), "the final content must be shown, not the delete");
        assert!(!deleted, "the recreated file must not stay marked deleted");
        assert!(!unavailable, "the recreated file must not stay marked unavailable");
        h.shutdown().await;
    })
    .await
}

/// When the cap trims an old turn's baseline, `/diff` marks that turn's change unavailable
/// instead of showing its deleted backup as an empty file (a whole-file addition).
#[tokio::test]
async fn trimmed_diff_baseline_is_marked_unavailable() {
    local(async {
        let env = TestEnv::new().await;
        let f = env.cwd.join("f.txt");
        std::fs::write(&f, "a".repeat(1000)).unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "f.txt", "content": "b".repeat(1000) } }] },
            { "text": "turn 1 done" },
            { "tool_calls": [{ "name": "read", "arguments": { "path": "f.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "f.txt", "content": "c".repeat(1000) } }] },
            { "text": "turn 2 done" }
        ]);
        let h = env
            .host()
            .builtins(&["changes", "commands"])
            .config(json!({ "plugins": { "changes": { "cap_bytes": 2500 } } }))
            .faux(script)
            .build()
            .await;
        expose(&h);
        global(&h, "CH", h.service_table("changes").unwrap());

        assert_eq!(h.prompt("write b", json!({})).await.unwrap()["text"], "turn 1 done");
        assert_eq!(h.prompt("write c", json!({})).await.unwrap()["text"], "turn 2 done");

        let (turns, first_unavailable, second_unavailable): (usize, bool, bool) = eval(
            &h,
            r#"
            local list = CH:diffs()
            assert(#list == 2, "expected 2 turns with changes, got " .. #list)
            return #list, list[1].files[1].unavailable == true, list[2].files[1].unavailable == true
            "#,
        )
        .await;
        assert_eq!(turns, 2);
        assert!(first_unavailable, "the trimmed baseline must be reported, not shown as an empty file");
        assert!(!second_unavailable, "the newest turn's baseline is still backed up");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn subagent_shell_command_marks_parent_turn_and_persists_across_reopen() {
    local(async {
        let env = TestEnv::new().await;

        let parent_script = json!([
            {
                "tool_calls": [{
                    "name": "subagent",
                    "arguments": {
                        "prompt": "write a file and run bash",
                        "name": "shell-worker",
                        "wait": true
                    }
                }]
            },
            { "text": "parent done" }
        ]);
        let child_script = json!([
            {
                "tool_calls": [
                    { "name": "write", "arguments": { "path": "sub-shell.txt", "content": "from subagent\n" } },
                    { "name": "bash", "arguments": { "command": "echo subagent-shell" } }
                ]
            },
            { "text": "child shell done" }
        ]);

        let h = env.host().builtins(&["changes", "subagent", "agents"]).faux(parent_script).build_exposed().await;
        global(&h, "CHILD_SCRIPT", child_script.to_string());
        exec(
            &h,
            r#"
            local spawn = mare.subagent.start
            mare.subagent.start = function(opts)
                opts.config = { plugins = { ["provider-faux"] = { script_json = CHILD_SCRIPT } } }
                return spawn(opts)
            end
            "#,
        )
        .await;

        let res = h.prompt("delegate shell work", json!({})).await.unwrap();
        assert_eq!(res["text"], "parent done", "parent prompt failed: {res}");
        let sub_file = env.cwd.join("sub-shell.txt");
        assert_eq!(std::fs::read_to_string(&sub_file).unwrap(), "from subagent\n");

        global(&h, "CH", h.service_table("changes").unwrap());
        let (session_path, turn_id, shell_before): (String, String, bool) = eval(
            &h,
            r#"
            local turns = CH:turns()
            assert(#turns == 1, "expected 1 turn, got " .. #turns)
            return S:info().path, turns[1].turn, turns[1].shell == true
            "#,
        )
        .await;
        assert!(shell_before, "parent turn must inherit shell=true when a subagent runs bash");
        h.shutdown().await;

        let h2 = env.host().builtins(&["changes"]).faux(json!([])).build_exposed().await;
        global(&h2, "CH", h2.service_table("changes").unwrap());
        global(&h2, "P", session_path);
        global(&h2, "TID", turn_id);
        let shell_after: bool = eval(
            &h2,
            r#"
            S:load({ path = P })
            local turns = CH:turns()
            assert(#turns == 1, "expected 1 turn after reopen, got " .. #turns)
            local r = CH:rewind(TID, {})
            assert(#r.restored == 1, "expected 1 restored file after reopen, got " .. #r.restored)
            return turns[1].shell == true
            "#,
        )
        .await;
        assert!(shell_after, "subagent shell warning must persist across session reopen");
        assert!(!sub_file.exists(), "subagent file must be removed by rewind after session reopen");
        h2.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn repro_232_rewind_restores_prompt_text_for_queued_turn() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "ATTACHED_FILE_BODY_MUST_NOT_ENTER_EDITOR\n").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "queued.txt", "content": "from queued turn\n" } }] },
            { "text": "queued turn done" }
        ]);
        let h = env.host().builtins(&["changes", "commands", "file-ref"]).faux(script).build_exposed().await;
        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CMD", h.service_table("commands").unwrap());

        let (turn_id, label, editor_text): (String, String, Option<String>) = eval(
            &h,
            r#"
            local q1 = A:prompt("check @a.txt", { queue_only = true })
            assert(q1 and q1.status == "queued", "expected queued status, got " .. mare.json.encode(q1))
            local q2 = A:prompt("second queued line", { queue_only = true })
            assert(q2 and q2.status == "queued", "expected queued status, got " .. mare.json.encode(q2))
            local started = A:continue()
            assert(started and started.turn_id, "expected turn_id from continue")
            A:wait(started.turn_id)

            local turns = CH:turns()
            assert(#turns == 1, "expected 1 snapshot turn, got " .. #turns)
            local lbl = turns[1].label

            local step = 0
            mare.g.restored_editor = nil
            mare.ui.connected = function() return true end
            mare.ui.notify = function() end
            mare.ui.set_editor = function(t) mare.g.restored_editor = t end
            mare.ui.select = function()
                step = step + 1
                if step == 1 then return 1 end -- pick the queued turn
                return 2 -- "Restore files and the conversation" (both)
            end
            CMD:run("/rewind")
            return started.turn_id, lbl, mare.g.restored_editor
            "#,
        )
        .await;

        assert!(!env.cwd.join("queued.txt").exists(), "rewind should still remove queued.txt");
        let restored = editor_text.as_deref().unwrap_or("");
        assert!(
            !restored.contains("ATTACHED_FILE_BODY_MUST_NOT_ENTER_EDITOR"),
            "restored draft must use original queued prompt text, not file-ref transformed message body: {restored:?}"
        );
        assert_eq!(
            restored, "check @a.txt\nsecond queued line",
            "expected queued turn ({turn_id}) to restore original queued prompts in submission order; label={label:?}"
        );
        assert!(
            label.contains("check @a.txt"),
            "expected rewind turn label to reflect original queued prompt; label={label:?}"
        );
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn rewind_restores_full_queued_draft_exceeding_2000_bytes() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "long.txt", "content": "from long queued turn\n" } }] },
            { "text": "long queued turn done" }
        ]);
        let h = env.host().builtins(&["changes", "commands"]).faux(script).build_exposed().await;
        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CMD", h.service_table("commands").unwrap());

        let first = "A".repeat(1200);
        let second = "B".repeat(1200);
        let expected = format!("{first}\n{second}");
        global(&h, "FIRST_DRAFT", first);
        global(&h, "SECOND_DRAFT", second);

        let (label, editor_text): (String, Option<String>) = eval(
            &h,
            r#"
            local q1 = A:prompt(FIRST_DRAFT, { queue_only = true })
            assert(q1 and q1.status == "queued", mare.json.encode(q1))
            local q2 = A:prompt(SECOND_DRAFT, { queue_only = true })
            assert(q2 and q2.status == "queued", mare.json.encode(q2))
            local started = A:continue()
            assert(started and started.turn_id, "expected turn_id from continue")
            A:wait(started.turn_id)

            local turns = CH:turns()
            assert(#turns == 1, "expected 1 snapshot turn, got " .. #turns)
            local lbl = turns[1].label

            local step = 0
            mare.g.restored_editor = nil
            mare.ui.connected = function() return true end
            mare.ui.notify = function() end
            mare.ui.set_editor = function(t) mare.g.restored_editor = t end
            mare.ui.select = function()
                step = step + 1
                if step == 1 then return 1 end
                return 2 -- "Restore files and the conversation" (both)
            end
            CMD:run("/rewind")
            return lbl, mare.g.restored_editor
            "#,
        )
        .await;

        assert!(!env.cwd.join("long.txt").exists(), "rewind should remove long.txt");
        assert!(label.len() <= 80, "turn label should remain compact/truncated: len={}", label.len());
        let restored = editor_text.as_deref().unwrap_or("");
        assert_eq!(
            restored.len(),
            expected.len(),
            "restored queued draft must not be truncated at 2,000 bytes (got {} vs {})",
            restored.len(),
            expected.len()
        );
        assert_eq!(restored, expected, "restored queued draft must preserve full original text");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn rewind_replaces_cached_queued_text_when_edited_to_empty_image_only() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "img-only.txt", "content": "turn 1\n" } }] },
            { "text": "turn 1 done" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "edited.txt", "content": "turn 2\n" } }] },
            { "text": "turn 2 done" }
        ]);
        let h = env.host().builtins(&["changes", "commands"]).faux(script).build_exposed().await;
        global(&h, "CH", h.service_table("changes").unwrap());
        global(&h, "CMD", h.service_table("commands").unwrap());

        let (lbl1, restored1, lbl2, restored2): (String, Option<String>, String, Option<String>) = eval(
            &h,
            r#"
            -- 1. Queue text prompt, then edit it via update_queued to an image-only prompt (text == "").
            local q1 = A:prompt("old prompt that must not survive edit", { queue_only = true })
            assert(q1 and q1.status == "queued", mare.json.encode(q1))
            local png = mare.crypto.base64_encode("PNG-IMAGE-ONLY")
            A:update_queued(q1.input_id, {
                input = { { type = "image", mime = "image/png", data = png } },
            })
            local t1 = A:continue()
            assert(t1 and t1.turn_id, "expected turn_id for turn 1")
            A:wait(t1.turn_id)

            local turns1 = CH:turns()
            assert(#turns1 == 1, "expected 1 snapshot turn, got " .. #turns1)
            local l1 = turns1[1].label

            local step = 0
            mare.g.restored1 = nil
            mare.ui.connected = function() return true end
            mare.ui.notify = function() end
            mare.ui.set_editor = function(t) mare.g.restored1 = t end
            mare.ui.select = function()
                step = step + 1
                if step == 1 then return 1 end
                return 2 -- "Restore files and the conversation"
            end
            CMD:run("/rewind")

            -- 2. Queue text prompt, edit it to replacement text, consume, and rewind: must restore new text only.
            local q2 = A:prompt("stale queued draft", { queue_only = true })
            assert(q2 and q2.status == "queued", mare.json.encode(q2))
            A:update_queued(q2.input_id, { input = "updated queued draft" })
            local t2 = A:continue()
            assert(t2 and t2.turn_id, "expected turn_id for turn 2")
            A:wait(t2.turn_id)

            local turns2 = CH:turns()
            assert(#turns2 >= 1, "expected snapshot turn for turn 2, got " .. #turns2)
            local l2 = turns2[#turns2].label

            step = 0
            mare.g.restored2 = nil
            mare.ui.set_editor = function(t) mare.g.restored2 = t end
            CMD:run("/rewind")

            return l1, mare.g.restored1, l2, mare.g.restored2
            "#,
        )
        .await;

        assert!(!env.cwd.join("img-only.txt").exists(), "rewind should remove img-only.txt");
        assert!(
            !lbl1.contains("old prompt"),
            "turn label for image-only edited queued item must not retain deleted old text: {lbl1:?}"
        );
        assert_eq!(restored1, None, "rewinding an image-only edited queued turn must not restore deleted old text");

        assert!(!env.cwd.join("edited.txt").exists(), "rewind should remove edited.txt");
        assert!(lbl2.contains("updated queued draft"), "turn label should reflect edited text: {lbl2:?}");
        assert_eq!(
            restored2.as_deref(),
            Some("updated queued draft"),
            "rewinding an edited queued turn must restore updated text, not stale text"
        );
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn repro_233_rewind_warns_when_later_turn_in_suffix_ran_shell() {
    local(async {
        let env = TestEnv::new().await;
        let fa = env.cwd.join("a.txt");
        let shell_out = env.cwd.join("shell-only.txt");
        std::fs::write(&fa, "v1\n").unwrap();

        let script = json!([
            // Turn 1: file tool edit only (no shell commands).
            { "tool_calls": [{ "name": "read", "arguments": { "path": "a.txt" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "turn1\n" } }] },
            { "text": "turn 1 done" },
            // Turn 2: shell-only turn with unrecorded disk edit (no file tools -> filtered from changes:turns()).
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "printf 'from-shell\\n' > shell-only.txt" } }] },
            { "text": "turn 2 done" }
        ]);
        let h = env.host().builtins(&["changes", "commands"]).faux(script).build_exposed().await;
        h.prompt("first edit only", json!({})).await.unwrap();
        h.prompt("second turn side effect", json!({})).await.unwrap();

        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "turn1\n");
        assert_eq!(std::fs::read_to_string(&shell_out).unwrap(), "from-shell\n");

        global(&h, "CMD", h.service_table("commands").unwrap());
        global(&h, "CH", h.service_table("changes").unwrap());
        let (confirm_msgs, direct_confirm_msg, notes): (Vec<String>, String, Vec<String>) = eval(
            &h,
            r#"
            local confirms = {}
            local notes = {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, level)
                notes[#notes + 1] = tostring(level or "info") .. ":" .. tostring(msg)
            end
            mare.ui.select = function(opts)
                if tostring(opts.title or ""):find("Rewind to before which turn?", 1, true) then
                    for idx, item in ipairs(opts.items or {}) do
                        if tostring(item.label or ""):find("first edit only", 1, true) then
                            return idx
                        end
                    end
                end
                return 1 -- "Restore files"
            end
            mare.ui.confirm = function(msg)
                confirms[#confirms + 1] = tostring(msg)
                return false
            end
            -- 1. Interactive /rewind: pre-restore confirmation warns about shell modifications and
            --    declining leaves tracked files untouched.
            CMD:run("/rewind")
            assert(mare.fs.read(mare.cwd .. "/a.txt") == "turn1\n", "declining shell confirm must not modify a.txt")

            -- 2. Direct /rewind <turn> (skips turn menu): still warns BEFORE restoring files.
            local t1 = CH:turns()[1].turn
            local direct_msg = ""
            mare.ui.confirm = function(msg)
                direct_msg = tostring(msg)
                return false
            end
            CMD:run("/rewind " .. t1)
            assert(mare.fs.read(mare.cwd .. "/a.txt") == "turn1\n", "declining direct /rewind <turn> must not modify a.txt")

            -- 3. Confirming direct /rewind <turn> restores tracked files while shell-only file remains.
            mare.ui.confirm = function(msg)
                confirms[#confirms + 1] = tostring(msg)
                return true
            end
            CMD:run("/rewind " .. t1)
            return confirms, direct_msg, notes
            "#,
        )
        .await;

        assert_eq!(std::fs::read_to_string(&fa).unwrap(), "v1\n");
        assert!(shell_out.exists(), "unrecorded shell-only edit remains on disk after rewind");
        assert!(
            confirm_msgs.iter().any(|m| m.to_ascii_lowercase().contains("shell") && m.contains("remain on disk")),
            "expected pre-restore confirmation warning before file restore; confirm_msgs={confirm_msgs:?}"
        );
        assert!(
            direct_confirm_msg.to_ascii_lowercase().contains("shell") && direct_confirm_msg.contains("remain on disk"),
            "expected direct /rewind <turn> to show pre-restore shell warning; direct_confirm_msg={direct_confirm_msg:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("Rewind cancelled")),
            "expected cancel notice when declining shell confirmation; notes={notes:?}"
        );
        h.shutdown().await;
    })
    .await
}

/// Issue #879: shell-only turns are flagged in `/diff` and explained cleanly in `/rewind`
/// instead of reporting "No file changes by tools in this session yet".
#[cfg(unix)]
#[tokio::test]
async fn diff_and_rewind_surface_shell_only_turns_clearly() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "echo hi > shell_out.txt" } }] },
            { "text": "shell done" }
        ]);
        let h = env.host().builtins(&["changes", "commands"]).faux(script).build_exposed().await;
        h.prompt("run shell command only", json!({})).await.unwrap();
        assert!(env.cwd.join("shell_out.txt").exists());

        global(&h, "CMD", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"
            DIFF_TITLE, DIFF_BODY = "", ""
            DIFF_NOTES = {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, level)
                DIFF_NOTES[#DIFF_NOTES + 1] = tostring(level or "info") .. ":" .. tostring(msg)
            end
            mare.ui.overlay = function(t, node)
                DIFF_TITLE = tostring(t or "")
                DIFF_BODY = mare.ui.render_text(node, 100)
            end
            CMD:run("/diff")
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "/diff overlay to render", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return DIFF_TITLE ~= ''").await }
        })
        .await;
        exec(
            &h,
            r#"
            REWIND_ITEMS = {}
            mare.ui.select = function(opts)
                if tostring(opts.title or ""):find("Rewind to before which turn?", 1, true) then
                    REWIND_ITEMS = opts.items or {}
                end
                return nil
            end
            CMD:run("/rewind")
            "#,
        )
        .await;
        wait_until(WAIT_SECS, "/rewind turn list", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #REWIND_ITEMS > 0").await }
        })
        .await;
        let (overlay_title, overlay_body, rewind_detail): (String, String, String) =
            eval(&h, "return DIFF_TITLE, DIFF_BODY, tostring(REWIND_ITEMS[1] and REWIND_ITEMS[1].detail or '')").await;

        assert_eq!(overlay_title, "Changes by turn");
        assert!(
            overlay_body.contains("ran shell commands") && overlay_body.contains("shell commands only"),
            "/diff must flag shell-only turns:\n{overlay_body}"
        );
        assert!(
            rewind_detail.contains("shell commands only") && rewind_detail.contains("not rolled back"),
            "/rewind must list shell-only turns with side-effect note; got {rewind_detail:?}"
        );
        h.shutdown().await;
    })
    .await
}

/// Issue #1015: `/rewind` must include shell-only turns (with a note that shell side effects are
/// not rolled back) and allow rewinding the conversation across them.
#[cfg(unix)]
#[tokio::test]
async fn rewind_includes_shell_only_turns_and_notes_unrestored_side_effects() {
    local(async {
        let env = TestEnv::new().await;
        let shell_out = env.cwd.join("shell_only_1015.txt");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "printf 'kept\\n' > shell_only_1015.txt" } }] },
            { "text": "shell turn done" }
        ]);
        let h = env.host().builtins(&["changes", "commands"]).faux(script).build_exposed().await;
        h.prompt("run shell only turn", json!({})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&shell_out).unwrap(), "kept\n");

        global(&h, "CMD", h.service_table("commands").unwrap());
        global(&h, "AG", h.service_table("agent").unwrap());
        let (turn_detail, shell_confirm, notes, msg_count): (String, String, Vec<String>, i64) = eval(
            &h,
            r#"
            local turn_detail, shell_confirm = "", ""
            local notes = {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(msg, level)
                notes[#notes + 1] = tostring(level or "info") .. ":" .. tostring(msg)
            end
            mare.ui.select = function(opts)
                local title = tostring(opts.title or "")
                if title:find("Rewind to before which turn?", 1, true) then
                    turn_detail = tostring(opts.items[1] and opts.items[1].detail or "")
                    return 1
                end
                return 2 -- Restore files and the conversation
            end
            mare.ui.confirm = function(msg)
                shell_confirm = tostring(msg)
                return true
            end
            CMD:run("/rewind")
            return turn_detail, shell_confirm, notes, #(AG:list_messages().data or {})
            "#,
        )
        .await;

        assert!(
            !turn_detail.is_empty() && turn_detail.to_ascii_lowercase().contains("shell"),
            "expected shell-only turn in /rewind picker with shell side-effect note; got detail={turn_detail:?}, notes={notes:?}"
        );
        assert!(
            shell_confirm.to_ascii_lowercase().contains("shell"),
            "expected shell side-effect confirmation before rewinding; got {shell_confirm:?}"
        );
        assert_eq!(msg_count, 0, "conversation must rewind to before the shell-only turn");
        assert_eq!(
            std::fs::read_to_string(&shell_out).unwrap(),
            "kept\n",
            "shell side effects on disk must remain untouched"
        );
        h.shutdown().await;
    })
    .await
}
