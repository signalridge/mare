//! What the screen shows: scrollback, resize, markdown, colour and motion settings.

use super::*;

// Windows defaults to PARTIAL enforcement; retain its exact status bar and layout in snapshots.

#[tokio::test]
async fn an_overflowing_answer_commits_to_scrollback_once_and_keeps_the_input_box() {
    local(async {
        let body: String = (1..=40).map(|i| format!("line {i:02}\n\n")).collect();
        let mut t = Term::new(json!([{ "text": body }]), 50, 12).await;
        t.submit("long please").await;
        t.idle().await;
        let hist = t.history();
        for i in [1, 20, 40] {
            let needle = format!("line {i:02}");
            assert_eq!(hist.matches(&needle).count(), 1, "{needle} committed exactly once:\n{hist}");
        }
        // the earliest lines left the screen; the input box is still drawn at the bottom
        let screen = t.screen();
        assert!(!screen.contains("line 01"), "{screen}");
        assert!(screen.contains('╰'), "input box at the bottom:\n{screen}");
        #[cfg(windows)]
        insta::assert_snapshot!("overflow_screen_windows", t.snap().await);
        #[cfg(not(windows))]
        insta::assert_snapshot!("overflow_screen", t.snap().await);
    })
    .await
}

#[tokio::test]
async fn resizing_rewraps_history_and_a_resize_mid_stream_loses_nothing() {
    local(async {
        let para = "alpha bravo charlie delta echo foxtrot golf hotel india juliett kilo lima mike \
                    november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu";
        let slow = format!("{para} END-OF-STREAM");
        // Keep the same permissions-introduction card on all platforms. Windows otherwise adds
        // a one-time network caveat, changing the number of visible rows before this snapshot.
        let mut t = Term::build(
            json!([{ "text": para }, { "text": slow, "delay_ms": 5 }]),
            json!({}),
            json!({}),
            90,
            20,
            |env| {
                let state = env.home.path().join("state");
                std::fs::create_dir_all(&state).unwrap();
                std::fs::write(state.join("state.json"), r#"{"version":1,"sandbox_setup_hint_shown":true}"#).unwrap();
            },
        )
        .await;
        t.submit("first").await;
        t.idle().await;
        t.resize(40, 20).await;
        let screen = t.screen();
        assert!(screen.lines().all(|l| l.trim_end().chars().count() <= 40), "rewrapped to 40:\n{screen}");
        assert!(screen.contains("zulu"), "{screen}");
        // resize while the second answer streams: it ends once, complete
        t.submit("second").await;
        // the answer has started and not finished, read from the app rather than the screen: the
        // screen can't tell: the first answer may still be on it. The stream needs ~20 timed
        // chunks, far more than one frame: the resize lands mid-stream
        t.until_vt("streaming to start", |t| {
            let src = t.vt.live_source();
            t.vt.busy() && src.contains("alpha") && !src.contains("END-OF-STREAM")
        })
        .await;
        t.resize(70, 20).await;
        t.idle().await;
        let screen = t.snap().await;
        let hist = t.history();
        assert_eq!(hist.matches("END-OF-STREAM").count(), 1, "{hist}");
        let words = hist.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(words.matches(para).count(), 2, "both answers must survive the resize:\n{hist}");
        assert_eq!(hist.matches("❯ second").count(), 1, "the second prompt must survive the resize:\n{hist}");
        #[cfg(windows)]
        insta::assert_snapshot!("after_resize_mid_stream_windows", screen);
        #[cfg(not(windows))]
        insta::assert_snapshot!("after_resize_mid_stream", screen);
    })
    .await
}

/// A long notice can push rows into scrollback during resize; neither answer may be lost.
#[tokio::test]
async fn a_long_warning_during_midstream_resize_keeps_the_full_conversation() {
    local(async {
        let para = "alpha bravo charlie delta echo foxtrot golf hotel india juliett kilo lima mike \
                    november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu";
        let slow = format!("{para} END-OF-STREAM");
        let mut t = Term::new(json!([{ "text": para }, { "text": slow, "delay_ms": 5 }]), 90, 20).await;
        t.submit("first").await;
        t.idle().await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"mare.ui.notify("Permissions: READ (read anywhere; writing files or going online needs your approval) — /permission to change\nNetwork isn't sandboxed on this tier (PARTIAL): `mare sandbox setup`", "warning")"#,
        )
        .await;
        t.until("the warning card", |s| s.contains("PARTIAL")).await;
        t.resize(40, 20).await;
        t.submit("second").await;
        t.until_vt("streaming to start", |t| {
            let src = t.vt.live_source();
            t.vt.busy() && src.contains("alpha") && !src.contains("END-OF-STREAM")
        })
        .await;
        t.resize(70, 20).await;
        t.idle().await;
        let screen = t.snap().await;
        assert!(screen.contains("END-OF-STREAM") && screen.contains("Ask mare anything"), "{screen}");
        let hist = t.history();
        let words = hist.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(words.matches(para).count(), 2, "both answers survive:\n{hist}");
        assert_eq!(hist.matches("❯ second").count(), 1, "second prompt survives:\n{hist}");
        assert_eq!(hist.matches("END-OF-STREAM").count(), 1, "{hist}");
    })
    .await
}

#[tokio::test]
async fn wide_characters_and_emoji_take_two_columns() {
    local(async {
        // multi-byte characters stream across chunk boundaries (faux cuts ~8-byte chunks)
        let mut t = Term::new(json!([{ "text": "中文😀ok 中文😀ok" }]), 50, 24).await;
        t.submit("w").await;
        t.idle().await;
        t.until("the answer", |s| s.contains("中文")).await;
        let screen = t.parser.screen();
        let (rows, cols) = (screen.size().0.get(), screen.size().1.get());
        let mut found = false;
        for r in 0..rows {
            for c in 0..cols {
                if screen.cell(r, c).is_some_and(|x| x.contents() == "中") {
                    found = true;
                    let at = |dc: u16| screen.cell(r, c + dc).map(|x| x.contents().to_string()).unwrap_or_default();
                    assert!(screen.cell(r, c).unwrap().is_wide(), "中 is wide");
                    assert_eq!(at(2), "文", "文 starts two columns later");
                    assert_eq!(at(4), "😀", "the emoji starts after two wide characters");
                    assert_eq!(at(6), "o", "the emoji takes two columns");
                }
            }
        }
        assert!(found, "{}", t.screen());
    })
    .await
}

#[tokio::test]
async fn markdown_answers_render_with_the_styled_elements() {
    local(async {
        let md = "# Title\n\nSome `code` here.\n\n- one\n  - nested\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n> quoted";
        let mut t = Term::new(json!([{ "text": md }]), 60, 30).await;
        t.submit("md").await;
        t.idle().await;
        let screen = t.screen();
        assert!(screen.contains("Title") && !screen.contains("# Title"), "headings without #:\n{screen}");
        assert!(screen.contains("rust"), "code card language label:\n{screen}");
        assert!(screen.contains('▎'), "quote bar:\n{screen}");
        #[cfg(windows)]
        insta::assert_snapshot!("markdown_answer_windows", t.snap().await);
        #[cfg(not(windows))]
        insta::assert_snapshot!("markdown_answer", t.snap().await);
    })
    .await
}

/// A user message is a full-width bar in the selection color, with the ❯ prompt.
#[tokio::test]
async fn user_messages_are_a_full_width_bar() {
    local(async {
        // This test checks the colored presentation even when the invoking shell uses NO_COLOR.
        // Nextest runs each test in its own process, as required by this suite's environment setup.
        let no_color = std::env::var_os("NO_COLOR");
        unsafe { std::env::remove_var("NO_COLOR") };
        let mut t = Term::new(json!([{ "text": "ok" }]), 60, 16).await;
        if let Some(value) = no_color {
            unsafe { std::env::set_var("NO_COLOR", value) };
        }
        t.submit("hello bar").await;
        t.idle().await;
        let screen = t.parser.screen();
        let row = (0..16u16)
            .find(|&r| screen.contents_between(r, 0, r, 60).contains("❯ hello bar"))
            .expect("the user message row");
        let bg = |c: u16| screen.cell(row, c).map(|c| c.bgcolor()).unwrap_or_default();
        assert_ne!(bg(0), vt100::Color::Default, "the bar starts at the left edge");
        assert_eq!(bg(0), bg(4), "under the text too");
        assert_eq!(bg(0), bg(59), "and reaches the right edge");
    })
    .await
}

/// SPEC §6.5: NO_COLOR keeps every color out of the frames (bold and reverse stay).
#[tokio::test]
async fn no_color_writes_no_color_sequences() {
    local(async {
        unsafe { std::env::set_var("NO_COLOR", "1") };
        let mut t = Term::new(json!([{ "text": "plain **bold** `code`" }]), 60, 16).await;
        t.submit("hi").await;
        t.idle().await;
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        // the menu can take more than one frame to appear (Windows CI): wait for it, then move the
        // selection so the next frame redraws the selected row (waiting consumed earlier output)
        t.until("the key menu", |s| s.contains("─ Keys ─")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.vt.frame().await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        unsafe { std::env::remove_var("NO_COLOR") };
        for bad in ["[38;", "[48;", "[3m", "[2m"] {
            assert!(!out.contains(bad), "{bad:?} in a NO_COLOR frame: {out:?}");
        }
        assert!(out.contains("\x1b[7m"), "the selected row is reverse video");
    })
    .await
}

/// SPEC §6.5: `reduce_motion` draws a static marker instead of the spinner.
#[tokio::test]
async fn reduce_motion_holds_the_spinner_still() {
    local(async {
        let slow: String = "word ".repeat(60);
        let mut t =
            Term::with(json!([{ "text": slow, "delay_ms": 30 }]), json!({ "reduce_motion": true }), 80, 16).await;
        t.submit("go").await;
        t.until("the working line", |s| s.lines().any(|l| l.contains("▂▃▅▃") && l.contains("esc to interrupt"))).await;
        let spinning = |s: &str| s.chars().any(|c| mare_shared::style::SPINNER_FRAMES.iter().any(|g| g.starts_with(c)));
        assert!(!spinning(&t.screen()), "no braille spinner:\n{}", t.screen());
        t.idle().await;
    })
    .await
}

/// The working line is the ui plugin's (`mare.ui.Working`, drawn with ui.Frames): its glyph
/// frames come from the option's data, not from the core.
#[tokio::test]
async fn the_working_line_draws_glyph_frames_from_data() {
    local(async {
        let slow: String = "word ".repeat(60);
        let script = json!([{ "text": slow, "delay_ms": 30 }]);
        let look = json!({ "working_indicator": { "preset": "wave", "frames": { "frames": ["<>"], "ms": 100 } } });
        let mut t = Term::with(script, look, 80, 16).await;
        t.submit("go").await;
        t.until("the data-driven glyph", |s| s.lines().any(|l| l.starts_with("<> Responding…"))).await;
        t.idle().await;
    })
    .await
}

/// A notification card never covers the working line (it used to overlay the right of the live
/// area, cutting "… esc to interrupt)" off): the live area grows above the line instead. The card
/// is posted while the answer streams, taller than the rows above the working line (never the
/// startup card: on Windows the first-launch terminal hint makes that one a "Warning" card, and
/// it may expire before the turn starts), and the answer streams until Esc ends it.
#[tokio::test]
async fn a_notification_card_never_covers_the_working_line() {
    local(async {
        let slow: String = "word ".repeat(4000);
        let mut t = Term::with(json!([{ "text": slow, "delay_ms": 20 }]), json!({}), 80, 24).await;
        t.submit("go").await;
        t.until("the working line", |s| s.contains("Responding…")).await;
        t.vt.dismiss_notices();
        exec(&t.vt.host, "mare.ui.notify('CARD-MARK a tall notice\\ntwo\\nthree\\nfour', 'info')").await;
        t.until("the card above the working line", |s| s.contains("CARD-MARK") && s.contains("Responding…")).await;
        // every frame while the card shows: the working line is whole
        let end = Instant::now() + Duration::from_millis(400);
        while Instant::now() < end {
            let s = t.screen();
            if let Some(l) = s.lines().find(|l| l.contains("Responding…")) {
                assert!(l.contains("esc to interrupt)"), "the card covers the working line:\n{s}");
            }
            t.step().await;
        }
        assert!(t.screen().contains("CARD-MARK"), "the card still shows:\n{}", t.screen());
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the turn to end", |t| !t.vt.busy()).await;
    })
    .await
}

/// On a narrow terminal a card covers most of each row it is drawn on (the Windows first-run
/// card is widened to the full width): it never overlays the live stream. While the live area
/// fits on screen it sits in rows added above the answer; every word streamed so far stays on
/// screen in every frame.
#[tokio::test]
async fn a_card_on_a_narrow_terminal_never_covers_the_streaming_answer() {
    local(async {
        let words: String = (1..=60).map(|i| format!("w{i:02} ")).collect();
        let mut t = Term::with(json!([{ "text": words, "delay_ms": 30 }]), json!({}), 40, 24).await;
        t.submit("go").await;
        t.until_vt("a few streamed rows", |t| t.vt.live_source().contains("w20")).await;
        t.vt.dismiss_notices();
        exec(&t.vt.host, "mare.ui.notify('CARD-MARK narrow', 'info')").await;
        let mut card_seen = false;
        let end = Instant::now() + WAIT;
        while t.vt.busy() {
            t.step().await;
            let (screen, src) = (t.screen(), t.vt.live_source());
            card_seen |= screen.contains("CARD-MARK");
            // the last word may still be partial
            let streamed: Vec<&str> = src.split_whitespace().filter(|w| w.len() == 3 && w.starts_with('w')).collect();
            for w in streamed.iter().take(streamed.len().saturating_sub(1)) {
                assert!(screen.contains(w), "{w} is hidden (by the card?):\n{screen}");
            }
            assert!(Instant::now() < end, "turn never ended:\n{screen}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(card_seen, "the card shows above the answer while it fits:\n{}", t.screen());
    })
    .await
}

/// SPEC §6.5: TERM=dumb runs a plain line-by-line session — no escape sequences at all, the
/// answer printed as text.
#[tokio::test]
async fn the_dumb_terminal_session_is_plain_text() {
    local(async {
        let env = TestEnv::new().await;
        // the first-open extras offer would take the first input line (the plain frontend asks it too)
        let mut b = env
            .host()
            .builtins(&["copy"])
            .faux(json!([{ "text": "Hello **there**\n\n- one\n- two" }]))
            .config(json!({ "plugins": { "onboarding": { "extras": false } } }));
        b.opts.mode = Mode::Tui;
        let out = mare_cli::testkit::plain_session(b.opts, 60, "hi\n").await.unwrap();
        assert!(!out.contains('\x1b'), "no escape sequences: {out:?}");
        assert!(out.contains("Hello there") && out.contains("one") && out.contains("two"), "{out}");
    })
    .await
}

/// SPEC §6.4.1 "窗口缩放" (Codex): every resize clears the scrollback (CSI 3J) and replays the
/// whole conversation at the new width — one copy of it in the terminal, however often the
/// window changes (the old "visible" replay left a screenful behind per resize).
#[tokio::test]
async fn resizing_keeps_one_copy_of_the_conversation() {
    local(async {
        let para = "alpha bravo charlie delta echo foxtrot golf hotel india juliett kilo lima mike \
                    november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu";
        let mut t = Term::new(json!([{ "text": para }, { "text": "second answer" }]), 90, 12).await;
        t.submit("first").await;
        t.idle().await;
        t.submit("second").await;
        t.idle().await;
        for (w, h) in [(40, 12), (90, 12), (60, 10), (90, 12)] {
            t.resize(w, h).await;
            let hist = t.history();
            assert_eq!(hist.matches("zulu").count(), 1, "{w}x{h}:\n{hist}");
            assert_eq!(hist.matches("second answer").count(), 1, "{w}x{h}:\n{hist}");
        }
        t.vt.dismiss_notices();
        t.step().await;
        #[cfg(windows)]
        insta::assert_snapshot!("resize_full_replay_windows", trimmed(&t.history()));
        #[cfg(not(windows))]
        insta::assert_snapshot!("resize_full_replay", trimmed(&t.history()));
    })
    .await
}

/// A partial sandbox must remain visible even when read results are collapsed.
#[tokio::test]
async fn collapsed_read_group_displays_partial_deny_read() {
    local(async {
        let mut t = Term::new(json!([]), 100, 30).await;
        t.vt.host.emit_json("session/loaded", json!({ "messages": [
            {"role": "user", "content": [{"type": "text", "text": "go"}]},
            {"role": "assistant", "content": [{"type": "tool_call", "id": "p", "name": "read", "arguments": {"path": "a.txt"}}]},
            {"role": "tool_result", "tool_call_id": "p", "tool_name": "read", "content": [
                {"type": "text", "text": "visible\n[sandbox: PARTIAL; unavailable: fs_deny_read]"}], "is_error": false},
            {"role": "assistant", "content": [{"type": "text", "text": "done"}]}
        ]})).await;
        t.until("partial read group", |s| s.contains("PARTIAL: fs_deny_read")).await;
        assert!(t.history().contains("PARTIAL: fs_deny_read"));
    }).await
}

/// Consecutive reads, searches and listings are one group whose header counts them.
#[tokio::test]
async fn an_exploration_group_header_counts_what_was_read_and_searched() {
    local(async {
        let mut t = Term::new(json!([]), 80, 30).await;
        let call = |id: &str, cmd: &str| json!({ "type": "tool_call", "id": id, "name": "bash", "arguments": { "command": cmd } });
        let result = |id: &str| json!({ "role": "tool_result", "tool_call_id": id, "tool_name": "bash",
            "content": [{ "type": "text", "text": "ok" }], "is_error": false, "details": { "code": 0, "output": "ok" } });
        let cmds = ["cat a.txt", "cat b.txt", "cat a.txt", "rg foo src", "ls docs"];
        let calls: Vec<_> = cmds.iter().enumerate().map(|(i, c)| call(&format!("c{i}"), c)).collect();
        let mut msgs = vec![
            json!({ "role": "user", "content": [{ "type": "text", "text": "go" }] }),
            json!({ "role": "assistant", "content": calls }),
        ];
        msgs.extend((0..cmds.len()).map(|i| result(&format!("c{i}"))));
        msgs.push(json!({ "role": "assistant", "content": [{ "type": "text", "text": "all done" }] }));
        t.vt.host.emit_json("session/loaded", json!({ "messages": msgs })).await;
        t.until("the replay", |s| s.contains("all done")).await;
        let h = t.history();
        assert!(h.contains("Read 2 files, searched 1 pattern, listed 1 directory"), "the counts:\n{h}");
        assert!(!h.contains("Explored"), "no bare header:\n{h}");
    })
    .await
}

/// SPEC §3.6 part five (Claude Code's hook errors): a handler that fails during a turn is shown
/// under that turn's prompt as one short line, every turn, with no notice card and no traceback;
/// outside a turn it is the one-line notice.
#[tokio::test]
async fn a_failing_hook_is_shown_under_each_prompt() {
    local(async {
        let mut t = Term::new(json!([{ "text": "one" }, { "text": "two" }]), 90, 30).await;
        expose(&t.vt.host);
        exec(&t.vt.host, r#"C.cordis:on("turn/started", function() error("hook boom") end)"#).await;
        for prompt in ["first", "second"] {
            t.submit(prompt).await;
            t.idle().await;
        }
        t.until("two inline lines", |s| s.matches("hook `turn/started` failed: ").count() == 2).await;
        let screen = t.screen();
        assert!(screen.contains("⎿  plugin `") && screen.contains("hook boom"), "{screen}");
        assert!(!screen.contains("see /plugins") && !screen.contains("traceback"), "no card, no traceback:\n{screen}");
        exec(&t.vt.host, r#"C.cordis:on("probe/idle", function() error("idle boom") end)"#).await;
        t.vt.host.kernel.emit("probe/idle", mlua::MultiValue::new()).await;
        t.until("the notice outside a turn", |s| s.contains("idle boom") && s.contains("see /plugins")).await;
    })
    .await
}

/// LZ214: Without a custom `AssistantMessage.render`, both live streaming (`finish_text`) and
/// `session/loaded` replay must display the `Sources:` list when an assistant message has citations.
#[tokio::test]
async fn live_and_replayed_assistant_answers_display_sources_without_custom_renderer() {
    local(async {
        let mut t = Term::new(json!([]), 90, 30).await;
        let citations = json!([
            { "url": "https://example.com/docs", "title": "Example Docs" },
            { "url": "https://example.org/guide", "title": "Example Guide" }
        ]);

        // 1. Live streaming path: item/delta text chunks followed by assistant_message item/completed + turn/completed.
        t.vt.host.emit_json("turn/started", json!({ "turn_id": "t1", "trigger": "prompt" })).await;
        t.vt.host
            .emit_json(
                "item/started",
                json!({
                    "turn_id": "t1",
                    "item_id": "m1",
                    "item": { "id": "m1", "type": "assistant_message", "message": { "role": "assistant" } }
                }),
            )
            .await;
        t.vt.host
            .emit_json(
                "item/delta",
                json!({ "turn_id": "t1", "item_id": "m1", "kind": "text", "delta": "Answer ", "offset": 0 }),
            )
            .await;
        t.vt.host
            .emit_json(
                "item/delta",
                json!({ "turn_id": "t1", "item_id": "m1", "kind": "text", "delta": "with citation.", "offset": 7 }),
            )
            .await;
        t.vt.host
            .emit_json(
                "item/completed",
                json!({
                    "turn_id": "t1",
                    "item_id": "m1",
                    "status": "completed",
                    "item": {
                        "id": "m1",
                        "type": "assistant_message",
                        "message": {
                            "role": "assistant",
                            "content": [{
                                "type": "text",
                                "text": "Answer with citation.",
                                "citations": citations,
                            }]
                        }
                    }
                }),
            )
            .await;
        t.vt.host.emit_json("turn/completed", json!({ "turn_id": "t1", "status": "completed" })).await;

        t.until("live sources list", |s| {
            s.contains("Answer with citation.")
                && s.contains("Sources:")
                && s.contains("Example Docs")
                && s.contains("Example Guide")
        })
        .await;
        let live_hist = t.history();
        assert!(live_hist.contains("Sources:"), "live history missing Sources:\n{live_hist}");
        assert!(live_hist.contains("Example Docs"), "live history missing Example Docs:\n{live_hist}");
        assert!(live_hist.contains("Example Guide"), "live history missing Example Guide:\n{live_hist}");

        // 2. Replay path: session/loaded clears and replays the same assistant message.
        t.vt.host
            .emit_json(
                "session/loaded",
                json!({
                    "messages": [
                        { "role": "user", "content": [{ "type": "text", "text": "search" }] },
                        {
                            "role": "assistant",
                            "content": [{
                                "type": "text",
                                "text": "Answer with citation.",
                                "citations": citations,
                            }]
                        }
                    ]
                }),
            )
            .await;

        t.until("replayed sources list", |s| {
            s.contains("Resumed session")
                && s.contains("Answer with citation.")
                && s.contains("Sources:")
                && s.contains("Example Docs")
                && s.contains("Example Guide")
        })
        .await;
        let replay_hist = t.history();
        assert!(replay_hist.contains("Sources:"), "replay history missing Sources:\n{replay_hist}");
        assert!(replay_hist.contains("Example Docs"), "replay history missing Example Docs:\n{replay_hist}");
        assert!(replay_hist.contains("Example Guide"), "replay history missing Example Guide:\n{replay_hist}");
    })
    .await
}

/// M9-U2 (fable-v2 §1.7): color depth and icon set share one resolution path between Rust and Lua
/// (`option > env > probe > default`), and `terminal.{color,probe.{enabled,background}}` are valid options.
#[tokio::test]
async fn color_depth_and_icons_follow_single_resolution_path_between_rust_and_lua() {
    local(async {
        {
            let env = TestEnv::new().await;
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(
                env.config_dir().join("init.lua"),
                r#"mare.setup {
                    terminal = {
                        color = "16",
                        probe = { enabled = true, background = false },
                    },
                    icons = "ascii",
                }"#,
            )
            .unwrap();
            let mut hb = env.host();
            hb.opts.load_init = true;
            let h = hb.no_session().build().await;
            let warnings: Vec<String> = eval(&h, "return mare.config_warnings()").await;
            assert!(warnings.is_empty(), "terminal option schema should accept terminal.{{color,probe}}: {warnings:?}");
            h.shutdown().await;
        }

        let mut t = Term::with(
            json!([{ "text": "**bold** text" }]),
            json!({
                "terminal": { "color": "16", "probe": { "enabled": true, "background": false } },
                "icons": "ascii",
                "border": "single",
            }),
            60,
            16,
        )
        .await;
        t.submit("hi").await;
        t.idle().await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(!out.contains("\x1b[38;2;") && !out.contains("\x1b[38;5;"), "16-color mode must not emit 256/RGB SGR: {out:?}");

        let (depth, icon_set, detected_icons, caps_depth, caps_icons): (String, String, String, String, String) = eval(
            &t.vt.host,
            r#"local c = mare.ui.caps()
               return mare.ui.color_depth(), mare.ui.icon_set(), mare.ui.detect_icons(), tostring(c.color_depth), tostring(c.icons)"#,
        )
        .await;
        assert_eq!(depth, "16", "terminal.color = '16' must win over env");
        assert_eq!(caps_depth, depth, "Rust caps().color_depth and Lua ui.color_depth() must match");
        assert_eq!(icon_set, "ascii");
        assert_eq!(detected_icons, "ascii", "detect_icons() must honor explicit option > caps > default");
        assert_eq!(caps_icons, "ascii", "caps().icons must report resolved icon set");
    })
    .await
}

/// V5 (fable-v2 §2): degraded ASCII mode keeps ASCII glyphs in UI icons and notices without emoji/nerd chrome.
#[tokio::test]
async fn degraded_ascii_mode_uses_ascii_icons_without_emoji_or_nerd_chrome() {
    local(async {
        let mut t =
            Term::with(json!([{ "text": "ascii ok" }]), json!({ "icons": "ascii", "border": "single" }), 60, 16).await;
        let (icon_set, info_g, warn_g, caps_icons): (String, String, String, String) = eval(
            &t.vt.host,
            r#"return mare.ui.icon_set(), mare.ui.icon("info"), mare.ui.icon("warn"), tostring(mare.ui.caps().icons)"#,
        )
        .await;
        assert_eq!(icon_set, "ascii");
        assert_eq!(caps_icons, "ascii");
        assert_eq!((info_g.as_str(), warn_g.as_str()), ("i", "!"));
        t.vt.host.emit_json("app/ready", json!({})).await;
        let _: () = eval(&t.vt.host, r#"mare.ui.notify("ascii notice", "warn")"#).await;
        t.until("ascii notice card", |s| s.contains("ascii notice")).await;
        let scr = t.screen();
        assert!(!scr.contains('ℹ') && !scr.contains('⚠') && !scr.contains('✖'), "non-ASCII notice glyph found:\n{scr}");
    })
    .await
}

/// V5 (fable-v2 §2): narrow terminal width keeps the editor prompt/cursor and `keep` status segment usable.
#[tokio::test]
async fn degraded_narrow_width_preserves_editor_and_keep_status() {
    local(async {
        let mut t = Term::with(json!([{ "text": "narrow done" }]), json!({ "border": "single" }), 24, 10).await;
        t.until("permissions notice", |s| s.contains("Permissions:")).await;
        t.vt.dismiss_notices();
        t.step().await;
        t.key(KeyCode::Char('h'), Modifiers::NONE);
        t.key(KeyCode::Char('i'), Modifiers::NONE);
        t.step().await;
        let scr = t.screen();
        assert!(scr.contains("❯") && scr.contains("hi"), "editor content missing at narrow width:\n{scr}");
        assert!(
            scr.contains("AUTO") || scr.contains("READ") || scr.contains("FULL"),
            "keep status badge clipped at narrow width:\n{scr}"
        );
    })
    .await
}

/// M9-U9: default working line renders through Lua (`combined`, `swell`), `stopping` routes
/// through `mare.ui.Working:render(info)`, unknown preset/glyph emits `did you mean` warnings,
/// and `nil`/error falls back through U3 generic fallback with a single warning notice.
#[tokio::test]
async fn working_line_defaults_to_combined_swell_stopping_via_lua_and_fallback() {
    local(async {
        // 1. Default working line renders Lua `combined` + `swell` (not Rust braille) and `ui.working.*` works.
        let slow: String = "word ".repeat(80);
        {
            let mut t = Term::with(json!([{ "text": slow.clone(), "delay_ms": 30 }]), json!({}), 80, 16).await;
            t.submit("go").await;
            t.until("default swell glyph in working line", |s| {
                s.contains("Responding…")
                    && s.lines()
                        .any(|l| l.contains("Responding…") && l.chars().any(|c| matches!(c, '▁' | '▂' | '▃' | '▅')))
            })
            .await;
            let stop_rendered: String = eval(
                &t.vt.host,
                r#"
                local line = mare.ui.Working:render({
                    label = "Thinking",
                    stopping = true,
                    still = true,
                    color = "truecolor",
                })
                return mare.json.encode(line)
                "#,
            )
            .await;
            assert!(
                stop_rendered.contains("stopping…") && stop_rendered.contains("Ctrl+C again to force"),
                "Working:render must format info.stopping cleanly, got: {stop_rendered:?}"
            );
            t.idle().await;
            t.vt.shutdown().await;
        }

        // 2. Stopping state flows through `Working:render(info)` with `info.stopping = true` live.
        #[cfg(unix)]
        {
            let script = json!([
                { "tool_calls": [{ "name": "bash", "arguments": { "command": "trap '' INT TERM HUP; echo TRAP_READY; sleep 30", "description": "nap" } }] },
                { "text": "done" }
            ]);
            let cfg = json!({ "plugins": { "permissions": { "preset": "read-only" } } });
            let mut t = Term::with(script, cfg, 80, 20).await;
            let _: () = eval(
                &t.vt.host,
                r#"
                _G.SEEN_STOPPING = false
                local orig = mare.ui.Working.render
                mare.ui.Working.render = function(self, info)
                    if info and info.stopping then
                        _G.SEEN_STOPPING = true
                        return mare.ui.Line({ mare.ui.Span("CUSTOM-STOP " .. tostring(info.label)):hl("MareDim") })
                    end
                    return orig(self, info)
                end
                "#,
            )
            .await;
            t.submit("nap").await;
            t.until("traps installed", |s| s.contains("TRAP_READY")).await;
            t.key(KeyCode::Escape, Modifiers::NONE);
            t.until("custom stopping via Working:render", |s| s.contains("CUSTOM-STOP")).await;
            let seen_stopping: bool = eval(&t.vt.host, "return _G.SEEN_STOPPING == true").await;
            assert!(seen_stopping, "stopping indicator must route through mare.ui.Working:render with info.stopping=true");
            t.ctrl('c');
            t.idle().await;
            t.vt.shutdown().await;
        }

        // 2b. Throwing in Working:render triggers U3 generic text fallback and logs at most one notice.
        {
            let mut t_fb = Term::with(json!([{ "text": slow, "delay_ms": 30 }]), json!({}), 80, 16).await;
            let _: () = eval(&t_fb.vt.host, r#"mare.ui.Working.render = function() error("boom-working") end"#).await;
            t_fb.submit("go").await;
            t_fb.until("U3 fallback working line", |s| {
                s.contains("Responding…") && s.contains("mare.ui.Working:render failed:")
            })
            .await;
            let notice_count = t_fb.screen().matches("mare.ui.Working:render failed:").count();
            assert_eq!(notice_count, 1, "Working:render error notice must be deduplicated:\n{}", t_fb.screen());
            t_fb.key(KeyCode::Escape, Modifiers::NONE);
            t_fb.idle().await;
            t_fb.vt.shutdown().await;
        }

        // 3. Unknown preset/glyph produces config warning with `did you mean` suggestion.
        let env = TestEnv::new().await;
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            r#"mare.setup { ui = { working = { preset = "combin", glyph = "swel" } } }"#,
        )
        .unwrap();
        let mut hb = env.host();
        hb.opts.load_init = true;
        let h = hb.no_session().build().await;
        let warnings: Vec<String> = eval(&h, "return mare.config_warnings()").await;
        assert!(
            warnings.iter().any(|w| w.contains("did you mean") && w.contains("combined")),
            "expected did-you-mean preset warning, got: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("did you mean") && w.contains("swell")),
            "expected did-you-mean glyph warning, got: {warnings:?}"
        );
        h.shutdown().await;
    })
    .await
}
