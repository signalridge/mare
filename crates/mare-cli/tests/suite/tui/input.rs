//! The input box: typing, paste, history, shell mode and refused prompts.

use super::*;

/// Codex textarea.rs:3560-3573: shifted delete keys retain normal character deletion.
#[tokio::test]
async fn shifted_delete_keys_reach_the_editor() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("abc");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::SHIFT);
        assert_eq!(t.vt.editor_text(), "ac", "Shift+Backspace deletes before the cursor");
        t.vt.type_str("b");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.key(KeyCode::Delete, Modifiers::SHIFT);
        assert_eq!(t.vt.editor_text(), "ac", "Shift+Delete deletes after the cursor");
    })
    .await
}

#[tokio::test]
async fn double_bang_backspace_leaves_each_shell_level() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("!!");
        assert_eq!(t.vt.editor_text(), "!!");
        t.until("private shell prompt", |s| s.contains("Shell command, output kept out of the context")).await;
        t.key(KeyCode::Backspace, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "!");
        t.until("single-bang shell prompt", |s| s.contains("! Shell command")).await;
        t.key(KeyCode::Backspace, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "");
        t.until("normal input prompt", |s| s.contains("Ask mare")).await;
    })
    .await
}

#[tokio::test]
async fn backslash_enter_continues_the_input_without_submitting() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("first line\\");
        let ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "first line\n");
        t.vt.type_str("second line");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "first line\nsecond line");
        assert!(!t.vt.busy());
        assert_eq!(t.vt.turns_ended(), ended);
    })
    .await
}

#[tokio::test]
async fn select_vim_count_is_consumed_after_movement_and_paging() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                local items = {}
                for i = 1, 20 do items[i] = ("item%02d"):format(i) end
                COUNT_RESULT = { mare.ui.select({ title = "CountSelect", items = items, vim = true }) }
            end)"#,
        )
        .await;
        t.until("counted select", |s| s.contains("CountSelect")).await;
        t.key(KeyCode::Char('2'), Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Char('3'), Modifiers::NONE);
        t.key(KeyCode::PageDown, Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("counted select closes", |s| !s.contains("CountSelect")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return COUNT_RESULT and COUNT_RESULT[1]").await, Some(15));
    })
    .await
}

#[tokio::test]
async fn configured_freeform_description_is_isolated_from_returned_tool_definitions() {
    local(async {
        let config = json!({ "tool_descriptions": { "apply_patch": "user patch description" } });
        let t = Term::with(json!([]), config, 80, 24).await;
        expose(&t.vt.host);
        let (first, again): (String, String) = eval(
            &t.vt.host,
            r#"local definition = assert(T:get("apply_patch"))
               local first = definition.freeform.description
               definition.freeform.description = "changed by caller"
               return first, T:get("apply_patch").freeform.description"#,
        )
        .await;
        assert_eq!(first, "user patch description");
        assert_eq!(again, first, "mutating a returned freeform table must not alter the registered tool");
    })
    .await
}

#[tokio::test]
async fn typing_shows_in_the_input_box_and_submit_streams_the_answer() {
    local(async {
        let mut t = Term::new(json!([{ "text": "Hello from the model." }]), 60, 16).await;
        t.vt.type_str("hi there");
        t.until("the typed text", |s| s.contains("hi there")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the answer", |s| s.contains("Hello from the model.")).await;
        assert_eq!(t.vt.editor_text(), "", "the input box is cleared after submit");
        // the prompt and the answer are in the transcript, the input box stays at the bottom
        let screen = t.screen();
        assert!(screen.contains("hi there"), "{screen}");
        let last = trimmed(&screen).lines().count();
        assert!(last >= 3, "{screen}");
    })
    .await
}

#[tokio::test]
async fn bracketed_and_large_pastes_land_in_the_input_box() {
    local(async {
        let mut t = Term::new(json!([]), 60, 14).await;
        t.vt.paste("short paste");
        t.until("the small paste", |s| s.contains("short paste")).await;
        assert_eq!(t.vt.editor_text(), "short paste");
        let big: String = (0..30).map(|i| format!("row {i}\n")).collect();
        t.vt.paste(&big);
        t.until("the folded paste", |s| s.contains("[Pasted text #1 +")).await;
        assert!(!t.screen().contains("row 29"), "a large paste is folded, not drawn:\n{}", t.screen());
    })
    .await
}

/// Up/Down: a multi-line draft is never replaced by history; a recalled entry keeps browsing.
#[tokio::test]
async fn history_needs_an_empty_input_or_the_untouched_recalled_entry() {
    local(async {
        let mut t = Term::new(json!([{ "text": "a" }, { "text": "b" }]), 70, 16).await;
        t.submit("first prompt").await;
        t.idle().await;
        t.submit("second prompt").await;
        t.idle().await;
        // a draft: Up stays in it
        t.vt.type_str("my draft");
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "my draft");
        // empty input: Up recalls, and the next Up keeps going back
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "first prompt");
        t.key(KeyCode::Down, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "second prompt");
        // while browsing, Ctrl+R searches the history (outside it, Ctrl+R is the review page):
        // type to filter, Enter puts the entry in the input
        t.ctrl('r');
        t.until("the history search", |s| s.contains("Search history")).await;
        t.vt.type_str("firs");
        t.step().await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the picked entry", |t| t.vt.editor_text() == "first prompt").await;
        assert!(!t.screen().contains("Search history"));
    })
    .await
}

/// Several large pastes: each placeholder expands to its own content, once.
#[tokio::test]
async fn several_paste_placeholders_submit_their_own_content() {
    local(async {
        let mut t = Term::new(json!([{ "text": "got it" }]), 80, 16).await;
        let a: String = (0..15).map(|i| format!("alpha {i}\n")).collect();
        let b: String = (0..15).map(|i| format!("beta {i}\n")).collect();
        t.vt.paste(&a);
        t.vt.type_str(" and ");
        t.vt.paste(&b);
        let text = t.vt.editor_text();
        assert!(text.contains("[Pasted text #1") && text.contains("[Pasted text #2"), "{text}");
        // past the window in which an Enter right after a paste is ignored (Windows Terminal)
        tokio::time::sleep(mare_tui::paste::GUARD_WINDOW + Duration::from_millis(50)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        let h = t.history();
        assert!(h.contains("alpha 14") && h.contains("beta 14"), "{h}");
        assert!(!h.contains("[Pasted text"), "{h}");
    })
    .await
}

/// SPEC §6.5 / §6.5.2: select mode turns mouse reporting on; a drag in the live area selects
/// text (reverse video) and releasing copies it through the clipboard primitive (OSC 52 here),
/// then the mouse goes back to the terminal.
#[tokio::test]
async fn select_mode_copies_a_drag_in_the_live_area() {
    local(async {
        use mare_tui::tty::{MouseButton, MouseEventKind};
        // the terminal path of the clipboard primitive, on any machine (debug-build seam)
        unsafe { std::env::set_var("MARE_TEST_CLIPBOARD", "osc52") };
        let body: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 70, 16).await;
        t.submit("fill the screen").await;
        t.idle().await;
        t.vt.action("select-mode");
        t.step().await;
        assert!(t.vt.selecting());
        t.until("the select-mode hints", |s| s.contains("drag select text")).await;
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("Ask mare")).expect("the input box");
        let col = line.find("Ask mare").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col + 7, row as u16);
        t.step().await;
        assert!(t.parser.screen().cell(row as u16, col).unwrap().inverse(), "the selection shows reversed");
        let _ = t.vt.output();
        t.vt.mouse(MouseEventKind::Up(MouseButton::Left), col + 7, row as u16);
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        let want = mare_binding::clipboard::osc52_sequence("Ask mare", false).unwrap();
        assert!(out.contains(&want), "OSC 52 with the selected text: {out:?}");
        assert!(out.contains("\x1b[?1002l"), "the mouse is the terminal's again");
        assert!(!t.vt.selecting());
        t.until("the honest report", |s| s.contains("Selection sent to the")).await;
        unsafe { std::env::remove_var("MARE_TEST_CLIPBOARD") };
    })
    .await
}

/// Paste-burst detection (on by default on Windows, whose console may not bracket pastes) with
/// keys arriving at paste speed: the Enters inside the burst are newlines, not submits; an Enter
/// typed after a pause submits the whole text.
#[tokio::test]
async fn an_unbracketed_paste_keeps_its_newlines() {
    local(async {
        let mut t = Term::new(json!([{ "text": "got it" }]), 80, 20).await;
        t.vt.set_paste_burst(true);
        t.ended = t.vt.turns_ended();
        // one key event after another, as fast as a terminal delivers a paste
        t.vt.type_str("first line\nsecond line\nthird");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "first line\nsecond line\nthird", "a pasted Enter submitted");
        assert!(!t.vt.busy());
        // a person's Enter, after the burst window (120 ms) closed
        tokio::time::sleep(Duration::from_millis(250)).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the answer", |s| s.contains("got it")).await;
        assert!(t.history().contains("third"), "{}", t.history());
    })
    .await
}

/// Ctrl+S (steer) and Alt+Enter (follow-up) send a prompt to the agent, but a slash command or a
/// `!cmd` is no message for the model: it runs as Enter runs it.
#[cfg(unix)]
#[tokio::test]
async fn ctrl_s_and_alt_enter_run_commands_and_shell_lines_like_enter() {
    local(async {
        let mut t = Term::new(json!([]), 100, 40).await;
        t.vt.type_str("!echo steered-$((40+2))");
        t.ctrl('s');
        t.until("the shell output", |s| s.contains("steered-42")).await;
        t.vt.type_str("/hotkeys");
        t.key(KeyCode::Enter, Modifiers::ALT);
        t.until("the /hotkeys overlay", |s| s.contains("Input editor")).await;
        assert_eq!(t.vt.turns_ended(), 0, "nothing went to the model");
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        let messages: String = eval(&t.vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(!messages.contains("/hotkeys") && !messages.contains("!echo"), "{messages}");
        assert!(messages.contains("steered-42"), "the !cmd output is context: {messages}");
    })
    .await
}

/// SPEC §3.6: the host's durable-start gate covers tool calls only. With the session journal
/// open, a user's `!` command and a plugin's own process (statusline / review style
/// `mare.proc.run`, outside any tool call) still run.
#[cfg(unix)]
#[tokio::test]
async fn shell_lines_and_plugin_processes_run_while_the_session_is_saved() {
    local(async {
        let mut t = Term::new(json!([{ "text": "noted" }]), 100, 40).await;
        t.submit("hello").await;
        t.idle().await;
        global(&t.vt.host, "SS", t.vt.host.service_table("session").unwrap());
        let journal: bool = eval(&t.vt.host, "return SS:info(nil).path ~= nil").await;
        assert!(journal, "the session journal is open");
        t.vt.type_str("!echo bang-$((40+2))");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the shell output", |s| s.contains("bang-42")).await;
        let out: String =
            eval(&t.vt.host, r#"return mare.proc.run({ cmd = "sh", args = { "-c", "echo plugin-ok" } }).stdout"#).await;
        assert_eq!(out.trim(), "plugin-ok");
    })
    .await
}

/// SPEC §6.8 `!` shell mode: `!` on an empty input becomes the prompt (never shown twice), a
/// `/path` after it opens no command menu, Backspace on the empty line leaves the mode.
#[tokio::test]
async fn entering_shell_with_unchanged_raw_text_invalidates_pending_completion() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.editor_config({shell=false})
            SAME_GATE, SAME_WAIT = mare.task.channel()
            SAME_STARTED, SAME_FINISHED = false, false
            mare.ui.completion.register({name='same-text', triggers={'!'}, min_prefix=2, timeout_ms=10000,
                complete=function()
                    SAME_STARTED=true; SAME_WAIT:recv(); SAME_FINISHED=true
                    return {{label='STALE-SAME-TEXT',insert='STALE'}}
                end})
        "#,
        )
        .await;
        t.step().await;
        t.vt.type_str("!@x");
        t.until_vt("completion started", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return SAME_STARTED")).unwrap_or(false)
        })
        .await;
        exec(&t.vt.host, "mare.ui.editor_config({shell={placeholder='shell'}})").await;
        t.step().await;
        exec(&t.vt.host, "mare.ui.set_editor('!@x')").await;
        tokio::time::timeout(Duration::from_secs(5), t.until("same text in shell mode", |s| s.contains("! @x")))
            .await
            .expect("shell mode was not entered");
        exec(&t.vt.host, "SAME_GATE:send(true)").await;
        t.until_vt("completion settled", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return SAME_FINISHED")).unwrap_or(false)
        })
        .await;
        t.step().await;
        assert!(!t.screen().contains("STALE-SAME-TEXT"), "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn shell_entry_invalidates_inflight_completion_and_tab_reports_mode() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(&t.vt.host, r#"
            GATE, WAIT = mare.task.channel()
            STARTED, FINISHED, FORCE_CTX = false, false, nil
            mare.ui.completion.register({name='shell-probe', triggers={'@'}, min_prefix=0, timeout_ms=3000,
                enabled=function(ev) return not ev.shell_mode or ev.force end,
                complete=function(ev)
                    if ev.shell_mode then FORCE_CTX={ev.force,ev.shell_level}; return {{label='@forced',insert='@forced'}} end
                    STARTED=true; WAIT:recv(); FINISHED=true
                    return {{label='@STALE',insert='@stale'}}
                end})
        "#).await;
        t.vt.type_str("@a");
        t.until_vt("completion started", |t| futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return STARTED")).unwrap_or(false)).await;
        exec(&t.vt.host, "mare.ui.set_editor('!@x')").await;
        t.until("shell mode", |s| s.contains("! @x")).await;
        exec(&t.vt.host, "GATE:send(true)").await;
        t.until_vt("stale completion finished", |t| futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return FINISHED")).unwrap_or(false)).await;
        assert!(!t.screen().contains("@STALE"));
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("explicit completion", |s| s.contains("@forced")).await;
        let (force, level): (bool, i64) = eval(&t.vt.host, "return FORCE_CTX[1], FORCE_CTX[2]").await;
        assert!(force);
        assert_eq!(level, 1);
    }).await
}

#[tokio::test]
async fn whitespace_paste_preserves_text() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("a");
        t.vt.paste(" ");
        assert_eq!(t.vt.editor_text(), "a ");
    })
    .await
}

#[tokio::test]
async fn shell_at_argument_does_not_steal_enter_for_completion() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(&t.vt.host, r#"mare.ui.completion.register({name='at-test', triggers={'@'}, min_prefix=0, enabled=function(ev) return not ev.shell_mode or ev.force end, complete=function() return {{label='@data.json', insert='@wrong'}} end})"#).await;
        t.vt.type_str("!curl -d @data.json");
        for _ in 0..20 { t.step().await; }
        t.key(KeyCode::Enter, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "", "Enter must submit the shell command");
    }).await
}

#[tokio::test]
async fn shell_aware_completion_can_automatically_offer_candidates() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.completion.register({name='shell-only', triggers={'@'}, min_prefix=0,
                enabled=function(ev) return ev.shell_mode and not ev.force end,
                complete=function() return {{label='@shell-candidate',insert='@shell-candidate'}} end})
        "#,
        )
        .await;
        t.vt.type_str("!@x");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !t.screen().contains("@shell-candidate") && std::time::Instant::now() < deadline {
            t.step().await;
            tokio::task::yield_now().await;
        }
        assert!(t.screen().contains("@shell-candidate"), "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn bang_on_an_empty_input_turns_the_prompt_into_shell_mode() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("!");
        t.until("the shell prompt", |s| s.contains("! Shell command")).await;
        t.vt.type_str("/bin/ls");
        t.step().await;
        let s = t.screen();
        assert!(s.contains("! /bin/ls") && !s.contains("!/bin") && !s.contains("/compact"), "{s}");
        assert_eq!(t.vt.editor_text(), "!/bin/ls");
        while t.vt.editor_text().len() > 1 {
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.until("the normal prompt", |s| s.contains("Ask mare")).await;
        assert_eq!(t.vt.editor_text(), "");
    })
    .await
}

/// Shell mode belongs to whoever sets `editor_config{ shell }` (the shell-mode plugin): once it
/// is switched off, `!` is an ordinary character.
#[tokio::test]
async fn shell_mode_exists_only_while_a_plugin_enables_it() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(&t.vt.host, "mare.ui.editor_config({ shell = false })").await;
        t.step().await;
        t.vt.type_str("!");
        t.step().await;
        let s = t.screen();
        assert!(!s.contains("Shell command"), "{s}");
        t.vt.type_str("x");
        assert_eq!(t.vt.editor_text(), "!x");
    })
    .await
}

/// SPEC §3.6 part five (Claude Code, Kimi `restoreInput`): a prompt a hook refuses is "not sent:
/// <reason>" in the transcript, is not added to the conversation, and its text goes back into the
/// input box — in front of what was typed since.
#[tokio::test]
async fn a_refused_prompt_goes_back_into_the_input_box() {
    local(async {
        let mut t = Term::new(json!([{ "text": "answered" }]), 90, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare._veto = true
               C.cordis:get("policy"):voter("request/ready", function()
                 if mare._veto then return { decision = "deny", reason = "held by the test hook" } end
               end)"#,
        )
        .await;
        t.submit("please refactor").await;
        t.idle().await;
        t.until("the refusal", |s| s.contains("not sent: held by the test hook")).await;
        assert_eq!(t.vt.editor_text(), "please refactor");
        let messages: String = eval(&t.vt.host, "return mare.json.encode(A:list_messages().data)").await;
        assert!(!messages.contains("please refactor"), "a refused prompt is not in the conversation: {messages}");
        // typed meanwhile: the refused text goes in front of it
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.ended = t.vt.turns_ended();
        exec(&t.vt.host, r#"A:prompt("from a plugin")"#).await;
        t.vt.type_str("new draft");
        t.idle().await;
        assert_eq!(t.vt.editor_text(), "from a plugin\n\nnew draft");
        exec(&t.vt.host, "mare._veto = false").await;
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.submit("please refactor").await;
        t.idle().await;
        t.until("the answer", |s| s.contains("answered")).await;
    })
    .await
}
