//! The agents screen (`agents` plugin, SPEC §5.12 part four; agents-ui lua-batch.md): this
//! session's sub-agents, the live view of one, ← on an empty input, the Peers tab.

use super::*;

/// A sub-agent of this session: a sub-session file (`session:child`) with one message.
async fn child(t: &Term) {
    expose(&t.vt.host);
    exec(
        &t.vt.host,
        r#"CH = S:child({ run_id = "r1", seq = 1, label = "explorer" })
           function SAY(text)
             CH.append({ type = "message", message = { role = "assistant", content = { { type = "text", text = text } } } })
           end
           SAY("mapping the crate")"#,
    )
    .await;
}

/// /agents lists the sub-agent; Enter opens its conversation read-only and live (what it writes
/// next shows up); Esc in that view comes back to the list, not to the main screen.
#[tokio::test]
async fn agents_lists_a_sub_agent_and_enter_opens_its_live_view() {
    local(async {
        let config = json!({ "plugins": { "session": { "transcript_poll_ms": 20 } } });
        let mut t = Term::with(json!([]), config, 80, 24).await;
        child(&t).await;
        t.submit("/agents").await;
        t.until("the list", |s| s.contains("Agents") && s.contains("explorer") && s.contains("running")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("its conversation", |s| s.contains("mapping the crate")).await;
        // the header names the view's own keys from the keymap (`ui.transcript(…, { keys })`)
        t.until("the view's keys", |s| s.contains("Esc list · Alt+←/Alt+→ agent · Ctrl+T close")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("Escape returns to the agents list", |s| s.contains("sessions (/resume)") && s.contains("explorer"))
            .await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return mare.ui.transcript_title()").await, None);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("the agent view reopens", |s| s.contains("mapping the crate") && s.contains("Esc list")).await;
        exec(&t.vt.host, r#"mare.keymap.set("transcript", "<Esc>", false); mare.keymap.set("transcript", "<C-b>", "agents.back")"#).await;
        t.until("a rebind follows", |s| s.contains("Ctrl+B list")).await;
        exec(&t.vt.host, r#"SAY("found the hint row")"#).await;
        t.until("followed live", |s| s.contains("found the hint row")).await;
        // Alt+→ steps to the next sub-agent of the list, Alt+← back
        exec(
            &t.vt.host,
            r#"local c = S:child({ run_id = "r1", seq = 2, label = "reviewer" })
               c.append({ type = "message", message = { role = "assistant", content = { { type = "text", text = "reviewing it" } } } })"#,
        )
        .await;
        t.key(KeyCode::Right, Modifiers::ALT);
        t.until("the next one", |s| s.contains("reviewing it") && !s.contains("mapping the crate")).await;
        t.key(KeyCode::Left, Modifiers::ALT);
        t.until("back to the first", |s| s.contains("mapping the crate")).await;
        t.ctrl('b');
        // the list is open again (its key hints), the view closed
        t.until("back on the list", |s| s.contains("sessions (/resume)") && !s.contains("Esc list")).await;
        assert_eq!(eval::<Option<String>>(&t.vt.host, "return mare.ui.transcript_title()").await, None);
        // and Esc on the list closes it
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the main screen", |s| !s.contains("sessions (/resume)")).await;
    })
    .await
}

/// ← on an empty input opens /agents (the agents plugin's default binding, `when =
/// "editor_empty"`); with text in the input it stays the cursor movement.
#[tokio::test]
async fn left_on_an_empty_input_opens_the_agents_list() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        child(&t).await;
        t.step().await;
        t.key(KeyCode::Left, Modifiers::NONE);
        t.until("the agents list", |s| s.contains("sessions (/resume)") && s.contains("explorer")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("the main screen", |s| !s.contains("sessions (/resume)")).await;
        t.vt.type_str("ab");
        t.key(KeyCode::Left, Modifiers::NONE);
        t.vt.type_str("X");
        assert_eq!(t.vt.editor_text(), "aXb", "with text: the cursor moved");
    })
    .await
}

/// The Peers tab lists the other mare sessions of the peer registry with what their plugins
/// published: the messages held there and the session open there.
#[tokio::test]
async fn the_peers_tab_shows_a_registered_session() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        let dir: String = eval(&t.vt.host, "return mare.peers.dir()").await;
        std::fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let entry = json!({
            "name": "slipway-9c0d", "pid": pid, "cwd": "/work/slipway", "socket": "", "mode": "tui",
            "started": 0, "status": { "state": "idle", "message": "" },
            "plugins": { "status": { "held": 2 }, "session": { "id": "0199a3c2-aaaa", "name": "port the sandbox" } }
        });
        std::fs::write(std::path::Path::new(&dir).join(format!("{pid}.json")), entry.to_string()).unwrap();
        t.submit("/agents").await;
        t.until("the peer", |s| s.contains("slipway-9c0d") && s.contains("2 held")).await;
        t.until("its session in the preview", |s| s.contains("port the sandbox")).await;
    })
    .await
}

/// Typing a search in a plugin transcript view (agents sub-view) and pressing Esc clears the
/// search without leaving the view (SPEC §6.8.1; Codex `transcript_view/input.rs:265-267`,
/// `pager_overlay/transcript_tests.rs:384`), and a subsequent Esc returns to the agents list.
#[tokio::test]
async fn esc_while_typing_search_in_agent_view_clears_search_without_closing_view() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        child(&t).await;
        t.submit("/agents").await;
        t.until("the list", |s| s.contains("Agents") && s.contains("explorer")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("its conversation", |s| s.contains("mapping the crate")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.vt.type_str("map");
        t.until("search prompt visible", |s| s.contains("/map")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("search prompt gone", |s| !s.contains("/map")).await;
        assert!(
            t.screen().contains("mapping the crate") && t.screen().contains("Esc list"),
            "Esc while typing search must clear search without leaving the view:\n{}",
            t.screen()
        );
        let title = eval::<Option<String>>(&t.vt.host, "return mare.ui.transcript_title()").await;
        assert!(title.as_deref().is_some_and(|s| s.starts_with("explorer")), "unexpected title: {title:?}");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("back on agents list", |s| s.contains("sessions (/resume)")).await;
    })
    .await
}
