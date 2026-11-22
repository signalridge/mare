//! SPEC §6.8.1: Esc, Ctrl+C and Ctrl+D in every state.

use super::*;

#[tokio::test]
async fn keymap_default_off_leaves_core_actions_unbound() {
    local(async {
        let config = json!({"plugins": {"keymap-default": {"enabled": false}}});
        let mut t = Term::with(json!([]), config, 80, 24).await;
        t.ctrl('t');
        t.step().await;
        assert!(t.screen().contains("Ask mare"), "Ctrl+T must leave the input visible: {}", t.screen());
        assert!(eval::<bool>(&t.vt.host, r#"for _, b in ipairs(mare.keymap.list()) do if b.action == "transcript" then return false end end return true"#).await);
        assert!(eval::<bool>(&t.vt.host, r#"for _, b in ipairs(mare.keymap.list()) do if b.action == "agents" then return true end end return false"#).await, "other plugins keep their keys");
    }).await;
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.ctrl('t');
        t.step().await;
        assert!(t.screen().contains("Transcript (expanded)"), "{}", t.screen());
    })
    .await;
}

#[tokio::test]
async fn init_lua_binding_beats_a_later_plugin_binding() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 80, 24, |env| {
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(
                env.config_dir().join("init.lua"),
                r#"mare.keymap.set("editor", "<C-l>", function() mare.g.HIT = "user" end)"#,
            )
            .unwrap();
        })
        .await;
        exec(&t.vt.host, r#"mare.keymap.set("editor", "<C-l>", function() mare.g.HIT = "plugin" end)"#).await;
        t.step().await;
        t.ctrl('l');
        assert_eq!(eval::<String>(&t.vt.host, "return mare.g.HIT").await, "user");
        t.vt.host.reload_config().await.unwrap();
        exec(&t.vt.host, "mare.g.HIT = nil").await;
        t.step().await;
        t.ctrl('l');
        assert_eq!(eval::<String>(&t.vt.host, "return mare.g.HIT").await, "user");
        exec(&t.vt.host, r#"mare.keymap.del("editor", "<C-l>"); mare.keymap.del("editor", "<C-l>"); mare.g.HIT = nil"#)
            .await;
        t.step().await;
        t.ctrl('l');
        assert_eq!(
            eval::<String>(&t.vt.host, "return mare.g.HIT").await,
            "user",
            "runtime del cannot remove the user binding"
        );
    })
    .await;
}

#[tokio::test]
async fn false_unbinds_until_removed() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 80, 24, |env| {
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(env.config_dir().join("init.lua"), r#"mare.keymap.set("editor", "<C-t>", false)"#).unwrap();
        }).await;
        t.ctrl('t');
        t.step().await;
        assert!(t.screen().contains("Ask mare"), "Ctrl+T must leave the input visible: {}", t.screen());
        assert!(eval::<bool>(&t.vt.host, r#"if #mare.keymap.hint("transcript", "editor") ~= 0 then return false end for _, b in ipairs(mare.keymap.list()) do if b.context == "editor" and b.key == "ctrl+t" then return false end end return true"#).await);
        exec(&t.vt.host, r#"H = mare.keymap.set("editor", "<C-o>", false, { unique = true })"#).await;
        t.step().await;
        t.vt.dismiss_notices();
        t.ctrl('o');
        t.step().await;
        assert!(!t.screen().contains("Tool output:"), "{}", t.screen());
        exec(&t.vt.host, "H:remove()").await;
        t.step().await;
        t.ctrl('o');
        t.step().await;
        assert!(t.screen().contains("Tool output:"), "{}", t.screen());
        assert!(eval::<bool>(&t.vt.host, r#"local ok, err = pcall(mare.keymap.set, "editor", "<C-o>", false, { when = "working" }); return not ok and err:find("mare.keymap.set: an unbinding %(false%) takes no `when`") ~= nil"#).await);
    }).await;
}

#[tokio::test]
async fn del_removes_only_its_own_layer() {
    local(async {
        let mut t = Term::build(json!([]), json!({}), json!({}), 80, 24, |env| {
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(env.config_dir().join("init.lua"), r#"mare.keymap.del("editor", "<C-t>")"#).unwrap();
        }).await;
        t.ctrl('t');
        t.step().await;
        assert!(t.screen().contains("Transcript (expanded)"), "{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("back on input", |s| s.contains("Ask mare")).await;
        // Reload while keymap-default is live: user-layer del still cannot remove runtime defaults.
        t.vt.host.reload_config().await.unwrap();
        t.ctrl('t');
        t.step().await;
        assert!(t.screen().contains("Transcript (expanded)"), "reload del must keep default: {}", t.screen());
        exec(&t.vt.host, r#"mare.keymap.set("editor", "<C-y>", "redraw"); mare.keymap.del("editor", "<C-y>")"#).await;
        assert!(eval::<bool>(&t.vt.host, r#"for _, b in ipairs(mare.keymap.list()) do if b.context == "editor" and b.key == "ctrl+y" then return false end end return true"#).await);
    }).await;
}

/// SE bug 2: Esc Esc rewinds only with an empty input (Codex app_backtrack.rs:150); with a
/// draft it does nothing, and a rewind never puts the old prompt over a draft. SPEC §6.8.1 row 1:
/// it opens the /undo picker (newest prompt first) instead of rewinding one prompt at once.
#[tokio::test]
async fn double_esc_never_overwrites_a_draft() {
    local(async {
        let mut t = Term::new(json!([{ "text": "first answer" }, { "text": "second answer" }]), 80, 24).await;
        t.submit("question one").await;
        t.idle().await;
        t.submit("question two").await;
        t.idle().await;
        t.vt.type_str("my draft");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        for _ in 0..5 {
            t.step().await;
        }
        assert_eq!(t.vt.editor_text(), "my draft", "a draft is never replaced");
        // emptied, Esc Esc rewinds: the last prompt comes back to the input
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the rewind picker", |s| s.contains("Rewind the conversation") && s.contains("question one")).await;
        assert_eq!(t.vt.editor_text(), "", "the picker rewinds nothing by itself");
        t.key(KeyCode::Enter, Modifiers::NONE);
        let end = Instant::now() + WAIT;
        while t.vt.editor_text() != "question two" {
            assert!(Instant::now() < end, "no rewind; input: {:?}", t.vt.editor_text());
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
}

#[tokio::test]
async fn ctrl_d_without_jobs_exits_at_once() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.key(KeyCode::Char('d'), Modifiers::CONTROL);
        t.step().await;
        assert!(t.vt.quit_requested());
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// SPEC §6.8.1: Esc, Ctrl+C and Ctrl+D in every state (one test per row group of the table)
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn ctrl_c_closes_a_transcript_with_a_committed_search() {
    local(async {
        let mut t = Term::new(json!([{ "text": "needle in the haystack" }]), 80, 24).await;
        t.submit("find it").await;
        t.idle().await;
        let in_transcript = |s: &str| s.contains("Transcript (expanded)");
        t.ctrl('t');
        t.until("transcript open", in_transcript).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("needle");
        t.until("search being typed", |s| s.contains("/needle")).await;
        t.ctrl('c');
        t.until("typing search cancelled", |s| in_transcript(s) && !s.contains("/needle")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("needle");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("search committed", |s| s.contains("/needle  1 of")).await;
        t.ctrl('c');
        t.step().await;
        assert!(!in_transcript(&t.screen()), "Ctrl+C must close the transcript after a committed search");
    })
    .await
}

#[tokio::test]
async fn ctrl_c_cancels_a_pending_prefix_and_keeps_the_draft() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(&t.vt.host, "mare.keymap.set('editor', '<C-x>g', 'redraw')").await;
        t.step().await; // deliver the new binding before testing the prefix
        t.vt.type_str("abc");
        t.ctrl('x');
        t.ctrl('c');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "abc");
        assert!(!t.screen().contains("again to exit"));
        t.ctrl('c');
        assert_eq!(t.vt.editor_text(), "");
    })
    .await
}

/// SPEC §6.6: turning keymap-default off drops the core actions' default keys, not Ctrl+C.
#[tokio::test]
async fn ctrl_c_works_without_keymap_default() {
    local(async {
        let config = json!({"plugins": {"keymap-default": {"enabled": false}}});
        let mut t = Term::with(json!([]), config, 80, 24).await;
        t.vt.type_str("abc");
        t.ctrl('c');
        assert_eq!(t.vt.editor_text(), "", "Ctrl+C clears the draft");
        t.ctrl('c');
        t.until("the exit hint", |s| s.contains("Press Ctrl+C again to exit")).await;
        assert!(!t.vt.quit_requested());
        t.ctrl('c');
        assert!(t.vt.quit_requested(), "two presses on an empty input exit");
    })
    .await
}

#[tokio::test]
async fn setup_keys_reserved_ctrl_c_reports_error_and_keeps_submit() {
    local(async {
        let mut t = Term::build(json!([{ "text": "ok" }]), json!({}), json!({}), 80, 24, |env| {
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(env.config_dir().join("init.lua"), r#"mare.setup { keys = { ["<C-c>"] = "redraw" } }"#)
                .unwrap();
        })
        .await;
        t.until("reserved key notice", |s| s.contains("reserved")).await;
        t.submit("hello").await;
        t.idle().await;
        assert!(t.history().contains("ok"), "submit routing must still work:\n{}", t.history());
    })
    .await
}

/// Rows 1, 2 and 11 (idle): Esc never clears a draft, single or multi-line; Ctrl+D deletes
/// forward on a draft and exits on an empty input; Ctrl+C clears a draft into the history
/// (the editor's undo, Ctrl+_, restores it) without arming the exit, and on an empty input exits on the second press.
#[tokio::test]
async fn idle_keys_keep_drafts_and_exit_on_two_ctrl_c() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("my draft");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "my draft", "Esc never clears a draft");
        t.key(KeyCode::Home, Modifiers::NONE);
        t.ctrl('d');
        assert_eq!(t.vt.editor_text(), "y draft", "Ctrl+D deletes the character after the cursor");
        t.ctrl('c');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "");
        assert!(!t.screen().contains("again to exit"), "clearing a draft doesn't arm the exit");
        t.ctrl('_');
        assert_eq!(t.vt.editor_text(), "y draft", "undo brings the cleared draft back");
        t.ctrl('c');
        t.key(KeyCode::Up, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "y draft", "the cleared draft went into the history");
        t.ctrl('c');
        // multi-line (row 11): same as a one-line draft
        t.vt.type_str("line one");
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("line two");
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "line one\nline two");
        t.ctrl('c');
        assert_eq!(t.vt.editor_text(), "");
        // empty: the first Ctrl+C only says how to exit, the second exits
        t.ctrl('c');
        t.until("the exit hint", |s| s.contains("Press Ctrl+C again to exit")).await;
        assert!(!t.vt.quit_requested());
        t.ctrl('c');
        assert!(t.vt.quit_requested(), "two presses within 2 s exit");
    })
    .await
}

/// Row 3 (an answer streaming): Ctrl+D never exits (it says how to stop); Ctrl+C clears a draft
/// before it interrupts; Esc interrupts and gives the queued messages back above the draft; the
/// interrupt marker for the model never shows; only after the interrupt does Ctrl+C arm the exit.
#[tokio::test]
async fn streaming_keys_interrupt_and_give_queued_messages_back() {
    local(async {
        let slow = "z".repeat(4000);
        let mut t = Term::new(json!([{ "text": slow, "delay_ms": 20 }]), 80, 24).await;
        t.submit("go slowly").await;
        t.until("streaming", |s| s.contains("zzzzzzzz")).await;
        t.ctrl('d');
        t.until("the stop hint", |s| s.contains("Ctrl+C to stop")).await;
        assert!(!t.vt.quit_requested() && t.vt.busy(), "Ctrl+D doesn't exit or stop while working");
        t.vt.type_str("queued message");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the queued message", |s| s.contains("↳ queued message")).await;
        t.vt.type_str("scratch");
        t.ctrl('c');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "", "a draft is cleared first");
        assert!(t.vt.busy(), "…without interrupting");
        t.vt.type_str("my draft");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the turn to end", |t| !t.vt.busy()).await;
        t.until_vt("the queue back in the input", |t| t.vt.editor_text() == "queued message\n\nmy draft").await;
        t.until("the interrupted answer", |s| s.contains("Interrupted")).await;
        let h = t.history();
        assert!(!h.contains("turn_aborted"), "the model-only marker never shows:\n{h}");
        t.ctrl('c');
        assert_eq!(t.vt.editor_text(), "");
        t.ctrl('c');
        t.until("the exit hint", |s| s.contains("Press Ctrl+C again to exit")).await;
        assert!(!t.vt.quit_requested(), "the interrupt didn't count toward the exit");
    })
    .await
}

/// SPEC §6.8: with messages queued, ↑ selects one (↑/↓ move), Enter loads it into the input,
/// Enter saves it back at the same place, Esc puts it back unchanged and never interrupts the
/// turn, Delete removes the selected one; the queue handed back by an interrupt is in order.
#[tokio::test]
async fn a_queued_message_is_chosen_and_edited_in_place() {
    local(async {
        let slow = "z".repeat(4000);
        let mut t = Term::new(json!([{ "text": slow, "delay_ms": 20 }]), 80, 24).await;
        t.submit("go slowly").await;
        t.until("streaming", |s| s.contains("zzzzzzzz")).await;
        for m in ["first", "second", "third"] {
            t.vt.type_str(m);
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.until("the message queued", |s| s.contains(&format!("↳ {m}"))).await;
        }
        // ↑ selects the newest, ↑ again the one before it
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("the newest selected", |s| s.contains("▸ third")).await;
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("the one before selected", |s| s.contains("▸ second") && s.contains("↳ third")).await;
        // Enter loads it; Esc puts it back unchanged and the turn goes on
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the message in the input", |t| t.vt.editor_text() == "second").await;
        t.until("marked as being edited", |s| s.contains("✎ second") && s.contains("(editing)")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the input empty again", |t| t.vt.editor_text().is_empty()).await;
        t.until("the queue unchanged", |s| s.contains("↳ second") && !s.contains("(editing)")).await;
        assert!(t.vt.busy(), "Esc on a queue edit never interrupts the turn");
        // edit "second" and save it: same place, new text, nothing new queued
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("the message in the input", |t| t.vt.editor_text() == "second").await;
        t.vt.type_str(" edited");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the edit saved", |s| s.contains("↳ second edited") && !s.contains("(editing)")).await;
        t.until_vt("the input empty", |t| t.vt.editor_text().is_empty()).await;
        // Delete removes the selected one
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Up, Modifiers::NONE);
        t.until("the oldest selected", |s| s.contains("▸ first")).await;
        t.key(KeyCode::Delete, Modifiers::NONE);
        t.until("it removed", |s| !s.contains("first") && s.contains("▸ second edited")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert!(t.vt.busy(), "Esc leaves the selection without interrupting");
        // the interrupt hands back what is left, in order
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the turn to end", |t| !t.vt.busy()).await;
        t.until_vt("the queue back in the input", |t| t.vt.editor_text() == "second edited\n\nthird").await;
    })
    .await
}

/// Whether a process runs with exactly this command line (`ps`, macOS and Linux).
#[cfg(unix)]
fn process_running(command_line: &str) -> bool {
    let out = std::process::Command::new("ps").args(["-axo", "args="]).output().expect("ps");
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.trim() == command_line)
}

/// Row 4 (a command running): Esc interrupts and the working line says how to force the stop;
/// Ctrl+C then forces it (the real SIGKILL is covered in tui_pty.rs).
#[cfg(unix)]
#[tokio::test]
async fn a_running_command_stops_on_esc_and_ctrl_c_forces_it() {
    local(async {
        // The shell runs `trap` before it starts the sleep, so a process whose whole command line
        // is this (odd) `sleep` says the traps are in place: a stop sent earlier kills the shell
        // at once and never shows "stopping…" (a race under load). The workspace is untrusted
        // here, so the permissions plugin runs read-only whatever the config says (permissions.lua
        // clamps an untrusted project to read-only; the status line shows READ): the tool's sandbox
        // lets the command write no marker file, and its output is shown only when it ends.
        const NAP: &str = "sleep 30.25";
        let script = json!([
            // the traps run in the persistent shell itself, which shares its process group with
            // the sleep: both ignore the stop's SIGINT (1 s) and SIGTERM (3 s grace), so the stop
            // stays in "stopping…" for seconds and only the second Ctrl+C's SIGKILL ends it; a
            // command that exits on the first signal rightly shows "interrupted" at once
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("trap '' INT TERM HUP; {NAP}"), "description": "nap" } }] },
            { "text": "unreachable" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 80, 20).await;
        t.submit("nap").await;
        t.until("the command running", |s| s.contains("esc to interrupt") && s.contains("nap")).await;
        t.until_vt("the command to have set its traps", |_| process_running(NAP)).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the stopping hint", |s| s.contains("stopping… (Ctrl+C again to force)")).await;
        // a forced stop reaches only trees already registered (or registering within 3 s). The
        // window lasts the whole polite stop. (A past CI failure, "interrupted after 0s" with the
        // stop never seen active, was not a too-short grace: under bubblewrap the process group
        // was led by bwrap's monitor, so the polite SIGINT killed the whole sandbox at once; fixed
        // in platform/process.rs, e860379.)
        t.until_vt("the cancellation to reach the command's process tree", |_| mare_binding::stopping::active()).await;
        t.ctrl('c');
        t.until_vt("the turn to end", |t| !t.vt.busy()).await;
        assert!(!t.vt.quit_requested());
    })
    .await
}

/// Row 5 (the approval dialog): Esc denies this call and the turn goes on; Ctrl+C denies and
/// ends the turn.
#[tokio::test]
async fn approval_esc_denies_the_call_and_ctrl_c_also_stops_the_turn() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "went on after the denial" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "never said" }
        ]);
        let cfg = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        t.until("the approval dialog", |s| s.contains("Allow once") && s.contains("Deny and stop")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.idle().await;
        assert!(!cwd.join("a.txt").exists());
        assert!(t.history().contains("went on after the denial"), "Esc denies the call, the turn goes on");
        t.submit("write b").await;
        t.until("the second dialog", |s| s.contains("Allow once")).await;
        t.ctrl('c');
        t.idle().await;
        assert!(!cwd.join("b.txt").exists());
        let h = t.history();
        assert!(!h.contains("never said"), "Ctrl+C ends the turn:\n{h}");
        assert!(!t.vt.quit_requested());
    })
    .await
}

/// Rows 6 and 7: an overlay closes on Esc or Ctrl+C and ignores Ctrl+D; the completion menu
/// closes on Esc or Ctrl+C (never an interrupt, never clearing the input) and ignores Ctrl+D.
#[tokio::test]
async fn overlays_and_the_completion_menu_take_esc_and_ctrl_c_first() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("the key menu", |s| s.contains("keymap-help")).await;
        t.ctrl('d');
        t.step().await;
        assert!(t.screen().contains("keymap-help") && !t.vt.quit_requested(), "Ctrl+D does nothing over an overlay");
        t.ctrl('c');
        t.until("the menu to close", |s| s.contains("Ask mare")).await;
        assert!(!t.screen().contains("again to exit"), "closing the overlay isn't half an exit");
        // the Ctrl+T transcript closes on Ctrl+C too
        t.ctrl('t');
        t.step().await;
        t.ctrl('c');
        t.until("back from the transcript", |s| s.contains("Ask mare")).await;
        for key in ['\x1b', 'c'] {
            t.vt.type_str("/");
            t.until("the completion menu", |s| s.contains("/compact")).await;
            t.ctrl('d');
            t.step().await;
            assert_eq!(t.vt.editor_text(), "/", "Ctrl+D does nothing with the menu open");
            if key == '\x1b' {
                t.key(KeyCode::Escape, Modifiers::NONE);
            } else {
                t.ctrl('c');
            }
            t.until("the menu to close", |s| !s.contains("/compact")).await;
            assert_eq!(t.vt.editor_text(), "/", "only the menu closes");
            t.key(KeyCode::Backspace, Modifiers::NONE);
        }
        assert!(!t.vt.quit_requested());
    })
    .await
}

/// Row 8 (`!` shell mode): Esc on a bare `!` leaves the mode; Esc aborts a running `!cmd` (and
/// isn't half a double-Esc); Ctrl+C aborts one too.
#[cfg(unix)]
#[tokio::test]
async fn shell_mode_esc_leaves_it_and_esc_or_ctrl_c_abort_the_command() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("!");
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "", "Esc on an empty shell line leaves shell mode");
        t.vt.type_str("!ls");
        t.key(KeyCode::Escape, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "!ls", "with a command typed, Esc keeps it");
        t.ctrl('c');
        for stop in ['\x1b', 'c'] {
            let t0 = Instant::now();
            t.submit("!sleep 30").await;
            t.until("the command running", |s| s.contains("Running sleep 30")).await;
            if stop == '\x1b' {
                t.key(KeyCode::Escape, Modifiers::NONE);
            } else {
                t.ctrl('c');
            }
            t.until_vt("the command to stop", |t| !t.vt.busy()).await;
            assert!(t0.elapsed() < Duration::from_secs(25), "the stop waited for the 30 s sleep");
            t.until("the abort note", |s| s.contains("[command aborted]")).await;
            if stop == '\x1b' {
                // had the aborting Esc counted, this one would complete a double-Esc (/undo)
                t.vt.dismiss_notices();
                t.key(KeyCode::Escape, Modifiers::NONE);
                for _ in 0..5 {
                    t.step().await;
                }
                assert!(!t.screen().contains("Nothing to undo"), "the abort wasn't half a double-Esc");
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
        }
    })
    .await
}

/// Row 9 (compaction running): Esc cancels it quietly — no error, the conversation as it was.
#[tokio::test]
async fn esc_cancels_a_compaction_without_an_error() {
    local(async {
        let slow = format!("## Summary\n{}", "s".repeat(4000));
        // Keep this history large enough that a summary can shrink it; otherwise
        // the feasibility precheck correctly finishes before there is anything to cancel.
        let a1 = format!("a1 {}", "work ".repeat(1000));
        let a2 = format!("a2 {}", "work ".repeat(1000));
        let script = json!([{ "text": a1 }, { "text": a2 }, { "text": slow, "delay_ms": 20 }]);
        let cfg = json!({ "plugins": { "compact": { "keep_recent_tokens": 1, "recent_user_tokens": 0 } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        t.submit("one").await;
        t.idle().await;
        t.submit("two").await;
        t.idle().await;
        t.submit("/compact").await;
        t.until("the compaction running", |s| s.contains("Compacting conversation")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the quiet cancel", |s| s.contains("Compaction cancelled")).await;
        t.until_vt("the working line to go", |t| !t.vt.busy()).await;
        let s = t.screen();
        assert!(!s.contains("failed") && !s.contains("skipped") && !s.contains("incomplete"), "{s}");
        let h = t.history();
        assert!(h.contains("a1") && h.contains("a2") && !h.contains("Compacted conversation"), "{h}");
    })
    .await
}

/// "另外": with a selection in the live area, Ctrl+C copies it — no clear, no interrupt.
#[tokio::test]
async fn ctrl_c_with_a_selection_copies_it() {
    local(async {
        use mare_tui::tty::{MouseButton, MouseEventKind};
        unsafe { std::env::set_var("MARE_TEST_CLIPBOARD", "osc52") };
        // a full screen puts the live area at the bottom, where select mode maps mouse rows
        let body: String = (1..=40).map(|i| format!("line {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 70, 16).await;
        t.submit("fill the screen").await;
        t.idle().await;
        t.vt.type_str("keep me");
        t.vt.action("select-mode");
        t.until("the select-mode hints", |s| s.contains("drag select text")).await;
        let screen = t.screen();
        let (row, line) = screen.lines().enumerate().find(|(_, l)| l.contains("keep me")).expect("the input");
        let col = line.find("keep me").map(|b| line[..b].chars().count()).unwrap() as u16;
        t.vt.mouse(MouseEventKind::Down(MouseButton::Left), col, row as u16);
        t.vt.mouse(MouseEventKind::Drag(MouseButton::Left), col + 3, row as u16);
        t.step().await;
        let _ = t.vt.output();
        t.ctrl('c');
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(out.contains(&mare_binding::clipboard::osc52_sequence("keep", false).unwrap()), "{out:?}");
        assert_eq!(t.vt.editor_text(), "keep me", "the draft stays");
        assert!(!t.vt.selecting());
        unsafe { std::env::remove_var("MARE_TEST_CLIPBOARD") };
    })
    .await
}

/// Row 4b: under a running shell command the working line names the key that moves it to the
/// background; Ctrl+B does it and the turn goes on. Inside tmux (Ctrl+B is its prefix: tmux
/// passes it on after two presses) the hint asks for two presses and names the conflict.
#[cfg(unix)]
#[tokio::test]
async fn ctrl_b_moves_a_running_command_to_the_background() {
    local(async {
        let cfg = json!({ "plugins": { "permissions": { "preset": "full-access" } } });
        for tmux in [false, true] {
            let script = json!([
                { "tool_calls": [{ "name": "bash", "arguments": { "command": "sleep 30", "description": "long nap" } }] },
                { "text": "carried on" }
            ]);
            if tmux {
                unsafe { std::env::set_var("TMUX", "/tmp/tmux-test,1,0") };
            }
            let mut t = Term::with(script, cfg.clone(), 120, 20).await;
            if tmux {
                unsafe { std::env::remove_var("TMUX") };
            }
            t.submit("nap").await;
            let want = if tmux { "ctrl+b ctrl+b to run in background (tmux prefix)" } else { "· ctrl+b to run in background" };
            t.until("the background hint", |s| s.contains(want)).await;
            t.ctrl('b');
            t.idle().await;
            let h = t.history();
            assert!(h.contains("carried on") && h.contains("moved to background job"), "{h}");
        }
    })
    .await
}

/// `mare.ui.working(label, nil, {background = true})` is what earns the background-key hint;
/// the core does not look at the label.
#[tokio::test]
async fn the_background_hint_follows_the_flag_not_the_label() {
    local(async {
        let mut t = Term::new(json!([]), 100, 20).await;
        exec(&t.vt.host, r#"mare.ui.working("Sleeping on it", nil, { background = true })"#).await;
        t.until("the hint", |s| s.contains("Sleeping on it") && s.contains("to run in background")).await;
        exec(&t.vt.host, r#"mare.ui.working("Running bash")"#).await;
        t.until("no hint", |s| s.contains("Running bash") && !s.contains("to run in background")).await;
    })
    .await
}

/// `set_status(.., keep)`: on a narrow terminal a kept left segment stays whole while the rest
/// of the bar gives way; without the flag nothing is privileged.
#[tokio::test]
async fn a_kept_status_segment_stays_whole_on_a_narrow_bar() {
    local(async {
        let mut t = Term::new(json!([]), 40, 20).await;
        let set = |keep: bool| {
            format!(
                r#"local ui = mare.ui
                   ui.set_status("left", "left", nil)
                   ui.set_status("right", "right", nil)
                   ui.set_status("a", "left", ui.Line({{ ui.Span(("A"):rep(20)) }}), 0, {keep})
                   ui.set_status("b", "left", ui.Line({{ ui.Span(("B"):rep(10)) }}), 1)
                   ui.set_status("r", "right", ui.Line({{ ui.Span(("R"):rep(30)) }}), 0)"#
            )
        };
        let (a, r) = ("A".repeat(20), "R".repeat(30));
        exec(&t.vt.host, &set(false)).await;
        t.until("the plain bar", |s| s.contains(&r) && !s.contains(&a)).await;
        exec(&t.vt.host, &set(true)).await;
        t.until("the kept segment", |s| s.contains(&a) && !s.contains(&r)).await;
    })
    .await
}

/// The Lua action contract (design note B1 §4.2): an action that returns `false` declines and
/// the key goes on to the editor; one that yields first has taken the key and still finishes; an
/// error takes the key and shows a notice.
#[tokio::test]
async fn lua_actions_decline_yield_or_fail_and_the_key_follows() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(
            &t.vt.host,
            r#"mare.keymap.action("t.decline", function(ev) mare.g.ev = ev.context .. " " .. ev.key; return false end)
               mare.keymap.action("t.later", function() mare.task.sleep(1); mare.g.later = true end)
               mare.keymap.action("t.boom", function() error("boom") end)
               mare.keymap.set("editor", "x", "t.decline")
               mare.keymap.set("editor", "y", "t.later")
               mare.keymap.set("editor", "z", "t.boom")"#,
        )
        .await;
        t.step().await;
        t.vt.type_str("xyz");
        assert_eq!(t.vt.editor_text(), "x", "a declined key reaches the editor, a taken one doesn't");
        t.until("the error notice", |s| s.contains("keymap:") && s.contains("boom")).await;
        let end = Instant::now() + WAIT;
        while eval::<Option<bool>>(&t.vt.host, "return mare.g.later").await != Some(true) {
            assert!(Instant::now() < end, "the action's part after its yield never ran");
            t.step().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(eval::<String>(&t.vt.host, "return mare.g.ev").await, "editor x");
    })
    .await
}

/// The agents UI's `←` (design note agents-ui/core-batch.md §3): a Lua action bound to ← with
/// `when = "editor_empty"` runs on an empty input, and with text in the input the condition
/// fails, the key passes on and ← is the editor's cursor-left — no core action needed.
#[tokio::test]
async fn left_runs_its_binding_on_an_empty_input_else_moves_the_cursor() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(
            &t.vt.host,
            r#"mare.g.left = 0
               mare.keymap.action("t.left", function() mare.g.left = mare.g.left + 1 end)
               mare.keymap.set("editor", "<Left>", "t.left", { when = "editor_empty" })"#,
        )
        .await;
        t.step().await;
        t.key(KeyCode::Left, Modifiers::NONE);
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.left").await, 1, "empty input: the binding");
        t.vt.type_str("ab");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.vt.type_str("X");
        assert_eq!(t.vt.editor_text(), "aXb", "with text: the cursor moved left");
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.left").await, 1, "and the binding didn't run");
    })
    .await
}

#[tokio::test]
async fn queue_menu_moves_and_sends_original_identities_through_the_durable_inbox() {
    local(async {
        for selection in [1,2] {
            let mut t=Term::new(json!([{"text":"sent original inputs"}]),100,32).await;
            expose(&t.vt.host);
            exec(&t.vt.host,r#"
                local moved_tx,moved_rx=mare.task.channel()
                MOVED=moved_rx
                C.cordis:on('queue/changed',function() if MENU_PENDING then MENU_PENDING=false;moved_tx:send(true) end end,{prepend = true})
                local ready_tx,ready_rx=mare.task.channel()
                local release_tx,release_rx=mare.task.channel()
                READY,RELEASE=ready_rx,release_tx
                local first=true
                C.cordis:get("policy"):voter('request/ready',function()
                    if first then first=false;ready_tx:send(true);release_rx:recv() end
                end)
                local consume_tx,consume_rx=mare.task.channel()
                local accept_tx,accept_rx=mare.task.channel()
                CONSUME,ACCEPT=consume_rx,accept_tx
                C.cordis:get("policy"):voter('session/commit-ready',function(batch)
                    if #batch.messages>0 then
                        CONSUMING=batch.messages
                        consume_tx:send(true)
                        accept_rx:recv()
                    end
                end)
            "#).await;
            t.submit("held initial turn").await;
            exec(&t.vt.host,"READY:recv()").await;
            for text in ["first menu input","second menu input"] {
                t.vt.type_str(text);
                t.key(KeyCode::Enter,Modifiers::NONE);
                t.until("queued input",|screen|screen.contains(text)).await;
            }
            let before:String=eval(&t.vt.host,"local q=A:list_queue().data;return q[1].input_id..','..q[2].input_id").await;
            exec(&t.vt.host,"MENU_PENDING=true").await;
            t.key(KeyCode::Enter,Modifiers::NONE);
            t.until("queue menu",|screen|screen.contains("Steer now") && screen.contains("Interrupt and send")).await;
            if selection==2 {t.key(KeyCode::Down,Modifiers::NONE);}
            t.key(KeyCode::Enter,Modifiers::NONE);
            exec(&t.vt.host,"MOVED:recv()").await;
            if selection==1 {
                t.until("both steering entries",|screen|screen.matches("(steering)").count()==2).await;
                let after:String=eval(&t.vt.host,"local q=A:list_queue().data;assert(#q==2 and q[1].lane=='steer' and q[2].lane=='steer');return q[1].input_id..','..q[2].input_id").await;
                assert_eq!(after,before,"Steer now must move the whole batch without replacing identities");
                exec(&t.vt.host,"A:cancel({clear_queue=false});RELEASE:send(true)").await;
                t.until_vt("cancelled held turn",|t|!t.vt.busy()).await;
            } else {
                exec(&t.vt.host,"RELEASE:send(true);CONSUME:recv()").await;
                let after:String=eval(&t.vt.host,"assert(#CONSUMING==2);return CONSUMING[1]._queue_id..','..CONSUMING[2]._queue_id").await;
                assert_eq!(after,before,"Interrupt and send consumes the original identified messages");
                exec(&t.vt.host,"ACCEPT:send(true)").await;
                t.until_vt("queued turn completed",|t|!t.vt.busy()).await;
            }
            t.vt.host.shutdown().await;
            let h=t._env.host().builtins(&["jobs", "compact", "shell-mode"]).resume().build().await;
            expose(&h);
            if selection==1 {
                let after:String=eval(&h,"local q=A:list_queue().data;assert(#q==2);return q[1].input_id..','..q[2].input_id").await;
                assert_eq!(after,before,"every moved item survives restart");
            } else {
                let (queued,delivered):(i64,i64)=eval(&h,"local n=0;for _,m in ipairs(A:list_messages().data) do if m._queue_id then n=n+1 end end;return #A:list_queue().data,n").await;
                assert_eq!((queued,delivered),(0,2),"sent menu inputs never replay after restart");
            }
            h.shutdown().await;
        }
    }).await
}

/// §14 ordered chains: `ui:handler(kind, name, {order}, fn)` runs the handlers of `submit` /
/// `interrupt` in ascending order (equal orders in registration order), stops at the first that
/// returns true, and a disposed handler leaves the chain; with none handling, ui's own routing runs.
#[tokio::test]
async fn ui_handlers_run_in_order_and_a_disposed_one_leaves_the_chain() {
    local(async {
        let mut t = Term::new(json!([{ "text": "routed by ui" }]), 60, 16).await;
        global(&t.vt.host, "UI", t.vt.host.service_table("ui").unwrap());
        exec(
            &t.vt.host,
            r#"ORDER = {}
            local function probe(label, handles)
              return function(ev)
                ORDER[#ORDER + 1] = label .. ":" .. tostring(ev.text or "")
                return handles
              end
            end
            UI:handler("interrupt", "a", { order = 20 }, probe("a", false))
            UI:handler("interrupt", "b", { order = 10 }, probe("b", false))
            STOP = UI:handler("interrupt", "c", { order = 20 }, probe("c", true))
            UI:handler("interrupt", "d", { order = 30 }, probe("d", false))
            UI:handler("submit", "claim", { order = 10 }, function(ev)
              ORDER[#ORDER + 1] = "claim:" .. ev.text
              return ev.text == "mine"
            end)"#,
        )
        .await;
        let host = t.vt.host.clone();
        let recorded = async |n: i64| {
            wait_until(WAIT_SECS, "handlers ran", async || eval::<i64>(&host, "return #ORDER").await >= n).await;
            eval::<Vec<String>>(&host, "return ORDER").await
        };
        t.key(KeyCode::Escape, Modifiers::NONE);
        let order = recorded(4).await;
        // interrupt: every participant runs (one Esc stops everything running, as on the old
        // engine), ascending order, ties in registration order
        assert_eq!(order, vec!["b:", "a:", "c:", "d:"], "ascending order, ties in registration order, all run");
        exec(&t.vt.host, "ORDER = {}; STOP()").await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        let order = recorded(3).await;
        assert_eq!(order, vec!["b:", "a:", "d:"], "a disposed handler leaves the chain");
        // submit: the claimed line stops at the handler (ui's routing never sends it)
        exec(&t.vt.host, "ORDER = {}").await;
        t.vt.type_str("mine");
        t.key(KeyCode::Enter, Modifiers::NONE);
        let order = recorded(1).await;
        assert_eq!(order, vec!["claim:mine"]);
        assert!(!t.screen().contains("routed by ui"), "a claimed line reached the model");
    })
    .await
}

/// The ui:handler chains run without an attached UI too (RPC `command.run`, headless): the host
/// emits input/submit and reads `ev.handled` (mare-api1: commands moved to ui:handler answered
/// "unhandled command" over RPC when only the attached-UI routing ran the chain).
#[tokio::test]
async fn ui_handlers_run_without_an_attached_ui() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "UI", h.service_table("ui").unwrap());
        exec(
            &h,
            r#"SEEN = {}
            local seen = SEEN
            UI:handler("submit", "probe", { order = 10 }, function(ev) seen[#seen + 1] = ev.text; return true end)"#,
        )
        .await;
        // the RPC `command.run` path: the host emits input/submit and reads ev.handled
        let reply = h.submit_command("probe line").await;
        assert!(reply.get("message").and_then(|m| m.as_str()).is_none_or(|m| !m.contains("unhandled")), "{reply}");
        assert_eq!(eval::<Vec<String>>(&h, "return SEEN").await, vec!["probe line"]);
        h.shutdown().await;
    })
    .await
}

/// One interrupt reaches every participant: with two things running (a review and a `!cmd`, say),
/// a single Esc stops both and is handled if any took it; a submit still stops at the first
/// handler that takes the line (coordinator's ruling on the ordered chains).
#[tokio::test]
async fn one_interrupt_reaches_every_running_participant() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "UI", h.service_table("ui").unwrap());
        let handled: (Vec<String>, bool, Vec<String>, bool) = eval(
            &h,
            r#"local stopped, claimed = {}, {}
            UI:handler("interrupt", "review", { order = 10 }, function() stopped[#stopped + 1] = "review"; return true end)
            UI:handler("interrupt", "shell", { order = 10 }, function() stopped[#stopped + 1] = "shell"; return true end)
            UI:handler("interrupt", "idle", { order = 20 }, function() stopped[#stopped + 1] = "idle"; return false end)
            UI:handler("submit", "first", { order = 10 }, function() claimed[#claimed + 1] = "first"; return true end)
            UI:handler("submit", "second", { order = 20 }, function() claimed[#claimed + 1] = "second"; return true end)
            local esc, line = {}, { text = "plain" }
            C.cordis:get("bus"):emit("key/interrupt", esc)
            C.cordis:get("bus"):emit("input/submit", line)
            return stopped, esc.handled == true, claimed, line.handled == true"#,
        )
        .await;
        assert_eq!(handled.0, vec!["review", "shell", "idle"], "every interrupt participant runs");
        assert!(handled.1, "the interrupt is handled when any participant took it");
        assert_eq!(handled.2, vec!["first"], "a submit stops at the first handler that takes it");
        assert!(handled.3);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn global_bindings_reach_editor_and_transcript() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("global", "<F5>", function() mare.g.N = (mare.g.N or 0) + 1 end)
               mare.keymap.set("global", "q", function() mare.g.Q = true end)"#,
        )
        .await;
        t.step().await;
        t.key(KeyCode::Function(5), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.N").await, 1);
        t.vt.type_str("q");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "q", "printable key in editor bypasses global");
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return mare.g.Q").await, None);
        t.ctrl('t');
        t.until("transcript open", |s| s.contains("Transcript (expanded)")).await;
        t.key(KeyCode::Function(5), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.N").await, 2);
    })
    .await
}

#[tokio::test]
async fn transcript_sequences_and_typed_search() {
    local(async {
        let body: String = (1..=40).map(|i| format!("row {i}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 80, 14).await;
        t.submit("fill").await;
        t.idle().await;
        exec(
            &t.vt.host,
            r#"mare.keymap.set("transcript", "g", false)
               mare.keymap.set("transcript", "g g", "view.top")
               mare.keymap.set("transcript.search", "<F6>", false)
               mare.keymap.set("global", "<F6>", function() _G.F6 = true end)"#,
        )
        .await;
        t.ctrl('t');
        t.until("transcript at end", |s| s.contains("row 40") && !s.contains("Transcript (expanded)")).await;
        // First `g` enters sequence prefix and shows the which-key popup with `view.top`.
        t.key(KeyCode::Char('g'), Modifiers::NONE);
        t.until("which-key popup shows pending continuation", |s| s.contains("row 40") && s.contains("view.top")).await;
        t.key(KeyCode::Char('g'), Modifiers::NONE);
        t.until("g g jumps to top", |s| s.contains("Transcript (expanded)") && !s.contains("view.top")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        // Unbind (`false`) in `transcript.search` stops the whole chain before `global`.
        t.key(KeyCode::Function(6), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return _G.F6").await, None);
        t.vt.type_str("q");
        t.until("typing q goes into search query", |s| s.contains("/q") && s.contains("Transcript (expanded)")).await;
    })
    .await
}

/// `global` bindings cannot steal editor kernel keys (`Up`, `Backspace`, etc.) or show
/// printable `global` keys in `?` / `mare.ui.keymap()`, while non-printable `global` bindings
/// show in `/hotkeys` and run in the editor.
#[tokio::test]
async fn global_keys_do_not_steal_editor_kernel_or_list_printable_in_help() {
    local(async {
        let mut t = Term::new(json!([]), 100, 60).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("global", "<Up>", function() _G.G_UP = true end, { desc = "g up" })
               mare.keymap.set("global", "q", function() _G.G_Q = true end, { desc = "g q" })
               mare.keymap.set("global", "<F5>", function() _G.G_F5 = true end, { desc = "g f5" })"#,
        )
        .await;
        t.vt.type_str("q");
        assert_eq!(t.vt.editor_text(), "q");
        t.key(KeyCode::Up, Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<(Option<bool>, Option<bool>)>(&t.vt.host, "return _G.G_Q, _G.G_UP").await, (None, None));
        t.key(KeyCode::Function(5), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return _G.G_F5").await, Some(true));
        let has_q: bool = eval(&t.vt.host, "return mare.ui.keymap()['q'] ~= nil").await;
        assert!(!has_q, "printable global key must be excluded from mare.ui.keymap()");

        t.ctrl('c');
        t.step().await;
        t.submit("/hotkeys").await;
        t.until("hotkeys open", |s| s.contains("Input editor") && s.contains("g f5")).await;
        assert!(!t.screen().contains("g q"), "printable global key must not show in /hotkeys:\n{}", t.screen());
    })
    .await
}

/// SPEC §6.6: runtime `text` rebinds and masks apply identically in the main input and `ui.input`.
/// Reference: Kimi Code `packages/pi-tui/test/keybindings.test.ts:58`; Codex `codex-rs/tui/src/keymap.rs:4498`.
#[tokio::test]
async fn text_keys_follow_rebinds_in_the_input_and_the_dialog() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("text", "<M-l>", "text.line_end")
               mare.keymap.set("text", "<C-l>", "text.line_end")"#,
        )
        .await;
        t.step().await;

        // Alt+L (unbound in `editor`) reaches `text` in the main input.
        t.vt.type_str("abc");
        t.key(KeyCode::Home, Modifiers::NONE);
        t.key(KeyCode::Char('l'), Modifiers::ALT);
        t.vt.type_str("d");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "abcd", "Alt+L rebound to text.line_end in main input");

        // In ui.input (`input -> text`, without `editor`), Ctrl+L is not shadowed by `editor`'s redraw.
        exec(
            &t.vt.host,
            r#"INPUT_RES = 'pending'; mare.task.spawn(function() local v, err = mare.ui.input({ title = 'TextPrompt' }); INPUT_RES = { v = v, err = err } end)"#,
        )
        .await;
        t.until("input dialog open", |s| s.contains("TextPrompt")).await;
        t.vt.type_str("abc");
        t.key(KeyCode::Home, Modifiers::NONE);
        t.ctrl('l');
        t.vt.type_str("d");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("input dialog closed", |s| !s.contains("TextPrompt")).await;
        assert_eq!(
            eval::<String>(&t.vt.host, "return type(INPUT_RES) == 'table' and INPUT_RES.v or ''").await,
            "abcd",
            "Ctrl+L rebound to text.line_end in ui.input"
        );

        exec(&t.vt.host, r#"mare.keymap.set("text", "<C-w>", false)"#).await;
        t.step().await;
        t.ctrl('w');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "abcd", "Ctrl+W masked to false deletes nothing in main input");

        exec(
            &t.vt.host,
            r#"INPUT_RES2 = 'pending'; mare.task.spawn(function() local v, err = mare.ui.input({ title = 'MaskPrompt' }); INPUT_RES2 = { v = v, err = err } end)"#,
        )
        .await;
        t.until("second input dialog open", |s| s.contains("MaskPrompt")).await;
        t.vt.type_str("abcd");
        t.ctrl('w');
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("second input dialog closed", |s| !s.contains("MaskPrompt")).await;
        assert_eq!(
            eval::<String>(&t.vt.host, "return type(INPUT_RES2) == 'table' and INPUT_RES2.v or ''").await,
            "abcd",
            "Ctrl+W masked to false deletes nothing in ui.input"
        );
    })
    .await
}

/// SPEC §6.8.1 rows 2/11: `editor` context bindings beat `text` bindings (Ctrl+D, Ctrl+B, Alt+Enter).
#[tokio::test]
async fn editor_keys_beat_text_keys() {
    local(async {
        let mut t = Term::new(json!([{ "text": "z".repeat(4000), "delay_ms": 20 }]), 100, 30).await;
        expose(&t.vt.host);

        t.vt.type_str("ab");
        t.key(KeyCode::Home, Modifiers::NONE);
        t.ctrl('d');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "b", "Ctrl+D deletes forward on a draft");

        t.ctrl('b');
        t.vt.type_str("x");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "xb", "Ctrl+B moves left when nothing is running");
        t.ctrl('c');
        t.step().await;

        exec(
            &t.vt.host,
            r#"INPUT_NL = 'pending'; mare.task.spawn(function() local v, err = mare.ui.input({ title = 'AltEnterPrompt' }); INPUT_NL = { v = v, err = err } end)"#,
        )
        .await;
        t.until("input dialog open", |s| s.contains("AltEnterPrompt")).await;
        t.vt.type_str("a");
        t.key(KeyCode::Enter, Modifiers::ALT);
        t.vt.type_str("b");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("input dialog closed", |s| !s.contains("AltEnterPrompt")).await;
        assert_eq!(
            eval::<String>(&t.vt.host, "return type(INPUT_NL) == 'table' and INPUT_NL.v or ''").await,
            "a\nb",
            "Alt+Enter in ui.input inserts a newline"
        );

        t.submit("go slowly").await;
        t.until("streaming", |s| s.contains("zzzzzzzz")).await;
        t.vt.type_str("follow up item");
        t.key(KeyCode::Enter, Modifiers::ALT);
        t.until("follow-up queued", |s| s.contains("↳ follow up item")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("turn settled", |t| !t.vt.busy()).await;
        t.ctrl('c');
        t.step().await;

        assert!(t.vt.editor_text().is_empty());
        t.ctrl('d');
        t.step().await;
        assert!(t.vt.quit_requested(), "Ctrl+D on empty idle input triggers quit-if-empty");
    })
    .await
}

/// SPEC §6.6: with keymap-default off, typing still works, Enter does not submit, and /keys reports
/// `editor.submit` under "No key".
#[tokio::test]
async fn without_keymap_default_text_still_types_and_doctor_reports_submit() {
    local(async {
        let config = json!({"plugins": {"keymap-default": {"enabled": false}}});
        let mut t = Term::with(json!([{ "text": "should not run" }]), config, 100, 40).await;
        expose(&t.vt.host);
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("hello");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "hello", "Enter must not submit when keymap-default is off");
        assert_eq!(t.vt.turns_ended(), 0, "no turn started");

        t.ctrl('c');
        t.step().await;
        exec(&t.vt.host, r#"C.cordis:get("commands"):run("/hotkeys")"#).await;
        t.until("hotkeys overlay", |s| s.contains("No key") && s.contains("editor.submit")).await;
        assert!(
            eval::<bool>(
                &t.vt.host,
                r#"for _, a in ipairs(mare.keymap.actions()) do
                    if a.name == "editor.submit" and a.essential == true and #mare.keymap.hint(a.name, "editor") == 0 then
                        return true
                    end
                end
                return false"#
            )
            .await,
            "editor.submit must be essential with no hint key"
        );
    })
    .await
}

#[allow(non_snake_case)]
#[tokio::test]
async fn keymap_default_text_bindings_equal_DEFAULT_TEXT_KEYS() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().user_config(false).no_session().build().await;
        let mut actual: Vec<[String; 2]> = eval(
            &h,
            r#"local out = {}
            for _, b in ipairs(mare.keymap.list()) do
                if b.context == "text" then
                    out[#out + 1] = { b.key, b.action }
                end
            end
            return out"#,
        )
        .await;
        actual.sort();
        let mut expected: Vec<[String; 2]> = mare_tui::editor::DEFAULT_TEXT_KEYS
            .iter()
            .map(|&(k, op)| [mare_tui::keys::normalize_key(k), op.name().to_string()])
            .collect();
        expected.sort();
        assert_eq!(actual, expected);
        h.shutdown().await;
    })
    .await
}

/// Kimi Code parity (`packages/pi-tui/test/keybindings.test.ts:6`): Ctrl+J inserts a newline.
#[tokio::test]
async fn ctrl_j_inserts_newline_in_main_input() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.type_str("a");
        t.ctrl('j');
        t.vt.type_str("b");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "a\nb");
    })
    .await
}

#[tokio::test]
async fn backspace_steps_back_shell_mode_on_empty_main_input() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("!!");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "!!", "!! enters shell mode level 2");
        assert!(t.screen().contains("!!"), "shell level 2 prompt shown:\n{}", t.screen());
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "!", "first Backspace steps back to level 1");
        assert!(!t.screen().contains("!!") && t.screen().contains("! "), "{}", t.screen());
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "", "second Backspace exits shell mode");
        assert!(t.screen().contains("Ask mare"), "second Backspace exits shell mode:\n{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn backslash_enter_continues_line_in_main_input() {
    local(async {
        let mut t = Term::new(json!([{ "text": "ok" }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("hello\\");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "hello\n", "trailing backslash + Enter inserts newline");
        assert_eq!(t.vt.turns_ended(), 0, "did not submit on backslash continuation");
        t.vt.type_str("world");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        let h = t.history();
        assert!(h.contains("hello") && h.contains("world") && h.contains("ok"), "{h}");
    })
    .await
}

/// Codex `codex-rs/tui/src/bottom_pane/textarea.rs:3560-3573`: Shift+Backspace/Delete still delete,
/// and Shift+İ still inserts cleanly in the main input.
#[tokio::test]
async fn shift_backspace_and_shift_delete_edit_in_main_input() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("abc");
        t.key(KeyCode::Backspace, Modifiers::SHIFT);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "ab", "Shift+Backspace deletes backward");
        t.key(KeyCode::Left, Modifiers::SHIFT);
        t.key(KeyCode::Delete, Modifiers::SHIFT);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "a", "Shift+Left + Shift+Delete deletes forward");
        t.key(KeyCode::Char('İ'), Modifiers::SHIFT);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "aİ", "Turkish capital İ inserts without being dropped");
    })
    .await
}

/// Ref: Kimi `packages/pi-tui/src/keybindings.ts:7-90`, Codex `textarea/editing.rs:25-62`,
/// & `m9-plan.md:121-126` (`text.select_*`, `text.redo`, and selection replacement in TUI).
#[tokio::test]
async fn text_selection_and_redo_work_end_to_end_in_main_input() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.type_str("hello brave world");
        t.step().await;
        // Select "world" via Ctrl+Shift+Left (`text.select_word_left`) and replace by typing "mare".
        t.key(KeyCode::Left, Modifiers::CONTROL | Modifiers::SHIFT);
        t.vt.type_str("mare");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "hello brave mare");
        // Undo (`Ctrl+_` -> `text.undo`) restores "hello brave world".
        t.ctrl('_');
        t.step().await;
        assert_eq!(t.vt.editor_text(), "hello brave world");
        // Redo (`Ctrl+Shift+Z` -> `text.redo`) restores "hello brave mare".
        t.key(KeyCode::Char('z'), Modifiers::CONTROL | Modifiers::SHIFT);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "hello brave mare");
        // Cross-line selection via Shift+Enter + Shift+Up + Shift+End, then Backspace deletes "\nline2".
        t.key(KeyCode::Enter, Modifiers::SHIFT);
        t.vt.type_str("line2");
        t.key(KeyCode::Up, Modifiers::SHIFT);
        t.key(KeyCode::End, Modifiers::SHIFT);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        t.step().await;
        assert_eq!(t.vt.editor_text(), "hello brave mare");
    })
    .await
}

/// Ref: b-m9-ed1 mandatory fix (`paste.rs:111`, Codex `textarea.rs:480-496`) + `render.rs` `editor.selection`.
#[tokio::test]
async fn modal_input_multiline_paste_over_selection_and_left_does_not_panic() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;

        exec(
            &t.vt.host,
            r#"mare.task.spawn(function() MODAL_RES = mare.ui.input({ title = "Edit", default = "hello world" }) end)"#,
        )
        .await;
        t.until("input modal opened", |s| s.contains("hello world")).await;

        // Reverse-select "hello world", paste multi-line text, press Left -> must replace & not panic.
        t.key(KeyCode::Home, Modifiers::SHIFT);
        t.vt.paste("a\nb");
        t.step().await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.step().await;
        // Undo restores "hello world"; Redo (<M-S-z>) restores "a\nb".
        t.ctrl('_');
        t.step().await;
        assert!(t.screen().contains("hello world"), "undo in input modal:\n{}", t.screen());
        t.key(KeyCode::Char('z'), Modifiers::ALT | Modifiers::SHIFT);
        t.step().await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("modal answered", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return MODAL_RES == 'a\\nb'"))
                .unwrap_or(false)
        })
        .await;
    })
    .await
}

/// SPEC §6.6 & M9-U7: plugin actions declare default keys (`opts.keys`) owned by the plugin,
/// `ui.key` is removed, unknown action names do not fall back to `key/<name>` events, and
/// disposing/unloading the plugin removes both its action and default bindings while restoring
/// lower bindings.
#[tokio::test]
async fn m9_u7_plugin_action_default_keys_no_ui_key_and_no_key_event_fallback() {
    local(async {
        let lua = mlua::Lua::new();
        let value: mlua::Value = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
        let contracts = mare_kernel::contracts::parse_contracts(&lua, value).unwrap();
        assert!(!contracts["ui"].methods.contains_key("key"), "ui.key contract must be removed");

        let env = TestEnv::new().await;
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let plugin_path = plugins_dir.join("u7_probe.lua");
        std::fs::write(
            &plugin_path,
            r#"return {
                name = "u7-probe",
                inject = { "ui" },
                apply = function(ctx)
                    assert(ctx.ui.key == nil, "ui.key must be removed")
                    ctx.ui:action("u7.ping", function()
                        mare.g.u7_hits = (mare.g.u7_hits or 0) + 1
                    end, {
                        desc = "u7 sample action",
                        contexts = { "editor" },
                        keys = { editor = { "<M-9>" } },
                    })
                end,
            }"#,
        )
        .unwrap();
        let mut b = env
            .host()
            .builtins(&["review", "jobs"])
            .user_plugins()
            .faux(json!([]))
            .no_session()
            .config(json!({ "logo": false, "plugins": { "onboarding": { "extras": false } } }));
        b.opts.mode = Mode::Tui;
        let owned = OwnedVt::new(env, b.opts, 80, 24).await;
        let mut t = Term { owned, parser: vt100::Parser::new(nz(24), nz(80), 2000), ended: 0 };
        t.step().await;
        t.until_vt("startup", |t| !t.vt.starting()).await;

        // 1) UI contract no longer exposes `key`; review & tools own named actions.
        let (has_review_action, has_bg_action): (bool, bool) = eval(
            &t.vt.host,
            r#"local has_review, has_bg = false, false
            for _, a in ipairs(mare.keymap.actions()) do
                if a.name == "review.viewer" then has_review = true end
                if a.name == "background" then has_bg = true end
            end
            return has_review, has_bg"#,
        )
        .await;
        assert!(has_review_action, "review must register review.viewer action");
        assert!(has_bg_action, "tools must register background action");

        // 2) Plugin action's default key works and shows up in hints.
        exec(&t.vt.host, "mare.g.u7_hits = 0").await;
        let hints: Vec<String> = eval(&t.vt.host, r#"return mare.keymap.hint("u7.ping", "editor")"#).await;
        assert_eq!(hints, vec!["alt+9".to_string()]);
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_hits").await, 1);

        // 3) User rebind + unbind (`false`) + `del` restores plugin default.
        exec(
            &t.vt.host,
            r#"USER_H = mare.keymap.set("editor", "<M-9>", function() mare.g.user_hits = (mare.g.user_hits or 0) + 1 end, { desc = "user override" })"#,
        )
        .await;
        t.step().await;
        exec(&t.vt.host, "mare.g.user_hits = 0").await;
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.user_hits").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_hits").await, 1);

        exec(&t.vt.host, "USER_H:remove()").await;
        t.step().await;
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_hits").await, 2, "default returns after override");
        exec(&t.vt.host, r#"MASK_H = mare.keymap.set("editor", "<M-9>", false)"#).await;
        t.step().await;
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_hits").await, 2, "false masks the default");
        exec(&t.vt.host, "MASK_H:remove()").await;
        t.step().await;
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_hits").await, 3, "default returns after unmasking");
        exec(
            &t.vt.host,
            r#"USER_H = mare.keymap.set("editor", "<M-9>", function() mare.g.user_hits = mare.g.user_hits + 1 end)"#,
        )
        .await;

        // Unload plugin -> removes its action & default key, user override still intact; remove user override -> nothing handles Alt+9.
        std::fs::remove_file(&plugin_path).unwrap();
        t.vt.host.reload_all().await.unwrap();
        t.step().await;
        let post_hints: Vec<String> = eval(&t.vt.host, r#"return mare.keymap.hint("u7.ping", "editor")"#).await;
        assert!(post_hints.is_empty(), "plugin action hint must be gone after dispose: {post_hints:?}");
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.user_hits").await, 2, "user override survives unload");
        exec(&t.vt.host, "USER_H:remove()").await;
        t.step().await;
        assert!(
            eval::<bool>(&t.vt.host, r#"return mare.ui.keymap()["alt+9"] == nil"#).await,
            "plugin default key must be removed on dispose"
        );

        // 4) Unregistered action name must NOT emit `key/<name>` fallback event.
        exec(
            &t.vt.host,
            r#"mare.g.phantom = 0
            mare.g.interrupt_seen = false
            mare.on("key/phantom_u7", function() mare.g.phantom = mare.g.phantom + 1 end)
            mare.on("key/interrupt", function() mare.g.interrupt_seen = true end)
            mare.keymap.set("editor", "<M-8>", "phantom_u7")"#,
        )
        .await;
        t.step().await;
        t.key(KeyCode::Char('8'), Modifiers::ALT);
        // The following interrupt is queued after the key and gives the event loop a visible barrier.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("interrupt event after unknown action", |t| {
            futures_util::FutureExt::now_or_never(eval::<bool>(&t.vt.host, "return mare.g.interrupt_seen"))
                .unwrap_or(false)
        })
        .await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.phantom").await, 0, "must not emit key/<name>");
    })
    .await
}

/// Existing user and runtime bindings survive plugin defaults and are restored after unload.
#[tokio::test]
async fn m9_u7_existing_bindings_survive_plugin_load_and_reload() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"mare.keymap.action("u7.user", function() mare.g.u7_user = (mare.g.u7_user or 0) + 1 end)
               mare.keymap.set("editor", "<M-9>", "u7.user")"#,
        )
        .unwrap();
        let mut b = env
            .host()
            .user_config(false)
            .faux(json!([]))
            .no_session()
            .config(json!({ "logo": false, "plugins": { "onboarding": { "extras": false } } }));
        b.opts.mode = Mode::Tui;
        let owned = OwnedVt::new(env, b.opts, 80, 24).await;
        let mut t = Term { owned, parser: vt100::Parser::new(nz(24), nz(80), 2000), ended: 0 };
        t.step().await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"mare.g.u7_user, mare.g.u7_earlier, mare.g.u7_plugin = 0, 0, 0
               mare.keymap.action("u7.earlier", function() mare.g.u7_earlier = (mare.g.u7_earlier or 0) + 1 end)
               mare.keymap.set("editor", "<M-8>", "u7.earlier")"#,
        )
        .await;
        t.step().await;
        assert!(eval::<bool>(&t.vt.host, r#"for _, e in ipairs(mare.keymap._maps["alt+9"]) do if e.action == "u7.user" and e.rank == 2 then return true end end return false"#).await, "init.lua binding must have user rank");
        assert_eq!(eval::<Vec<String>>(&t.vt.host, r#"return mare.keymap.hint("u7.user", "editor")"#).await, vec!["alt+9"]);
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        t.key(KeyCode::Char('8'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_user").await, 1);
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_earlier").await, 1);

        let plugin_path = plugins.join("u7_layers.lua");
        std::fs::write(&plugin_path, r#"return {name = "u7-layers", inject = {"ui"}, apply = function(ctx)
            ctx.ui:action("u7.plugin", function() mare.g.u7_plugin = (mare.g.u7_plugin or 0) + 1 end,
                {keys = {editor = {"<M-8>", "<M-9>"}}})
        end}"#).unwrap();
        t.vt.host.reload_all().await.unwrap();
        t.step().await;
        assert_eq!(eval::<Vec<String>>(&t.vt.host, r#"return mare.keymap.hint("u7.user", "editor")"#).await, vec!["alt+9"]);
        let plugin_hints: Vec<String> = eval(&t.vt.host, r#"return mare.keymap.hint("u7.plugin", "editor")"#).await;
        assert!(plugin_hints.iter().any(|key| key == "alt+8"), "plugin default hint: {plugin_hints:?}");
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        t.key(KeyCode::Char('8'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_user").await, 2, "user rank survives plugin load");
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_plugin").await, 1, "newer runtime default wins over the older runtime binding");
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_earlier").await, 1);

        std::fs::remove_file(&plugin_path).unwrap();
        t.vt.host.reload_all().await.unwrap();
        t.step().await;
        assert!(eval::<Vec<String>>(&t.vt.host, r#"return mare.keymap.hint("u7.plugin", "editor")"#).await.is_empty());
        assert_eq!(eval::<Vec<String>>(&t.vt.host, r#"return mare.keymap.hint("u7.user", "editor")"#).await, vec!["alt+9"]);
        assert_eq!(eval::<Vec<String>>(&t.vt.host, r#"return mare.keymap.hint("u7.earlier", "editor")"#).await, vec!["alt+8"]);
        t.key(KeyCode::Char('9'), Modifiers::ALT);
        t.step().await;
        t.key(KeyCode::Char('8'), Modifiers::ALT);
        t.step().await;
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_user").await, 3);
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_earlier").await, 2, "unload restores the pre-existing lower binding");
        assert_eq!(eval::<i64>(&t.vt.host, "return mare.g.u7_plugin").await, 1);
    }).await
}

#[tokio::test]
async fn m9_u7_ctrl_b_declines_on_empty_input_and_reaches_the_editor() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"local invoke = mare.keymap._invoke
            mare.keymap._invoke = function(name, ev)
              local result = invoke(name, ev)
              if name == "background" then mare.g.bg_seen, mare.g.bg_result = true, result end
              return result
            end"#,
        )
        .await;
        assert_eq!(t.vt.editor_text(), "");
        t.ctrl('b');
        t.step().await;
        assert!(eval::<bool>(&t.vt.host, "return mare.g.bg_seen == true and mare.g.bg_result == false").await);
        assert_eq!(t.vt.editor_text(), "");
        t.vt.type_str("ab");
        t.ctrl('b');
        t.vt.type_str("X");
        t.step().await;
        assert_eq!(t.vt.editor_text(), "aXb", "declined background action must leave Ctrl+B to the editor");
    })
    .await
}

#[tokio::test]
async fn m9_u7_action_rebinds_each_updated_key_once() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(
            &t.vt.host,
            r#"local a = mare.keymap.set("editor", "<M-9>", "u7.count")
            local b = mare.keymap.set("editor", "<M-8>", "u7.count")
            local old, calls = mare.ui._set_bindings, {}
            mare.ui._set_bindings = function(ctx, key, list)
              if ctx == "editor" then calls[key] = (calls[key] or 0) + 1 end
              return old(ctx, key, list)
            end
            local ok, err = pcall(function()
              local h = mare.keymap.action("u7.count", function() end, {keys = {editor = "<M-9>"}})
              assert(calls["alt+9"] == 1 and calls["alt+8"] == 1, "registration: " .. mare.json.encode(calls))
              calls = {}
              h:remove()
              assert(calls["alt+9"] == 1 and calls["alt+8"] == 1, "removal: " .. mare.json.encode(calls))
              calls = {}
              local registered = pcall(mare.keymap.action, "u7.count", function() end,
                {keys = {editor = {"<M-9>", "<C-c>"}}})
              assert(not registered, "reserved key must roll back the action")
              assert(calls["alt+9"] == 2 and calls["alt+8"] == 1, "rollback: " .. mare.json.encode(calls))
            end)
            mare.ui._set_bindings = old
            a:remove(); b:remove()
            assert(ok, err)"#,
        )
        .await;
    })
    .await
}
