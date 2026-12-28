//! Approval keys, notification cards, exit prompts, and `mare.ui.select`/`input`/`editor` dialogs.

use super::*;

/// The approval keys: `y` allows once, `a` for the session —
/// whichever item is highlighted.
#[tokio::test]
async fn approval_keys_answer_without_moving_the_selection() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "wrote a" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "wrote b" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        t.until("the dialog", |s| s.contains("Allow once")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE); // on "Deny": the key still decides
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("a.txt").exists(), "y allowed it");
        t.submit("write b").await;
        t.until("the second dialog", |s| s.contains("Allow once")).await;
        t.key(KeyCode::Char('a'), Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("b.txt").exists(), "a allowed it (for the session)");
    })
    .await
}

/// A notification card never covers a popup (the startup "Permissions" toast hid the approval
/// dialog's preview pane) and never grows the live area for it: with a dialog open it shows only
/// in rows already above the dialog, else it waits and shows once the dialog closes.
#[tokio::test]
async fn notification_cards_stay_clear_of_an_open_dialog() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "PREVIEW-LINE" } }] },
            { "text": "wrote a" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 100, 30).await;
        t.submit("write a").await;
        t.until("the dialog", |s| s.contains("Allow once") && s.contains("PREVIEW-LINE")).await;
        let before = t.screen();
        exec(&t.vt.host, "mare.ui.notify('TOAST-MARK a notice while the dialog is open', 'info')").await;
        for _ in 0..5 {
            t.step().await;
        }
        let screen = t.screen();
        let rows: Vec<&str> = screen.lines().collect();
        let allow = rows.iter().position(|l| l.contains("Allow once")).unwrap();
        let top =
            (0..allow).rev().find(|&i| rows[i].trim_start().starts_with('╭') && !rows[i].starts_with("    ")).unwrap();
        assert!(rows[top..].iter().all(|l| !l.contains("TOAST-MARK")), "no card over the dialog:\n{screen}");
        assert!(screen.contains("PREVIEW-LINE") && screen.contains("Deny and stop"), "{screen}");
        let at = |s: &str| s.lines().position(|l| l.contains("Allow once"));
        assert_eq!(at(&screen), at(&before), "the dialog didn't move:\n{before}\n---\n{screen}");
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        t.until("the card, once the dialog is gone", |s| s.contains("TOAST-MARK")).await;
    })
    .await
}

/// Exiting with a background job still running asks first and lists it; "no" stays, "yes"
/// leaves; without jobs Ctrl+D leaves at once.
#[cfg(unix)]
#[tokio::test]
async fn exit_with_running_background_jobs_asks_first() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        let jobs = t.vt.host.service_table("jobs").unwrap();
        t.vt.host.lua().globals().set("J", jobs).unwrap();
        t.vt.host
            .lua()
            .load(r#"JOB = J:start({ kind = "bash", description = "sleep 30", cmd = "sleep", args = { "30" }, background = true })"#)
            .exec_async()
            .await
            .unwrap();
        t.step().await;
        // the startup notice card would cover the dialog
        t.vt.dismiss_notices();
        t.key(KeyCode::Char('d'), Modifiers::CONTROL);
        t.until("the exit confirmation", |s| s.contains("1 background job is still") && s.contains("sleep 30")).await;
        assert!(!t.vt.quit_requested());
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("the dialog to close", |s| !s.contains("still running")).await;
        assert!(!t.vt.quit_requested(), "answering no stays");
        t.key(KeyCode::Char('d'), Modifiers::CONTROL);
        t.until("the exit confirmation again", |s| s.contains("still running")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        let end = Instant::now() + WAIT;
        while !t.vt.quit_requested() {
            assert!(Instant::now() < end, "confirmed exit never quit; screen:\n{}", t.screen());
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await; // sleep-ok: bounded poll waiting for confirmed quit
        }
        t.vt.host.shutdown().await;
    })
    .await
}

/// Queued sub-agent approvals (`agent/approval-queue`) show waiting status with FIFO queue
/// order on the live `below-editor` task dock and clear once resolved.
#[tokio::test]
async fn waiting_child_approvals_show_one_line_at_the_bottom() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.host.emit_json("subagent/started", json!({ "subagent_id": "s1", "label": "explorer" })).await;
        t.vt.host.emit_json("subagent/started", json!({ "subagent_id": "s2", "label": "reviewer" })).await;
        let pending = json!({ "pending": [{ "subagent_id": "s1", "label": "explorer" }, { "subagent_id": "s2", "label": "reviewer" }] });
        t.vt.host.emit_json("agent/approval-queue", pending).await;
        t.until("dock waiting lines", |s| {
            s.contains("! explorer")
                && s.contains("Waiting for approval (#1)")
                && s.contains("! reviewer")
                && s.contains("Waiting for approval (#2)")
        })
        .await;
        t.vt.host.emit_json("agent/approval-queue", json!({ "pending": [] })).await;
        t.until("waiting cleared", |s| !s.contains("Waiting for approval")).await;
    })
    .await
}

/// With a waiting task in the `below-editor` dock, focusing via `<Down>` from the editor bottom
/// edge shows dock actions, and rebinding `<Left>` still toggles `/agents` when bound.
#[tokio::test]
async fn the_waiting_line_names_the_agents_key_when_one_is_bound() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        t.vt.host.emit_json("subagent/started", json!({ "subagent_id": "s1", "label": "explorer" })).await;
        let pending = json!({ "pending": [{ "subagent_id": "s1", "label": "explorer" }] });
        t.vt.host.emit_json("agent/approval-queue", pending).await;
        t.until("waiting row in dock", |s| s.contains("! explorer") && s.contains("Waiting for approval")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("dock focused actions", |s| s.contains("Enter to view · x to stop · Esc")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("dock unfocused", |s| !s.contains("Enter to view · x to stop")).await;
        // Default `<Left>` opens `/agents` when editor is empty.
        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("default <Left> opens /agents", |s| s.contains("Agents") && s.contains("sessions (/resume)")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("/agents closed", |s| !s.contains("sessions (/resume)")).await;

        // Unbinding `<Left>` and rebinding `"agents"` to `<M-a>` moves `/agents` to `<M-a>`.
        exec(
            &t.vt.host,
            r#"
            mare.keymap.set("editor", "<Left>", false)
            mare.keymap.set("editor", "<M-a>", "agents", { when = "editor_empty" })
            "#,
        )
        .await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        assert!(!t.screen().contains("sessions (/resume)"), "unbound <Left> must not open /agents");
        t.key(KeyCode::Char('a'), Modifiers::ALT);
        t.until("rebound <M-a> opens /agents", |s| s.contains("Agents") && s.contains("sessions (/resume)")).await;
    })
    .await
}

/// A key binding written as a coroutine of its own (`coroutine.wrap(function() … end)()`) can
/// wait on a dialog: the async wait passes through the inner coroutine (it used to end there —
/// the dialog opened, but its answer went nowhere).
#[tokio::test]
async fn a_key_binding_can_wait_on_a_dialog_from_a_nested_coroutine() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(
            &t.vt.host,
            r#"mare.keymap.set("editor", "<C-x>", function()
                 coroutine.wrap(function()
                   local ok = mare.ui.confirm("Nested?")
                   mare.task.sleep(1)
                   mare.g.nested = ok and "yes" or "no"
                 end)()
               end, { desc = "nested dialog test" })"#,
        )
        .await;
        t.step().await;
        t.ctrl('x');
        t.until("the dialog", |s| s.contains("Nested?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.until("the dialog to close", |s| !s.contains("Nested?")).await;
        let end = Instant::now() + WAIT;
        loop {
            t.step().await;
            if eval::<Option<String>>(&t.vt.host, "return mare.g.nested").await.as_deref() == Some("yes") {
                break;
            }
            assert!(Instant::now() < end, "the answer never reached the binding");
            tokio::time::sleep(Duration::from_millis(15)).await; // sleep-ok: bounded poll waiting for Lua binding result
        }
    })
    .await
}

/// `mare.ui.select{on_open=…}` (W4): `sel:update(items)` replaces the open select's items in
/// place — the search text, the searching state and the highlighted item (by id) stay — and the
/// answer is an index into the latest items. A search given up front opens in searching mode:
/// the first Esc clears it, the second closes the select.
#[tokio::test]
async fn an_open_select_updates_its_items_in_place() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R = { mare.ui.select({
                   title = "Pick one",
                   items = { { item_id = "a", label = "alpha" }, { item_id = "b", label = "beta" }, { item_id = "c", label = "gamma" } },
                   on_open = function(sel) H = sel end,
                 }) }
               end)"#,
        )
        .await;
        t.until("the select", |s| s.contains("Pick one") && s.contains("gamma")).await;
        // search "a" (every item matches), then move to beta
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("a");
        t.key(KeyCode::Down, Modifiers::NONE);
        t.step().await;
        exec(
            &t.vt.host,
            r#"OPEN = H:update({ { item_id = "n", label = "a new one" }, { item_id = "c", label = "gamma" }, { item_id = "b", label = "beta (renamed)" } })"#,
        )
        .await;
        t.until("the new items", |s| s.contains("a new one") && s.contains("beta (renamed)")).await;
        assert!(!t.screen().contains("alpha"), "{}", t.screen());
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the select closed", |s| !s.contains("Pick one")).await;
        let answer: (Option<i64>, bool, bool) = eval(&t.vt.host, "return R and R[1], OPEN, H:update({ 'x' })").await;
        assert_eq!(answer, (Some(3), true, false), "beta (renamed) is the 3rd new item; closed: no update");

        // a search given up front: Esc clears it first
        exec(
            &t.vt.host,
            r#"R2 = nil
               mare.task.spawn(function() R2 = { mare.ui.select({ title = "Prefilled", items = { "one", "two" }, filter = "tw" }) } end)"#,
        )
        .await;
        t.until("the prefilled select", |s| s.contains("Prefilled") && s.contains("two") && !s.contains("one")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the cleared search", |s| s.contains("Prefilled") && s.contains("one")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("closed", |s| !s.contains("Prefilled")).await;
        assert!(eval::<bool>(&t.vt.host, "return R2 ~= nil and R2[1] == nil").await);
    })
    .await
}

#[tokio::test]
async fn multi_select_keeps_checked_items_by_id_across_updates_and_tabs() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R = { mare.ui.select({ title = 'Choose items', multi = true,
                   tabs = {
                     { name = 'First', items = { { item_id = 'a', label = 'alpha' }, { item_id = 'b', label = 'beta' } } },
                     { name = 'Second', items = { { item_id = 'c', label = 'charlie' }, { item_id = 'd', label = 'delta' } } },
                   },
                   on_open = function(handle) H = handle end,
                 }) }
               end)"#,
        )
        .await;
        t.until("the first tab", |s| s.contains("Choose items") && s.contains("alpha")).await;
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.until("alpha checked", |s| s.contains("[x] alpha")).await;
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("the second tab", |s| s.contains("charlie")).await;
        t.key(KeyCode::Char(' '), Modifiers::NONE);
        t.until("charlie checked", |s| s.contains("[x] charlie")).await;
        exec(
            &t.vt.host,
            r#"H:update({ tabs = {
                 { name = 'First', items = { { item_id = 'b', label = 'beta' }, { item_id = 'a', label = 'alpha renamed' } } },
                 { name = 'Second', items = { { item_id = 'new', label = 'new item' }, { item_id = 'c', label = 'charlie renamed' } } },
               } })"#,
        )
        .await;
        t.until("updated second tab", |s| s.contains("charlie renamed") && s.contains("new item")).await;
        let screen = t.screen();
        assert!(screen.contains("[x] charlie renamed") && screen.contains("[ ] new item"), "{screen}");
        t.key(KeyCode::BackTab, Modifiers::SHIFT);
        t.until("updated first tab", |s| s.contains("alpha renamed") && s.contains("beta")).await;
        let screen = t.screen();
        assert!(screen.contains("[x] alpha renamed") && screen.contains("[ ] beta"), "{screen}");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the picker closed", |s| !s.contains("Choose items")).await;
        assert_eq!(eval::<(i64, i64)>(&t.vt.host, "return R[1][1], R[2]").await, (2, 1));
    })
    .await
}

/// An approval that arrives while the Ctrl+T transcript is open is drawn over the overlay and
/// answered there; the overlay stays open afterwards. Esc on the approval is the approval's Esc
/// (it doesn't close the overlay).
#[tokio::test]
async fn an_approval_shows_and_answers_over_the_open_transcript() {
    local(async {
        let write = |p: &str| json!([{ "name": "write", "arguments": { "path": p, "content": "X" } }]);
        let filler: String = (0..12)
            .map(|i| format!("UNDERLYING_TRANSCRIPT_ROW_{i:02} {}", "Z".repeat(60)))
            .collect::<Vec<_>>()
            .join("\n");
        let script = json!([
            { "text": filler, "delay_ms": 60, "tool_calls": write("a.txt") },
            { "text": "wrote a" },
            { "text": "about to write b.txt", "delay_ms": 60, "tool_calls": write("b.txt") },
            { "text": "stopped" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 100, 30).await;
        let cwd = t._env.cwd.clone();
        let in_transcript =
            |s: &str| s.contains("Transcript (expanded) — ↑/↓ PgUp/PgDn g/G, / search, y copy, Esc to close");

        t.submit("write a").await;
        t.ctrl('t');
        t.until("the transcript before the approval", |s| in_transcript(s) && !s.contains("Allow once")).await;
        t.until("the approval over the transcript", |s| in_transcript(s) && s.contains("Allow once")).await;
        let modal_screen = t.screen();
        let rows: Vec<&str> = modal_screen.lines().collect();
        let top = rows.iter().position(|r| r.contains("╭─ Allow write?")).expect("modal top border");
        let bot = rows[top..].iter().rposition(|r| r.contains('╰')).map(|i| top + i).expect("modal bottom border");
        for row in &rows[top..=bot] {
            let left_end = row.find(['╭', '│', '╰']).expect("left border");
            let right_start = row.rfind(['╮', '│', '╯']).expect("right border");
            let right_after = right_start + row[right_start..].chars().next().unwrap().len_utf8();
            assert!(
                row[..left_end].trim().is_empty() && row[right_after..].trim().is_empty(),
                "full-screen transcript rows behind modal must be blank outside borders:\n{row}\nfull:\n{modal_screen}"
            );
        }
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        assert!(cwd.join("a.txt").exists(), "y over the transcript allowed it; screen:\n{}", t.screen());
        t.until("still in the transcript, the dialog gone", |s| in_transcript(s) && !s.contains("Allow once")).await;

        // back to the editor for the next prompt, then the same with Esc
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the main screen", |s| !in_transcript(s)).await;
        t.submit("write b").await;
        t.ctrl('t');
        t.until("the second approval over the transcript", |s| in_transcript(s) && s.contains("Allow once")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Esc answered the approval, not the overlay", |s| in_transcript(s) && !s.contains("Allow once")).await;
        t.idle().await;
        assert!(!cwd.join("b.txt").exists(), "Esc on the approval must not allow the write");
        assert!(in_transcript(&t.screen()), "the overlay stays open:\n{}", t.screen());
    })
    .await
}

/// The same layering for the ask dialog and while a transcript search is being typed: the
/// approval comes over the search prompt, `n` and the reason go to the dialogs (not into the
/// query), and afterwards the transcript and its half-typed search are as they were. Decision
/// (2026-11-12): any modal is drawn over any overlay and takes the keys first.
#[tokio::test]
async fn the_ask_dialog_answers_over_a_transcript_search() {
    local(async {
        let write = json!([{ "name": "write", "arguments": { "path": "c.txt", "content": "X" } }]);
        let script = json!([
            { "text": "about to write c.txt", "delay_ms": 400, "tool_calls": write },
            { "text": "stopped" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 100, 30).await;
        let cwd = t._env.cwd.clone();
        let in_transcript =
            |s: &str| s.contains("Transcript (expanded) — ↑/↓ PgUp/PgDn g/G, / search, y copy, Esc to close");

        t.submit("write c").await;
        t.ctrl('t');
        t.until("the transcript", in_transcript).await;
        t.vt.type_str("/abo");
        t.until("the search prompt", |s| s.contains("/abo") && !s.contains("Allow once")).await;
        t.until("the approval over the search", |s| in_transcript(s) && s.contains("Allow once")).await;
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("the reason prompt over the transcript", |s| in_transcript(s) && s.contains("Tell the model why"))
            .await;
        t.vt.type_str("use scratch");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert!(!cwd.join("c.txt").exists(), "denied write must not run");
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        let messages: String = eval(&t.vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(messages.contains("denied by the user: use scratch. Do not retry"), "{messages}");
        // the overlay and its search are untouched: no key leaked into the query
        t.until("the search prompt again, the dialogs gone", |s| {
            in_transcript(s) && s.contains("/abo") && !s.contains("Tell the model why")
        })
        .await;
        assert!(!t.screen().contains("/abon"), "a dialog key reached the search:\n{}", t.screen());
        t.vt.type_str("ut");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the search still works", |s| s.contains("/about") && s.contains(" of ")).await;
    })
    .await
}

/// a select item's `lines` are drawn instead of its label (a card), the list scrolls by whole
/// cards keeping the highlighted one in full view, and the search still matches the label. Separately,
/// `title_right` ends the top border.
#[tokio::test]
async fn select_items_of_several_lines_scroll_and_search() {
    local(async {
        let mut t = Term::new(json!([]), 60, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"local items = {}
               for i = 1, 12 do
                 items[i] = { label = "session " .. i, lines = {
                   mare.ui.Line({ mare.ui.Span("card " .. i):hl("MareTitle"), mare.ui.Span("  2h ago") }),
                   "  ~/repo  main",
                   "  › first prompt " .. i,
                 } }
               end
               mare.task.spawn(function() R = { mare.ui.select({ title = "Cards", title_right = "Sort: Updated", items = items }) } end)"#,
        )
        .await;
        t.until("the cards", |s| s.contains("card 1  2h ago") && s.contains("› first prompt 1")).await;
        assert!(!t.screen().contains("session 1"), "the label is not drawn: {}", t.screen());
        assert!(t.screen().contains("Sort: Updated ─╮"), "title_right on the top border: {}", t.screen());
        for _ in 0..6 {
            t.key(KeyCode::Down, Modifiers::NONE);
        }
        t.until("card 7 in full view", |s| s.contains("card 7") && s.contains("› first prompt 7")).await;
        assert!(!t.screen().contains("card 1 "), "scrolled by whole cards: {}", t.screen());
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("session 12");
        t.until("only the matching card", |s| s.contains("› first prompt 12") && !s.contains("card 7")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("closed", |s| !s.contains("Cards")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R and R[1]").await, Some(12));
    })
    .await
}

/// Ctrl+C dismisses the top dialog with a reason. Esc remains an ordinary cancellation.
#[tokio::test]
async fn ctrl_c_interrupts_every_modal_and_esc_cancels() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        let cases = [
            ("select empty", "local v, err = mare.ui.select({ title = 'ReservedModal', items = {} }); R = { v = v, err = err }", false, false),
            ("select unselectable", "local v, err = mare.ui.select({ title = 'ReservedModal', items = { { label = 'h', header = true }, { label = 'x', disabled = true } } }); R = { v = v, err = err }", false, false),
            ("select searching", "local v, err = mare.ui.select({ title = 'ReservedModal', items = { 'one' }, filter = 'zz' }); R = { v = v, err = err }", true, false),
            ("select keys", "local v, err = mare.ui.select({ title = 'ReservedModal', items = { 'one' }, keys = { 'x' } }); R = { v = v, err = err }", false, false),
            ("input", "local v, err = mare.ui.input({ title = 'ReservedModal' }); R = { v = v, err = err }", false, false),
            ("editor", "local v, err = mare.ui.editor({ title = 'ReservedModal' }); R = { v = v, err = err }", false, false),
            ("confirm", "local v, err = mare.ui.confirm('ReservedModal', true); R = { v = v, err = err }", false, false),
            ("questions", "R = mare.ui.questions({ questions = { { question_id = 'q', question = 'ReservedModal', options = { { label = 'A' } } } } })", false, true),
        ];
        for (name, body, searching, questions) in cases {
            for interrupted in [true, false] {
                exec(&t.vt.host, &format!("R = 'pending'; mare.task.spawn(function() {body} end)")).await;
                t.until("modal open", |s| s.contains("ReservedModal")).await;
                if interrupted {
                    t.ctrl('c');
                } else {
                    t.key(KeyCode::Escape, Modifiers::NONE);
                    if searching {
                        t.step().await;
                        t.key(KeyCode::Escape, Modifiers::NONE);
                    }
                }
                t.until("modal closed", |s| !s.contains("ReservedModal")).await;
                let reason = if interrupted { "interrupted" } else { "cancelled" };
                let check = if questions {
                    format!("return type(R) == 'table' and R.dismissed == true and R.reason == '{reason}' and next(R.answers) == nil")
                } else {
                    format!("return type(R) == 'table' and R.v == nil and R.err == '{reason}'")
                };
                assert!(eval::<bool>(&t.vt.host, &check).await, "{name}: expected {reason}");
            }
        }

        exec(&t.vt.host, "R = 'pending'; mare.task.spawn(function() local v, err = mare.ui.select({ title = 'ReservedModal', items = { 'one' } }); R = { v = v, err = err } end)").await;
        t.until("select open", |s| s.contains("ReservedModal")).await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("help open", |s| s.contains("─ Keys ─")).await;
        t.ctrl('c');
        t.until("select restored", |s| s.contains("ReservedModal") && !s.contains("─ Keys ─")).await;
        assert!(eval::<bool>(&t.vt.host, "return R == 'pending'").await);
        t.ctrl('c');
        t.until("select closed", |s| !s.contains("ReservedModal")).await;
        assert!(eval::<bool>(&t.vt.host, "return type(R) == 'table' and R.v == nil and R.err == 'interrupted'").await);
    })
    .await
}

#[tokio::test]
async fn ctrl_c_closes_the_modal_then_the_transcript() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        expose(&t.vt.host);
        let in_transcript = |s: &str| s.contains("Transcript (expanded)");
        t.ctrl('t');
        t.until("transcript open", in_transcript).await;
        exec(&t.vt.host, "R = 'pending'; mare.task.spawn(function() local v, err = mare.ui.select({ title = 'ReservedModal', items = { 'one' } }); R = { v = v, err = err } end)").await;
        t.until("modal over transcript", |s| in_transcript(s) && s.contains("ReservedModal")).await;
        t.ctrl('c');
        t.until("modal closed", |s| in_transcript(s) && !s.contains("ReservedModal")).await;
        assert!(eval::<bool>(&t.vt.host, "return type(R) == 'table' and R.v == nil and R.err == 'interrupted'").await);
        t.ctrl('c');
        t.until("transcript closed", |s| !in_transcript(s) && s.contains("Ask mare")).await;
        assert!(!t.screen().contains("again to exit"));
    })
    .await
}

/// UI-CANCEL: `cancel` (`mare.Token`) closes open `ui.select`, `ui.input`, and `ui.confirm`
/// dialogs.
#[tokio::test]
async fn ui_cancel_closes_select_input_and_confirm_dialogs() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);

        // 1. ui.select cancelled while open -> nil, "cancelled"
        exec(
            &t.vt.host,
            r#"TOK = mare.task.token()
               R = "pending"
               mare.task.spawn(function()
                 local i, tab_or_err, key, flt = mare.ui.select({ title = "CancelSelect", items = { "a", "b" }, cancel = TOK })
                 R = { i = i, err = tab_or_err, key = key, flt = flt }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("CancelSelect")).await;
        exec(&t.vt.host, "TOK:cancel()").await;
        t.until("select closed by cancel", |s| !s.contains("CancelSelect")).await;
        assert!(eval::<bool>(&t.vt.host, "return type(R) == 'table' and R.i == nil and R.err == 'cancelled'").await);

        // 2. ui.input cancelled while open -> nil, "cancelled"
        exec(
            &t.vt.host,
            r#"TOK2 = mare.task.token()
               R2 = "pending"
               mare.task.spawn(function()
                 local v, err = mare.ui.input({ title = "CancelInput", cancel = TOK2 })
                 R2 = { v = v, err = err }
               end)"#,
        )
        .await;
        t.until("input open", |s| s.contains("CancelInput")).await;
        exec(&t.vt.host, "TOK2:cancel()").await;
        t.until("input closed by cancel", |s| !s.contains("CancelInput")).await;
        assert!(eval::<bool>(&t.vt.host, "return type(R2) == 'table' and R2.v == nil and R2.err == 'cancelled'").await);

        // 3. ui.confirm cancelled while open -> nil, "cancelled" (distinct from user choosing No -> false)
        exec(
            &t.vt.host,
            r#"TOK3 = mare.task.token()
               R3 = "pending"
               mare.task.spawn(function()
                 local ok, err = mare.ui.confirm("CancelConfirm?", true, { cancel = TOK3 })
                 R3 = { ok = ok, err = err }
               end)"#,
        )
        .await;
        t.until("confirm open", |s| s.contains("CancelConfirm?")).await;
        exec(&t.vt.host, "TOK3:cancel()").await;
        t.until("confirm closed by cancel", |s| !s.contains("CancelConfirm?")).await;
        assert!(eval::<bool>(&t.vt.host, "return type(R3) == 'table' and R3.ok == nil and R3.err == 'cancelled'").await);

        // 4. ui.select cancelled while on_open hangs -> modal closes and handle:is_open() == false
        exec(
            &t.vt.host,
            r#"TOK4 = mare.task.token()
               R4 = "pending"
               H_HANG = nil
               mare.task.spawn(function()
                 local i = mare.ui.select({
                   title = "HangOnOpen",
                   items = { "a", "b" },
                   cancel = TOK4,
                   on_open = function(sel)
                     H_HANG = sel
                     mare.task.sleep(60000)
                   end,
                 })
                 R4 = { i = i }
               end)"#,
        )
        .await;
        t.until("HangOnOpen open", |s| s.contains("HangOnOpen")).await;
        exec(&t.vt.host, "TOK4:cancel()").await;
        t.until("HangOnOpen closed by cancel", |s| !s.contains("HangOnOpen")).await;
        assert!(
            eval::<bool>(
                &t.vt.host,
                "return type(R4) == 'table' and R4.i == nil and H_HANG ~= nil and not H_HANG:is_open()"
            )
            .await
        );

        // 5. ui.select cancelled while on_highlight hangs -> modal closes cleanly
        exec(
            &t.vt.host,
            r#"TOK5 = mare.task.token()
               R5 = "pending"
               mare.task.spawn(function()
                 local i = mare.ui.select({
                   title = "HangHighlight",
                   items = { "a", "b" },
                   cancel = TOK5,
                   on_highlight = function()
                     mare.task.sleep(60000)
                   end,
                 })
                 R5 = { i = i }
               end)"#,
        )
        .await;
        t.until("HangHighlight open", |s| s.contains("HangHighlight")).await;
        exec(&t.vt.host, "TOK5:cancel()").await;
        t.until("HangHighlight closed by cancel", |s| !s.contains("HangHighlight")).await;
        assert!(eval::<bool>(&t.vt.host, "return type(R5) == 'table' and R5.i == nil").await);
    })
    .await
}

/// UI-ARGS: `ui.editor{prefill=...}` and `ui.input{default=...}` set initial editable text,
/// not `placeholder` (ref: `types/mare/ui.lua:387`, `ui.rs:540-555`).
#[tokio::test]
async fn ui_editor_prefill_and_input_default_set_initial_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);

        // 1. ui.editor prefill is returned on immediate Enter (not placeholder)
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 E1 = mare.ui.editor({ title = "EditPrefill", prefill = "hello world" })
               end)"#,
        )
        .await;
        t.until("editor open with prefill", |s| s.contains("EditPrefill") && s.contains("hello world")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("editor closed", |s| !s.contains("EditPrefill")).await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return E1").await.as_deref(), Some("hello world"));

        // 2. ui.editor prefill can be appended to
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 E2 = mare.ui.editor({ title = "EditAppend", prefill = "hello" })
               end)"#,
        )
        .await;
        t.until("editor 2 open", |s| s.contains("EditAppend") && s.contains("hello")).await;
        t.vt.type_str("!");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("editor 2 closed", |s| !s.contains("EditAppend")).await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return E2").await.as_deref(), Some("hello!"));

        // 3. ui.input default sets initial text
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 I1 = mare.ui.input({ title = "InputDefault", default = "abc", placeholder = "empty" })
               end)"#,
        )
        .await;
        t.until("input open with default", |s| s.contains("InputDefault") && s.contains("abc")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("input closed", |s| !s.contains("InputDefault")).await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return I1").await.as_deref(), Some("abc"));
    })
    .await
}

/// After `suggest_after` consecutive similar approvals, permissions offers to widen the
/// preset with a "Not now, don't ask for 7 days" choice persisted to state.json.
#[tokio::test]
async fn permission_streak_offer_supports_seven_day_snooze() {
    local(async {
        let cfg = json!({
            "plugins": {
                "permissions": {
                    "preset": "read-only",
                    "suggest_after": 2
                }
            }
        });
        let mut t = Term::with(json!([]), cfg, 90, 26).await;
        expose(&t.vt.host);
        exec(&t.vt.host, "mare.trusted = true").await;
        t.vt.dismiss_notices();

        let emit_two = r#"
            local bus = C.cordis:get("bus")
            for i = 1, 2 do
                bus:emit("pipeline/approval-decided", {
                    call = { id = "call-" .. tostring(i) .. "-" .. tostring(os.time()), name = "write", arguments = { path = "a.txt" } },
                    decision = "allow",
                    scope = "once",
                })
            end
        "#;
        exec(&t.vt.host, emit_two).await;
        t.until("wider preset suggestion dialog", |s| {
            s.contains("similar requests") && s.contains("7 days")
        })
        .await;

        // Move down to the "Not now — don't ask for 7 days" item and select it.
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("suggestion dialog closed", |s| !s.contains("similar requests")).await;

        // The choice is saved after the dialog closes (an async state.json write), so wait for it.
        let read_snooze = "local st = mare.state.read() or {}; return tonumber(st.permission_suggest_snooze_until) or 0";
        wait_until(WAIT_SECS, "snooze persisted in state.json", || {
            let h = t.vt.host.clone();
            async move { eval::<i64>(&h, read_snooze).await != 0 }
        })
        .await;
        let snooze_until: i64 = eval(&t.vt.host, read_snooze).await;
        let now: i64 = eval(&t.vt.host, "return os.time()").await;
        let delta = snooze_until - now;
        assert!(
            (6 * 86400..=8 * 86400).contains(&delta),
            "expected ~7-day snooze persisted in state.json, got delta={delta}s"
        );

        // Another streak of 2 approvals while snoozed must not reopen the dialog.
        exec(&t.vt.host, emit_two).await;
        for _ in 0..10 {
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await; // sleep-ok: negative-assertion ticks confirming snoozed approval suggestion stays hidden
        }
        assert!(
            !t.screen().contains("similar requests"),
            "snoozed suggestion must not prompt again within 7 days:\n{}",
            t.screen()
        );
    })
    .await
}

#[tokio::test]
async fn permission_streak_offer_switches_to_wider_preset_when_accepted() {
    local(async {
        let cfg = json!({
            "plugins": {
                "permissions": {
                    "preset": "read-only",
                    "suggest_after": 2
                }
            }
        });
        let mut t = Term::with(json!([]), cfg, 90, 26).await;
        expose(&t.vt.host);
        t.vt.dismiss_notices();

        // 1. Untrusted workspace suppresses the wider-preset offer, then live TUI acceptance switches to auto.
        exec(
            &t.vt.host,
            r#"
            local bus = C.cordis:get("bus")
            local function emit_streak(prefix)
                for i = 1, 2 do
                    bus:emit("pipeline/approval-decided", {
                        call = { id = prefix .. "-" .. tostring(i), name = "write", arguments = { path = "a.txt" } },
                        decision = "allow",
                        scope = "once",
                    })
                end
            end

            mare.trusted = false
            emit_streak("untrusted")

            mare.trusted = true
            local orig_select = mare.ui.select
            local err_tx, err_rx = mare.task.channel()
            mare.ui.select = function()
                err_tx:send(true)
                error("select unavailable")
            end
            emit_streak("select-err")
            assert(err_rx:recv() == true)
            mare.task.sleep(20)
            mare.ui.select = orig_select

            emit_streak("accept-call")
            "#,
        )
        .await;
        t.until("wider preset suggestion dialog", |s| s.contains("similar requests") && s.contains("Switch to auto"))
            .await;

        // Accept choice 1 ("Switch to auto") and confirm any follow-up confirmation modal.
        // On Windows default tier `read-only` displays `READ` while `auto` displays `PARTIAL`;
        // on Unix with full sandbox `auto` displays `AUTO`.
        let expected_badge = if cfg!(windows) { "PARTIAL" } else { "AUTO" };
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("suggestion accepted or confirmation shown", |s| !s.contains("similar requests")).await;
        t.until("confirmation shown or auto preset active", |s| {
            s.contains(expected_badge)
                || s.contains("Allow")
                || s.contains("Yes")
                || s.contains("Confirm")
                || s.contains("Switch")
        })
        .await;
        if !t.screen().contains(expected_badge) {
            t.key(KeyCode::Enter, Modifiers::NONE);
        }
        t.until("statusline reflects auto preset", |s| s.contains(expected_badge)).await;
        let cur: String = eval(&t.vt.host, "return C.cordis:get('permissions'):preset()").await;
        assert_eq!(cur, "auto", "preset did not switch to auto; screen:\n{}", t.screen());

        // 2. Failed preset switch from auto -> full-access surfaces a warning notification.
        exec(
            &t.vt.host,
            r#"
            local bus = C.cordis:get("bus")
            local warned_tx, warned_rx = mare.task.channel()
            local orig_select = mare.ui.select
            local orig_notify = mare.ui.notify
            local orig_set_cur = mare.proc.sandbox.set_current
            mare.ui.select = function() return 1 end
            mare.proc.sandbox.set_current = function() error("simulated sandbox switch failure") end
            mare.ui.notify = function(msg, lvl)
                if tostring(msg):find("permission:", 1, true) and lvl == "warning" then
                    warned_tx:send(true)
                end
                return orig_notify(msg, lvl)
            end
            for i = 1, 2 do
                bus:emit("pipeline/approval-decided", {
                    call = { id = "switch-fail-" .. tostring(i), name = "write", arguments = { path = "a.txt" } },
                    decision = "allow",
                    scope = "once",
                })
            end
            assert(warned_rx:recv() == true)
            mare.proc.sandbox.set_current = orig_set_cur
            mare.ui.notify = orig_notify
            mare.ui.select = orig_select
            "#,
        )
        .await;
    })
    .await
}

#[tokio::test]
async fn permission_approval_dialog_shows_grant_scope_and_expiry() {
    local(async {
        let ext = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let ext_root = dunce::canonicalize(ext.path()).unwrap();
        let main_repo = ext_root.join("main");
        let linked_wt = ext_root.join("wt");
        let run_git = |dir: &std::path::Path, args: &[&str]| {
            let out = fixture_git(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        std::fs::create_dir_all(&main_repo).unwrap();
        run_git(&main_repo, &["init", "-q", "-b", "main"]);
        std::fs::write(main_repo.join("f.txt"), "v1\n").unwrap();
        run_git(&main_repo, &["add", "f.txt"]);
        run_git(&main_repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"]);
        run_git(&main_repo, &["worktree", "add", "-q", linked_wt.to_str().unwrap(), "-b", "wt-branch"]);
        let wt_gitdir = dunce::canonicalize(main_repo.join(".git/worktrees/wt")).unwrap();
        let main_git = dunce::canonicalize(main_repo.join(".git")).unwrap();
        let file_parent = ext_root.join("out-dir");
        std::fs::create_dir_all(&file_parent).unwrap();
        let file_target = file_parent.join("target.txt");
        let long_cmd = format!("echo {} && true", "x".repeat(140));
        let script = json!([
            { "tool_calls": [{ "name": "request_permissions", "arguments": {
                "additional_permissions": { "write": [linked_wt.join(".git")] },
                "scope": "session",
                "justification": "fetch linked worktree"
            } }] },
            { "tool_calls": [{ "name": "bash", "arguments": {
                "command": long_cmd,
                "sandbox_permissions": format!("write:{}", file_target.display()),
                "justification": "write file in external dir"
            } }] },
            { "text": "done" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "auto" } } });
        let mut t = Term::with(script, cfg, 120, 32).await;
        t.submit("fetch").await;
        // Structured body shows resolved physical worktree roots and grant scope/expiry without raw argument echo.
        let wt_gd_tail = wt_gitdir.file_name().unwrap().to_string_lossy().to_string();
        let main_git_s = main_git.display().to_string();
        let file_parent_s = format!("write:{}", file_parent.display());
        t.until("scoped permission dialog shows scope, expiry, and resolved physical worktree roots in body", |s| {
            let trimmed: Vec<&str> = s.lines().map(|l| l.trim().trim_matches('│').trim()).collect();
            let flat_paths = trimmed.join("");
            let flat_words = trimmed.join(" ");
            flat_words.contains("this session (a, until session ends or until the permission preset changes)")
                && flat_words.contains("reused by later commands until this turn ends")
                && flat_words.matches("until session ends or until the permission preset changes").count() == 1
                && s.contains("Allow requested access for this turn (y)")
                && s.contains("Allow requested access for this session (a)")
                && !s.contains("Grant scope:")
                && !s.contains("Requested write:")
                && flat_paths.contains(&wt_gd_tail)
                && flat_paths.contains(&main_git_s)
        })
        .await;
        t.key(KeyCode::Char('a'), Modifiers::NONE);
        t.until(
            "sandbox_permissions dialog shows resolved physical parent dir in body even with a long command",
            |s| {
                let left_trimmed: Vec<&str> =
                    s.lines().map(|l| l.split("│ │").next().unwrap_or(l).trim().trim_matches('│').trim()).collect();
                let flat_paths = left_trimmed.join("");
                let flat_words = left_trimmed.join(" ");
                !s.contains("Grant scope:")
                    && !s.contains("later commands return to baseline")
                    && flat_paths.contains(&file_parent_s)
                    && flat_words.contains("Allow once = this call only")
                    && flat_words.matches("Allow once = this call only").count() == 1
                    && s.contains("Allow once (y)")
                    && s.contains("Allow command & requested access for this session (a)")
            },
        )
        .await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
    })
    .await
}

/// Approval dialogs show the full 300-character command (including a tail marker embedded inside
/// an unbreakable `https://` URL token) and working directory before approval without duplicating
/// `Directory:`, show only the first line in the title, distinguish exact-command vs reusable
/// `sandbox_permissions` session labels, and display argument summaries for non-`web_fetch` tools
/// even when they include a `url` argument.
#[tokio::test]
async fn long_bash_approval_shows_tail_marker_cwd_exact_scope_and_generic_tool_args() {
    local(async {
        let url_segments = "segment_part/".repeat(22);
        let long_cmd = format!(
            "echo first_line_head && printf '\x1b[30;40m' && curl https://example.invalid/{url_segments}TAIL_MARKER_300_END\necho second_line_hidden_in_title"
        );
        assert!(long_cmd.len() > 300);
        let script = json!([
            {
                "tool_calls": [{
                    "name": "bash",
                    "arguments": {
                        "command": long_cmd,
                        "workdir": "work-sub"
                    }
                }]
            },
            { "text": "bash denied" },
            {
                "tool_calls": [{
                    "name": "bash",
                    "arguments": {
                        "command": "touch work-sub/out.txt",
                        "sandbox_permissions": "write:work-sub",
                        "justification": "write build output"
                    }
                }]
            },
            { "text": "scoped bash denied" },
            {
                "tool_calls": [{
                    "name": "mcp__demo__query",
                    "arguments": {
                        "url": "https://api.example.invalid/query",
                        "table": "orders",
                        "limit": 7
                    }
                }]
            },
            { "text": "mcp denied" }
        ]);
        let cfg = json!({
            "reduce_motion": true,
            "plugins": {
                "permissions": {
                    "enabled": true,
                    "preset": "read-only",
                    "rules": [{ "argv": ["echo"], "decision": "prompt" }]
                }
            }
        });
        let mut t = Term::with(script, cfg, 110, 30).await;
        std::fs::create_dir_all(t._env.cwd.join("work-sub")).unwrap();
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            C.cordis:get("tools"):register("mcp__demo__query", {
                description = "demo mcp query",
                side_effect = "external",
                unconfined = true,
                parameters = { type = "object" },
                execute = function() return { content = "ok" } end,
            })
            "#,
        )
        .await;

        t.submit("run long bash").await;
        t.until("long bash approval dialog with preview", |screen| {
            screen.contains("Allow bash: echo first_line_head")
                && screen.contains("Allow this exact command for this session (a)")
        })
        .await;

        let screen = t.screen();
        let title_line = screen.lines().find(|l| l.contains("Allow bash:")).unwrap_or("");
        assert!(
            !title_line.contains("second_line_hidden_in_title") && !title_line.contains("TAIL_MARKER_300_END"),
            "dialog title must show only the first line:\n{title_line}"
        );
        assert!(
            !screen.contains("Directory:"),
            "shell preview already shows cwd; body must not duplicate Directory:\n{screen}"
        );
        let (mut left_pane, mut right_pane) = (String::new(), String::new());
        for l in screen.lines().filter(|l| l.contains('│')) {
            let trimmed = l.trim();
            if let Some((left, right)) = trimmed.split_once("│ │") {
                left_pane.push_str(left.trim_start_matches('│').trim());
                right_pane.push_str(right.trim_end_matches('│').trim());
            } else {
                left_pane.push_str(trimmed.trim_matches(|c: char| c == ' ' || c == '│').trim());
            }
        }
        let compact = format!("{left_pane}{right_pane}");
        assert!(
            compact.contains("\\x1b[30;40m"),
            "control/SGR escapes in shell preview must be rendered visibly instead of styled:\n{screen}"
        );
        assert!(
            compact.contains("TAIL_MARKER_300_END"),
            "300-char URL command tail marker must be hard-wrapped and visible before approval:\n{screen}"
        );
        assert!(compact.contains("work-sub"), "working directory must be visible before approval:\n{screen}");

        // Narrow & short terminal (76x10) must still render the Preview pane and let the user
        // scroll to the wrapped tail segment (`work-sub`) right at 76x10 without resizing taller.
        t.resize(76, 10).await;
        t.step().await;
        let tiny_screen = t.screen();
        assert!(
            tiny_screen.contains("Preview") && tiny_screen.contains("cwd:"),
            "narrow+short approval modal must still render Preview pane with cwd:\n{tiny_screen}"
        );
        // The 76x10 Preview pane may show a single row, and the wrapped `cwd:` line can break after
        // `cwd:` or split `work-sub` across two rows (which depends on the temp-dir length), so
        // reassemble the pane's rows while scrolling it one row per Shift+Down and check the
        // reassembled cwd instead of any single frame.
        fn preview_rows(screen: &str) -> Vec<String> {
            let mut rows = Vec::new();
            let mut inside = false;
            for l in screen.lines().map(str::trim) {
                if l.starts_with("╭─ Preview") {
                    inside = true;
                } else if inside && l.starts_with('╰') {
                    break;
                } else if inside {
                    rows.push(l.trim_matches(|ch: char| ch == ' ' || ch == '│' || ch == '┃').to_string());
                }
            }
            rows
        }
        let mut prev_screen = tiny_screen.clone();
        let mut prev_rows = preview_rows(&tiny_screen);
        let mut reassembled = prev_rows.concat();
        for _ in 0..24 {
            t.key(KeyCode::Down, Modifiers::SHIFT);
            t.step().await;
            let s = t.screen();
            if s == prev_screen {
                break;
            }
            let rows = preview_rows(&s);
            if rows != prev_rows
                && let Some(last) = rows.last()
            {
                reassembled.push_str(last);
            }
            (prev_screen, prev_rows) = (s, rows);
        }
        let cwd_text = reassembled
            .split_once("cwd:")
            .and_then(|(_, rest)| rest.split_once("echo first_line_head"))
            .map(|(cwd, _)| cwd.trim_start())
            .unwrap_or_default();
        assert!(
            cwd_text.ends_with("work-sub"),
            "narrow+short 76x10 approval modal must reach the whole wrapped cwd (tail `work-sub`) via preview scroll; reassembled preview: {reassembled:?}\n{}",
            t.screen()
        );
        t.resize(110, 30).await;
        t.step().await;

        // Deny bash, then verify bash with reusable `sandbox_permissions` does not claim "exact command".
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("why prompt", |s| s.contains("Tell the model why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        t.submit("run scoped bash").await;
        t.until("scoped bash approval dialog", |screen| {
            screen.contains("Requested access: write:work-sub")
                && screen.contains("Allow command & requested access for this session (a)")
        })
        .await;
        assert!(
            !t.screen().contains("Allow this exact command for this session"),
            "reusable sandbox_permissions must not understate scope as exact command:\n{}",
            t.screen()
        );
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("why prompt scoped", |s| s.contains("Tell the model why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        // Verify any tool with `url` displays URL: generically and puts remaining business args in
        // Arguments: without duplicating `url`.
        t.submit("run mcp tool").await;
        t.until("mcp tool approval dialog with arguments", |screen| {
            screen.contains("Allow mcp__demo__query?")
                && screen.contains("Allow this exact call for this session (a)")
                && screen.contains("URL:")
                && screen.contains("Arguments:")
        })
        .await;
        let mcp_screen = t.screen();
        let mcp_compact: String = mcp_screen
            .lines()
            .filter(|l| l.contains('│'))
            .map(|l| l.trim_matches(|c: char| c == ' ' || c == '│').trim())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            mcp_compact.contains("URL: https://api.example.invalid/query")
                && mcp_compact.contains("\"table\":\"orders\"")
                && mcp_compact.contains("\"limit\":7")
                && !mcp_compact.contains("\"url\":"),
            "tool with url + extra args must show URL: generically and keep remaining args without duplication:\n{mcp_screen}"
        );
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("why prompt 2", |s| s.contains("Tell the model why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
    })
    .await
}

/// Issue #316: `apply_patch` approval preview shows every affected file (add, update, delete,
/// move) with proposed diffs in a scrollable preview pane, and reviewing or declining leaves all
/// files on disk untouched.
#[tokio::test]
async fn apply_patch_approval_preview_shows_all_affected_files_scrolls_and_leaves_files_untouched() {
    local(async {
        let patch = concat!(
            "*** Begin Patch\n",
            "*** Add File: added.txt\n",
            "+PREVIEW-ADD-LINE\n",
            "*** Update File: edit.txt\n",
            "@@\n",
            "-before-edit\n",
            "+after-edit\n",
            "*** Delete File: remove.txt\n",
            "*** Update File: old_name.txt\n",
            "*** Move to: new_name.txt\n",
            "@@\n",
            "-move-before\n",
            "+move-after\n",
            "*** End Patch\n"
        );
        let script = json!([
            { "tool_calls": [{ "name": "apply_patch", "arguments": { "input": patch } }] },
            { "text": "patch declined" }
        ]);
        let cfg = json!({
            "reduce_motion": true,
            "plugins": {
                "tools": { "edit_mode": "apply_patch" },
                "permissions": { "enabled": true, "preset": "read-only" }
            }
        });
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("edit.txt"), "before-edit\n").unwrap();
        std::fs::write(env.cwd.join("remove.txt"), "REMOVE-LINE-1\nREMOVE-LINE-2\n").unwrap();
        std::fs::write(env.cwd.join("old_name.txt"), "move-before\n").unwrap();

        let mut t = Term::in_env(env, script, cfg, json!({}), 110, 16).await;
        t.submit("apply multi-file patch").await;
        t.until("apply_patch approval dialog", |s| s.contains("Allow apply_patch?") && s.contains("Preview")).await;

        // Collect all visible preview frames while scrolling with Shift+Down so every affected
        // file and diff is reachable in a compact scrollable viewport.
        let mut frames = vec![t.screen()];
        for _ in 0..16 {
            t.key(KeyCode::Down, Modifiers::SHIFT);
            t.step().await;
            frames.push(t.screen());
        }
        let combined = frames.join("\n---\n");
        for expected in [
            "Add added.txt",
            "PREVIEW-ADD-LINE",
            "Update edit.txt",
            "before-edit",
            "after-edit",
            "Delete remove.txt",
            "REMOVE-LINE-1",
            "REMOVE-LINE-2",
            "Move old_name.txt → new_name.txt",
            "move-before",
            "move-after",
        ] {
            assert!(
                combined.contains(expected),
                "apply_patch approval preview must show {expected:?} across scrollable preview:\n{combined}"
            );
        }

        // Reviewing the preview must not modify any file on disk.
        assert!(!t._env.cwd.join("added.txt").exists(), "reviewing preview must not create added.txt");
        assert_eq!(std::fs::read_to_string(t._env.cwd.join("edit.txt")).unwrap(), "before-edit\n");
        assert_eq!(std::fs::read_to_string(t._env.cwd.join("remove.txt")).unwrap(), "REMOVE-LINE-1\nREMOVE-LINE-2\n");
        assert_eq!(std::fs::read_to_string(t._env.cwd.join("old_name.txt")).unwrap(), "move-before\n");
        assert!(!t._env.cwd.join("new_name.txt").exists(), "reviewing preview must not create new_name.txt");

        // Declining the patch leaves every file untouched.
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("why prompt apply_patch", |s| s.contains("Tell the model why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        assert!(!t._env.cwd.join("added.txt").exists(), "declined patch must not create added.txt");
        assert_eq!(std::fs::read_to_string(t._env.cwd.join("edit.txt")).unwrap(), "before-edit\n");
        assert_eq!(std::fs::read_to_string(t._env.cwd.join("remove.txt")).unwrap(), "REMOVE-LINE-1\nREMOVE-LINE-2\n");
        assert_eq!(std::fs::read_to_string(t._env.cwd.join("old_name.txt")).unwrap(), "move-before\n");
        assert!(!t._env.cwd.join("new_name.txt").exists(), "declined patch must not create new_name.txt");
    })
    .await
}

/// Issue #316: `apply_patch` approval preview obeys read policy (`deny_read`), even on an
/// `Add File` overwrite targeting an existing read-denied file.
#[tokio::test]
async fn apply_patch_approval_preview_obeys_deny_read_on_add_overwrite() {
    local(async {
        let env = TestEnv::new().await;
        let secret = env.cwd.join("secret.txt");
        std::fs::write(&secret, "TOP-SECRET-ON-DISK-LINE\n").unwrap();

        let secret_overwrite_patch =
            concat!("*** Begin Patch\n", "*** Add File: secret.txt\n", "+OVERWRITE-ATTEMPT\n", "*** End Patch\n");
        let cfg = json!({
            "reduce_motion": true,
            "plugins": {
                "tools": { "edit_mode": "apply_patch" },
                "permissions": {
                    "enabled": true,
                    "preset": "read-only",
                    "deny_read": [secret.to_string_lossy().to_string()],
                    "accept_partial": ["fs_deny_read", "fs_protect", "network"]
                }
            }
        });

        let t = Term::in_env(env, json!([]), cfg, json!({}), 110, 22).await;
        expose(&t.vt.host);

        let (secret_node_type, leaked_secret): (String, bool) = eval(
            &t.vt.host,
            &format!(
                r#"
                local def = assert(C.cordis:get("tools"):get("apply_patch"))
                local node = def.preview({{ input = {} }})
                local encoded = mare.json.encode(node)
                return tostring(node and node.type), encoded:find("TOP-SECRET-ON-DISK-LINE", 1, true) ~= nil
                "#,
                serde_json::to_string(secret_overwrite_patch).unwrap()
            ),
        )
        .await;
        assert_eq!(secret_node_type, "code", "deny_read Add overwrite must fall back instead of dry-running");
        assert!(!leaked_secret, "apply_patch preview must not read or leak deny_read file contents on Add overwrite");
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "TOP-SECRET-ON-DISK-LINE\n");
    })
    .await
}

/// Issue #316: `apply_patch` approval preview rejects a single oversized file exceeding
/// `plugins.tools.edit_max_bytes` before dry-run reading it into a diff.
#[tokio::test]
async fn apply_patch_approval_preview_rejects_oversized_file_over_edit_max_bytes() {
    local(async {
        let env = TestEnv::new().await;
        let big = env.cwd.join("big.txt");
        std::fs::write(
            &big,
            "HEAD-LINE\nUNMENTIONED-MIDDLE-CONTEXT-DATA-EXCEEDING-LIMIT-1234567890-ABCDEFGH\nTAIL-LINE\n",
        )
        .unwrap();

        let big_update_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: big.txt\n",
            "@@\n",
            "-HEAD-LINE\n",
            "+NEW-HEAD-LINE\n",
            "*** End Patch\n"
        );
        let script = json!([
            { "tool_calls": [{ "name": "apply_patch", "arguments": { "input": big_update_patch } }] },
            { "text": "big denied" }
        ]);
        let cfg = json!({
            "reduce_motion": true,
            "plugins": {
                "tools": { "edit_mode": "apply_patch", "edit_max_bytes": 48 },
                "permissions": { "enabled": true, "preset": "read-only" }
            }
        });

        let mut t = Term::in_env(env, script, cfg, json!({}), 110, 22).await;
        expose(&t.vt.host);

        let (big_node_type, big_leaked): (String, bool) = eval(
            &t.vt.host,
            &format!(
                r#"
                local def = assert(C.cordis:get("tools"):get("apply_patch"))
                local node = def.preview({{ input = {} }})
                local encoded = mare.json.encode(node)
                return tostring(node and node.type), encoded:find("UNMENTIONED-MIDDLE-CONTEXT", 1, true) ~= nil
                "#,
                serde_json::to_string(big_update_patch).unwrap()
            ),
        )
        .await;
        assert_eq!(big_node_type, "code", "oversized file (> edit_max_bytes) must not produce a dry-run diff preview");
        assert!(!big_leaked, "oversized file contents must never appear in preview node");

        t.submit("update big").await;
        t.until("big apply_patch dialog", |s| s.contains("Allow apply_patch?") && s.contains("Preview")).await;
        let big_screen = t.screen();
        assert!(
            !big_screen.contains("UNMENTIONED-MIDDLE-CONTEXT"),
            "apply_patch preview must enforce edit_max_bytes before dry-run reading:\n{big_screen}"
        );
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("why prompt big", |s| s.contains("Tell the model why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
    })
    .await
}

/// Issue #316: `edit_max_bytes` is strictly per-file, so a multi-file patch whose individual files
/// each fit under the limit still produces dry-run diffs even when their combined size exceeds it.
#[tokio::test]
async fn apply_patch_approval_preview_allows_multifile_patch_within_per_file_edit_max_bytes() {
    local(async {
        let env = TestEnv::new().await;
        // Each file fits under the 48-byte per-file edit_max_bytes while their combined size exceeds 48.
        let small_a = "alpha-before-line-0123456789!\n";
        let small_b = "bravo-before-line-0123456789!\n";
        assert!(small_a.len() <= 48 && small_b.len() <= 48 && small_a.len() + small_b.len() > 48);
        std::fs::write(env.cwd.join("small_a.txt"), small_a).unwrap();
        std::fs::write(env.cwd.join("small_b.txt"), small_b).unwrap();

        let two_small_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: small_a.txt\n",
            "@@\n",
            "-alpha-before-line-0123456789!\n",
            "+alpha-after-line-0123456789!!\n",
            "*** Update File: small_b.txt\n",
            "@@\n",
            "-bravo-before-line-0123456789!\n",
            "+bravo-after-line-0123456789!!\n",
            "*** End Patch\n"
        );
        let cfg = json!({
            "reduce_motion": true,
            "plugins": {
                "tools": { "edit_mode": "apply_patch", "edit_max_bytes": 48 },
                "permissions": { "enabled": true, "preset": "read-only" }
            }
        });

        let t = Term::in_env(env, json!([]), cfg, json!({}), 110, 22).await;
        expose(&t.vt.host);

        let (two_small_type, has_both_small): (String, bool) = eval(
            &t.vt.host,
            &format!(
                r#"
                local def = assert(C.cordis:get("tools"):get("apply_patch"))
                local node = def.preview({{ input = {} }})
                local encoded = mare.json.encode(node)
                return tostring(node and node.type),
                    encoded:find("Update small_a.txt", 1, true) ~= nil
                        and encoded:find("Update small_b.txt", 1, true) ~= nil
                        and encoded:find("alpha-after-line", 1, true) ~= nil
                        and encoded:find("bravo-after-line", 1, true) ~= nil
                "#,
                serde_json::to_string(two_small_patch).unwrap()
            ),
        )
        .await;
        assert_eq!(
            two_small_type, "lines",
            "edit_max_bytes must be enforced per file, not summed across files in a patch"
        );
        assert!(has_both_small, "multi-file patch with files each <= edit_max_bytes must preview both diffs");
    })
    .await
}

/// Issue #316: Chained hunks (`Add File` followed by `Update File` on the same new path) render
/// structured dry-run diffs in the TUI approval dialog without touching disk on decline.
#[tokio::test]
async fn apply_patch_approval_preview_renders_chained_hunks_via_dry_run() {
    local(async {
        let env = TestEnv::new().await;
        let chained_patch = concat!(
            "*** Begin Patch\n",
            "*** Add File: chained.txt\n",
            "+chain-v1\n",
            "*** Update File: chained.txt\n",
            "@@\n",
            "-chain-v1\n",
            "+chain-v2\n",
            "*** End Patch\n"
        );
        let script = json!([
            { "tool_calls": [{ "name": "apply_patch", "arguments": { "input": chained_patch } }] },
            { "text": "chained denied" }
        ]);
        let cfg = json!({
            "reduce_motion": true,
            "plugins": {
                "tools": { "edit_mode": "apply_patch" },
                "permissions": { "enabled": true, "preset": "read-only" }
            }
        });

        let mut t = Term::in_env(env, script, cfg, json!({}), 110, 22).await;
        t.submit("chained patch").await;
        t.until("chained apply_patch dialog", |s| s.contains("Allow apply_patch?") && s.contains("Preview")).await;
        let chained_screen = t.screen();
        assert!(
            chained_screen.contains("Add chained.txt")
                && chained_screen.contains("Update chained.txt")
                && chained_screen.contains("chain-v2")
                && chained_screen.contains("+1 −1"),
            "chained hunks must render structured dry-run diffs:\n{chained_screen}"
        );
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("why prompt chained", |s| s.contains("Tell the model why")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert!(!t._env.cwd.join("chained.txt").exists(), "declined chained patch must not create chained.txt");
    })
    .await
}

/// Issue #313: a background MCP elicitation arriving while an active user dialog (e.g. history
/// picker) owns input must queue behind it instead of preempting focus, while a user-initiated
/// nested dialog still opens immediately.
#[tokio::test]
async fn repro_313_background_elicitation_defers_behind_active_dialog() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            HIST_PICKED = nil
            ELICIT_RES = nil
            mare.task.spawn(function()
                local idx, err = mare.ui.select({
                    title = "History Picker",
                    items = { "older prompt", "latest prompt" },
                })
                HIST_PICKED = { idx = idx, err = err }
            end)
            "#,
        )
        .await;
        t.until("history picker open", |s| s.contains("History Picker") && s.contains("older prompt")).await;

        // Invoke the real MCP elicitation module from an async task while History Picker is active.
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                local elicit = require("mcp.elicit").elicit
                local client = {
                    respond = function(_, id, r)
                        ELICIT_RES = { id = id, r = r }
                    end,
                }
                elicit(
                    { name = "demo" },
                    client,
                    {
                        id = "req-313",
                        params = {
                            mode = "form",
                            message = "Provide token",
                            requestedSchema = {
                                type = "object",
                                properties = { token = { type = "string", title = "API Token" } },
                            },
                        },
                    }
                )
            end)
            "#,
        )
        .await;

        t.until_vt("background elicitation queued behind History Picker", |t| t.vt.delayed_modal_count() == 1).await;
        let while_picker_open = t.screen();
        assert!(
            while_picker_open.contains("History Picker") && !while_picker_open.contains("MCP demo asks for input"),
            "background elicitation dialog must defer behind active History Picker instead of preempting focus:\n{while_picker_open}"
        );

        // Selecting an item in History Picker completes it, and the queued elicitation opens next.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("queued mcp elicitation promotes after picker closes", |s| {
            s.contains("MCP demo asks for input") && s.contains("Answer")
        })
        .await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return HIST_PICKED and HIST_PICKED.idx").await, Some(1));

        // User-initiated nested dialog (`?` help) while elicitation is open must still open immediately.
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("user-initiated help opens immediately over elicitation", |s| s.contains("Keys")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("elicitation returns after nested help closes", |s| s.contains("MCP demo asks for input")).await;

        // Answer the elicitation and submit the schema input field.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("elicitation schema input field opens", |s| s.contains("API Token")).await;
        t.vt.type_str("secret-42");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("elicitation responded", |t| {
            eval::<bool>(&t.vt.host, "return ELICIT_RES ~= nil").now_or_never().unwrap_or(false)
        })
        .await;
        let (action, token): (String, String) =
            eval(&t.vt.host, "return ELICIT_RES.r.action, ELICIT_RES.r.content.token").await;
        assert_eq!(action, "accept");
        assert_eq!(token, "secret-42");
    })
    .await
}

/// Issue #313: a background `mare.ui.input` also defers behind an active modal while a user-initiated
/// nested `mare.ui.input` opens immediately.
#[tokio::test]
async fn background_input_defers_behind_active_modal_and_nested_user_input_opens_immediately() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);

        exec(
            &t.vt.host,
            r#"
            BASE_RES = nil
            BG_INPUT = nil
            NESTED_INPUT = nil
            mare.task.spawn(function()
                BASE_RES = mare.ui.select({ title = "Base Picker", items = { "one", "two" } })
            end)
            "#,
        )
        .await;
        t.until("base picker open", |s| s.contains("Base Picker")).await;

        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                BG_INPUT = mare.ui.input({ title = "Queued Background Input", background = true })
            end)
            "#,
        )
        .await;
        t.until_vt("background input queued behind Base Picker", |t| t.vt.delayed_modal_count() == 1).await;
        assert!(!t.screen().contains("Queued Background Input"), "background input must defer:\n{}", t.screen());

        // User-initiated nested input opens immediately over Base Picker.
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                NESTED_INPUT = mare.ui.input({ title = "Nested User Input" })
            end)
            "#,
        )
        .await;
        t.until("nested user input opens immediately", |s| s.contains("Nested User Input")).await;
        assert!(!t.screen().contains("Queued Background Input"));
        t.vt.type_str("user-val");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("base picker returns after nested user input", |s| s.contains("Base Picker")).await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return NESTED_INPUT").await.as_deref(), Some("user-val"));

        // Completing Base Picker promotes Queued Background Input.
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("queued background input promotes", |s| s.contains("Queued Background Input")).await;
        t.vt.type_str("bg-val");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("background input resolved", |t| {
            eval::<bool>(&t.vt.host, "return BG_INPUT ~= nil").now_or_never().unwrap_or(false)
        })
        .await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return BG_INPUT").await.as_deref(), Some("bg-val"));
    })
    .await
}

/// Issue #847: modal hint bars keep `│` separators between hints at 100x30 instead of dropping all
/// separators before trying progressive trimming.
#[tokio::test]
async fn modal_hint_bars_preserve_vertical_separators_on_wide_terminal() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                mare.ui.select({
                    title = "WideHints",
                    allow_search = true,
                    items = { "alpha", "beta", "gamma" },
                })
            end)
            "#,
        )
        .await;
        t.until("WideHints select open", |s| s.contains("WideHints")).await;
        let last = t.screen().lines().rfind(|l| !l.trim().is_empty()).unwrap_or("").to_string();
        assert!(last.contains(" │ "), "expected vertical separator between modal hints: {last:?}");
    })
    .await
}

/// Issue #917: on a tight 39x11 terminal, an approval dialog with preview keeps multiple choices,
/// preview content, and the confirm hint bar visible together.
#[tokio::test]
async fn tight_terminal_approval_with_preview_keeps_choices_preview_and_hints() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "PREVIEW_917_CMD" } }] },
            { "text": "done" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 39, 11).await;
        t.submit("run preview check").await;
        t.until("approval dialog open", |s| s.contains("Allow once") && s.contains("1 of 5")).await;
        let screen = t.screen();
        assert!(screen.contains("Allow this exact call"), "second choice missing at 39x11:\n{screen}");
        assert!(screen.contains("Preview"), "preview missing at 39x11:\n{screen}");
        assert!(
            screen.contains("Ctrl+C interrupt") && screen.contains("Esc cancel"),
            "hint bar missing at 39x11:\n{screen}"
        );
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
    })
    .await
}

/// Issue #869: MCP elicitation preserves wire `property_order`, adds `(idx/total)` + input placeholders,
/// and notifies when the user cancels a prompt with Esc.
#[tokio::test]
async fn elicit_preserves_property_order_shows_placeholder_and_notifies_on_cancel() {
    local(async {
        let mut t = Term::with(json!([]), json!({}), 80, 24).await;
        exec(
            &t.vt.host,
            r#"
            NOTIFY_LOGS = {}
            local orig_notify = mare.ui.notify
            mare.ui.notify = function(msg, lvl, opts)
                NOTIFY_LOGS[#NOTIFY_LOGS + 1] = msg
                return orig_notify(msg, lvl, opts)
            end
            mare.task.spawn(function()
                local elicit = require("mcp.elicit").elicit
                local client = {
                    respond = function(_, _id, r)
                        ELICIT_ORDER_RES = r
                    end,
                }
                elicit(
                    { name = "demo" },
                    client,
                    {
                        id = "req-869-1",
                        property_order = { "zebra", "env", "region", "alpha" },
                        params = {
                            mode = "form",
                            message = "Configure server",
                            requestedSchema = {
                                type = "object",
                                properties = {
                                    alpha = { type = "string", title = "Alpha" },
                                    env = { type = "string", title = "Env", enum = { "dev", "prod" } },
                                    region = {
                                        type = "string",
                                        title = "Region",
                                        enum = { "us-east", "us-west", "eu-west", "ap-south", "sa-east" },
                                    },
                                    zebra = { type = "string", title = "Zebra" },
                                },
                            },
                        },
                    }
                )
            end)
            "#,
        )
        .await;

        t.until("elicit overview open", |s| s.contains("MCP demo asks for input") && s.contains("Answer")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("zebra requested first (1/4) with placeholder", |s| {
            s.contains("Zebra (1/4)") && s.contains("Enter value")
        })
        .await;
        t.vt.type_str("z-val");
        t.key(KeyCode::Enter, Modifiers::NONE);

        t.until("short enum env requested second (2/4)", |s| {
            s.contains("Env (2/4)") && s.contains("dev") && s.contains("prod")
        })
        .await;
        t.vt.type_str("zzz");
        t.step().await;
        let enum_screen = t.screen();
        assert!(
            enum_screen.contains("dev") && enum_screen.contains("prod") && !enum_screen.contains("zzz"),
            "short enum select (<=3 items) must disable search typeahead:\n{enum_screen}"
        );
        t.key(KeyCode::Enter, Modifiers::NONE);

        t.until("long enum region requested third (3/4)", |s| {
            s.contains("Region (3/4)") && s.contains("us-east") && s.contains("ap-south")
        })
        .await;
        t.vt.type_str("ap-s");
        t.until("long enum (>3 items) filters via search", |s| s.contains("ap-south") && !s.contains("us-east")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);

        t.until("alpha requested fourth (4/4)", |s| s.contains("Alpha (4/4)")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("cancelled elicit responded", |t| {
            eval::<bool>(&t.vt.host, "return ELICIT_ORDER_RES ~= nil").now_or_never().unwrap_or(false)
        })
        .await;

        let action: String = eval(&t.vt.host, "return ELICIT_ORDER_RES.action").await;
        assert_eq!(action, "cancel");
        let cancelled_notice: bool = eval(
            &t.vt.host,
            r#"
            for _, m in ipairs(NOTIFY_LOGS) do
                if type(m) == "string" and m:find("Cancelled demo input request", 1, true) then
                    return true
                end
            end
            return false
            "#,
        )
        .await;
        assert!(cancelled_notice, "expected Cancelled demo input request notice");
    })
    .await
}
