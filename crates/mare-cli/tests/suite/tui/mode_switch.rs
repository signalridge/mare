//! Switching a running TUI between fullscreen and inline: `ui.set_fullscreen` and `/tui`.

use super::*;

/// Lua helpers: `rows(name, n)` pushes a finished block of `n` numbered rows, `set_mode(on)`
/// starts a switch whose answer lands in `ANSWER`.
const FIXTURE: &str = r#"
    function rows(name, n)
        local out = {}
        for i = 1, n do out[i] = mare.ui.Line(("%s-%03d"):format(name, i)) end
        LAST = mare.ui.push("info", { node = mare.ui.Lines(out) })
        mare.ui.finish(LAST)
    end
    function set_mode(on)
        ANSWER = nil
        mare.task.spawn(function() ANSWER = mare.ui.set_fullscreen(on) end)
    end
"#;

const SHELL_OUTPUT: &str = "output of an earlier shell command";

/// A TUI in either mode on a terminal that already shows a shell command's output.
async fn term(script: Value, config: Value, fullscreen: bool, w: u16, h: u16) -> Term {
    let mut b = json!({ "terminal": { "alternate_screen": if fullscreen { "always" } else { "never" } } });
    merge(&mut b, config);
    let mut t = Term::with(script, b, w, h).await;
    t.vt.wait_startup_settled().await;
    let mut parser = vt100::Parser::new(nz(h), nz(w), 2000);
    parser.process(format!("{SHELL_OUTPUT}\r\n$ mare\r\n").as_bytes());
    if fullscreen {
        parser.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h");
        t.parser = parser;
        // redraw the whole screen on the new terminal
        t.resize(w, h).await;
    } else {
        t.parser = parser;
        t.vt.reacquire_terminal();
        t.step().await;
    }
    exec(&t.vt.host, FIXTURE).await;
    t
}

fn merge(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k).or_insert(Value::Null), v);
            }
        }
        (a, b) => *a = b,
    }
}

/// Switch and draw until the plugin has its answer; the bytes written meanwhile and it.
async fn switch(t: &mut Term, on: bool) -> (String, Value) {
    exec(&t.vt.host, &format!("set_mode({on})")).await;
    let mut bytes = Vec::new();
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        t.vt.frame().await;
        let out = t.vt.output();
        t.parser.process(&out);
        bytes.extend(out);
        let answer: String = eval(&t.vt.host, "return mare.json.encode(ANSWER or false)").await;
        if answer != "false" {
            return (String::from_utf8_lossy(&bytes).into_owned(), serde_json::from_str(&answer).unwrap());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("ui.set_fullscreen never answered; screen:\n{}", t.screen());
}

/// The positions of `needles` in the terminal's history, each of which must be there once.
fn once_each(history: &str, needles: &[String]) -> Vec<usize> {
    needles
        .iter()
        .map(|n| {
            assert_eq!(history.matches(n.as_str()).count(), 1, "{n} must be there exactly once:\n{history}");
            history.find(n.as_str()).unwrap()
        })
        .collect()
}

fn numbered(name: &str, range: std::ops::RangeInclusive<usize>) -> Vec<String> {
    range.map(|i| format!("{name}-{i:03}")).collect()
}

/// Going inline writes a session several screens long below what the terminal showed before mare
/// started, in order, once, and clears nothing, whatever `terminal.reflow.mode` says. A plugin's
/// fence rendering, which follows `ui/caps-changed` and `ui/reflow`, must not turn that into a
/// clearing replay either. A block opened on its own in fullscreen is compact again, and a code
/// line that fullscreen wrapped is one line for the terminal.
#[tokio::test]
async fn going_inline_appends_the_session_and_clears_nothing_in_every_reflow_mode() {
    local(async {
        for mode in ["auto", "full", "preserve"] {
            let script = json!([{ "text": "ANSWER-START\n\n```boxed\nx\n```\n\nANSWER-END" }]);
            let config = json!({ "terminal": { "reflow": { "mode": mode } } });
            let mut t = term(script, config, true, 80, 20).await;
            expose(&t.vt.host);
            exec(
                &t.vt.host,
                r#"
                C.cordis:get("ui"):markdown_presenter("boxed", { render = function()
                    mare.task.sleep(20)
                    return mare.ui.Line("FENCE-DRAWN")
                end })
                CAPS = {}
                mare.on("ui/caps-changed", function(c) CAPS[#CAPS + 1] = c.alternate_screen end)
                rows("early", 60)
                mare.ui.print(mare.ui.Markdown("```\n" .. ("w"):rep(100) .. "\n```"))
                OPENED = mare.ui.push("tool", { node = mare.ui.Line("COMPACT-FORM"), expanded = mare.ui.Line("OPEN-FORM") })
                mare.ui.finish(OPENED)
                "#,
            )
            .await;
            t.submit("draw it").await;
            t.idle().await;
            t.until("the drawn fence", |s| s.contains("FENCE-DRAWN") && s.contains("ANSWER-END")).await;
            exec(&t.vt.host, r#"mare.ui.set_expanded(OPENED, true) rows("late", 3)"#).await;
            t.until("the opened block", |s| s.contains("OPEN-FORM") && s.contains("late-003")).await;

            let (mut bytes, answer) = switch(&mut t, false).await;
            assert_eq!(answer, json!({ "status": "switched", "fullscreen": false }));
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                t.vt.frame().await;
                let out = t.vt.output();
                t.parser.process(&out);
                bytes += &String::from_utf8_lossy(&out);
            }
            assert!(!t.vt.flush_reflow_and_has_inline_replay(), "{mode}: the switch must schedule no replay");
            assert!(!bytes.contains("\x1b[3J") && !bytes.contains("\x1b[H\x1b[J"), "{mode}: cleared: {bytes:?}");
            assert!(bytes.contains(&"w".repeat(100)), "{mode}: the code line is cut in two: {bytes:?}");
            assert!(!t.parser.screen().alternate_screen(), "{mode}: still on the alternate screen");
            assert_eq!(t.parser.screen().mouse_protocol_mode(), vt100::MouseProtocolMode::None, "{mode}");

            let history = t.history();
            let mut want = vec![SHELL_OUTPUT.to_string()];
            want.extend(numbered("early", 1..=60));
            want.extend(["COMPACT-FORM", "ANSWER-START", "FENCE-DRAWN", "ANSWER-END"].map(String::from));
            want.extend(numbered("late", 1..=3));
            assert!(once_each(&history, &want).is_sorted(), "{mode}: out of order:\n{history}");
            assert!(!history.contains("OPEN-FORM"), "{mode}: the block is still open:\n{history}");
            assert_eq!(eval::<Vec<bool>>(&t.vt.host, "return CAPS").await, [false], "{mode}");
        }
    })
    .await;
}

/// `terminal.reflow.max_rows` bounds what a switch writes, also within one long block. A rebuild
/// scheduled just before, for a block that changed in fullscreen, does not clear the main screen.
#[tokio::test]
async fn going_inline_writes_at_most_max_rows() {
    local(async {
        let config = json!({ "terminal": { "reflow": { "max_rows": 30 } } });
        let mut t = term(json!([]), config, true, 80, 20).await;
        exec(&t.vt.host, r#"rows("long", 100) rows("last", 10)"#).await;
        t.until("the last rows", |s| s.contains("last-010")).await;
        exec(&t.vt.host, r#"mare.ui.update(LAST, { node = mare.ui.Line("last-changed") })"#).await;
        switch(&mut t, false).await;
        assert!(!t.vt.flush_reflow_and_has_inline_replay(), "a rebuild is still due");
        let history = t.history();
        // 30 rows: the changed block, a blank row and the end of the long block
        let mut want = numbered("long", 73..=100);
        want.push("last-changed".into());
        once_each(&history, &want);
        assert!(history.contains(SHELL_OUTPUT) && !history.contains("long-070"), "{history}");
    })
    .await;
}

/// True when the screen shows any `para-NNN` with `NNN >= min` (16 rows hold only ~5-6 paragraphs,
/// so waiting for one exact paragraph fails whenever coalesced appends scroll past it).
fn has_para_at_least(screen: &str, min: usize) -> bool {
    let mut rest = screen;
    while let Some(idx) = rest.find("para-") {
        let after = &rest[idx + 5..];
        if after.len() >= 3 && after[..3].bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = after[..3].parse::<usize>()
                && n >= min
            {
                return true;
            }
            rest = &after[3..];
        } else {
            rest = after;
        }
    }
    false
}

/// An answer that streams across switches ends up in the scrollback whole and once: part of it
/// written before going fullscreen, part after coming back, the end while fullscreen again.
#[tokio::test]
async fn a_streaming_answer_survives_round_trips_exactly_once() {
    local(async {
        let paragraphs = numbered("para", 1..=60);
        let script = json!([{ "text": paragraphs.join("\n\n"), "delay_ms": 1 }]);
        let mut t = term(script, json!({}), false, 80, 16).await;
        exec(
            &t.vt.host,
            r#"
            local orig_append = mare.ui.append
            local accum = ""
            local g1_tx, g1_rx = mare.task.channel()
            local g2_tx, g2_rx = mare.task.channel()
            local g3_tx, g3_rx = mare.task.channel()
            STREAM_GATES = { g1_tx, g2_tx, g3_tx }
            local held = { false, false, false }
            mare.ui.append = function(id, text)
                orig_append(id, text)
                accum = accum .. tostring(text or "")
                if not held[1] and accum:find("para-017", 1, true) then
                    held[1] = true
                    mare.task.timeout(60000, function() return g1_rx:recv() end)
                elseif not held[2] and accum:find("para-028", 1, true) then
                    held[2] = true
                    mare.task.timeout(60000, function() return g2_rx:recv() end)
                elseif not held[3] and accum:find("para-042", 1, true) then
                    held[3] = true
                    mare.task.timeout(60000, function() return g3_rx:recv() end)
                    mare.ui.append = orig_append
                end
            end
            "#,
        )
        .await;
        t.submit("write a lot").await;
        // Held at para-017: para-001 is in scrollback, para >= 15 is visible, stream active.
        t.until("a part in the scrollback", |s| has_para_at_least(s, 15)).await;
        assert!(t.history().contains("para-001") && !t.screen().contains("para-001"), "{}", t.history());
        assert!(t.vt.busy(), "must switch to fullscreen while answer is still streaming");

        let (_, answer) = switch(&mut t, true).await;
        assert_eq!(answer, json!({ "status": "switched", "fullscreen": true }));
        assert!(t.parser.screen().alternate_screen(), "not on the alternate screen");
        assert_eq!(t.parser.screen().mouse_protocol_mode(), vt100::MouseProtocolMode::ButtonMotion);
        // Release gate 1: streams to para-028 and holds again.
        exec(&t.vt.host, "STREAM_GATES[1]:send(true)").await;
        t.until("the view follows the stream", |s| has_para_at_least(s, 25)).await;
        t.key(KeyCode::Home, Modifiers::CONTROL);
        t.until("the whole answer is there", |s| s.contains("para-001")).await;
        assert!(t.vt.busy(), "must switch back inline while answer is still streaming");

        switch(&mut t, false).await;
        // Release gate 2: streams to para-042 and holds so para >= 40 is on screen.
        exec(&t.vt.host, "STREAM_GATES[2]:send(true)").await;
        t.until("the stream goes on inline", |s| has_para_at_least(s, 40)).await;
        assert!(t.vt.busy(), "must switch to fullscreen a second time while answer is still streaming");
        switch(&mut t, true).await;
        // Release gate 3: finishes streaming to para-060.
        exec(&t.vt.host, "STREAM_GATES[3]:send(true)").await;
        t.idle().await;
        t.until("the end in fullscreen", |s| s.contains("para-060")).await;
        switch(&mut t, false).await;
        let history = t.history();
        assert!(once_each(&history, &paragraphs).is_sorted(), "{history}");
        assert!(history.contains(SHELL_OUTPUT), "{history}");
    })
    .await;
}

/// The rows an answer already has in the scrollback are counted anew when the terminal got wider
/// in fullscreen, so no text is skipped on the way back.
#[tokio::test]
async fn a_resize_in_fullscreen_loses_no_streamed_text() {
    local(async {
        let paragraphs: Vec<String> =
            (1..=40).map(|i| format!("start-{i:03} {} end-{i:03}", "word ".repeat(9))).collect();
        let script = json!([{ "text": paragraphs.join("\n\n"), "delay_ms": 10 }]);
        let mut t = term(script, json!({}), false, 40, 16).await;
        t.submit("write a lot").await;
        t.until("a part in the scrollback", |s| s.contains("end-010")).await;
        switch(&mut t, true).await;
        t.resize(100, 16).await;
        t.idle().await;
        switch(&mut t, false).await;
        let history = t.history();
        for i in 1..=40 {
            assert!(history.contains(&format!("end-{i:03}")), "end-{i:03} is lost:\n{history}");
        }
    })
    .await;
}

/// Rows a `ui/commit-before` listener still holds when the switch comes, and output captured
/// from outside in either mode, reach the scrollback once and in order.
#[tokio::test]
async fn held_rows_and_captured_output_are_written_after_the_round_trip() {
    local(async {
        let mut t = term(json!([]), json!({}), false, 80, 20).await;
        exec(
            &t.vt.host,
            r#"
            HOLD = true
            mare.on("ui/commit-before", function(ev)
                while HOLD do mare.task.sleep(5) end
                return ev
            end)
            rows("held", 3)
            "#,
        )
        .await;
        t.vt.capture_external_output(&["CAPTURED-INLINE"]);
        t.until("the held rows", |s| s.contains("held-003") && s.contains("CAPTURED-INLINE")).await;

        switch(&mut t, true).await;
        t.until("they are in the transcript", |s| s.contains("held-003") && s.contains("CAPTURED-INLINE")).await;
        t.vt.capture_external_output(&["CAPTURED-FULLSCREEN"]);
        t.until("the captured line", |s| s.contains("CAPTURED-FULLSCREEN")).await;
        exec(&t.vt.host, r#"HOLD = false rows("after", 2)"#).await;
        t.until("the next block", |s| s.contains("after-002")).await;

        switch(&mut t, false).await;
        t.until_vt("everything written", |t| t.vt.live_blocks() == 0).await;
        t.step().await;
        t.step().await;
        let mut want = vec!["CAPTURED-INLINE".to_string()];
        want.extend(numbered("held", 1..=3));
        want.push("CAPTURED-FULLSCREEN".into());
        want.extend(numbered("after", 1..=2));
        let history = t.history();
        assert!(once_each(&history, &want).is_sorted(), "{history}");
    })
    .await;
}

/// An approval stays open across a switch, and takes a decision only once the new screen has
/// shown it.
#[tokio::test]
async fn an_approval_is_answered_only_after_the_new_screen_shows_it() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "new\n" } }] },
            { "text": "wrote a" }
        ]);
        let config = json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = term(script, config, true, 80, 30).await;
        t.submit("write a").await;
        t.until("the approval", |s| s.contains("1 of 5")).await;

        exec(&t.vt.host, "set_mode(false)").await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            t.vt.drain_cmds();
        }
        assert!(!t.vt.is_fullscreen(), "the switch ran without a frame");
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        assert!(t.vt.has_modal(), "a key before the first frame decides nothing");
        t.step().await;
        assert!(t.screen().contains("1 of 5"), "the approval is on the main screen:\n{}", t.screen());
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.idle().await;
        assert!(t._env.cwd.join("a.txt").exists(), "y answers it now");
    })
    .await;
}

/// The transcript overlay owns the alternate screen: a switch under it is refused.
#[tokio::test]
async fn a_switch_under_the_transcript_overlay_is_refused() {
    local(async {
        let mut t = term(json!([]), json!({}), true, 80, 20).await;
        t.ctrl('t');
        t.until("the overlay", |s| s.contains("Transcript")).await;
        let (_, answer) = switch(&mut t, false).await;
        assert_eq!(answer, json!({ "status": "blocked", "fullscreen": true, "reason": "transcript-open" }));
        assert!(t.vt.transcript_open() && t.parser.screen().alternate_screen(), "{}", t.screen());
        t.ctrl('t');
        t.step().await;
        assert!(t.vt.is_fullscreen() && t.parser.screen().alternate_screen(), "{}", t.screen());
    })
    .await;
}

/// `/tui` switches right away and says what it did; without an argument it goes to the other
/// mode. Ported from Kimi apps/kimi-code/test/tui/controllers/tui-mode-prompt.test.ts:272
/// "switches to fullscreen right away"; the choice is not saved here.
#[tokio::test]
async fn the_tui_command_switches_right_away() {
    local(async {
        let mut t = term(json!([]), json!({}), false, 100, 20).await;
        t.submit("/tui fullscreen").await;
        t.until("the notice in fullscreen", |s| s.contains("Fullscreen mode for this session")).await;
        assert!(t.parser.screen().alternate_screen(), "{}", t.screen());
        t.vt.dismiss_notices();
        t.submit("/tui").await;
        t.until("the notice inline", |s| s.contains("Inline mode for this session")).await;
        assert!(!t.parser.screen().alternate_screen(), "{}", t.screen());
        t.submit("/tui inline").await;
        t.until("nothing to do", |s| s.contains("Already in inline mode")).await;
        t.submit("/tui sideways").await;
        t.until("the usage", |s| s.contains("usage: /tui")).await;
        assert!(!t.vt.is_fullscreen());
    })
    .await;
}

/// Run the event loop, which draws a picture once it is prepared, until `bytes` places one.
async fn draw_until_placed(t: &mut Term, mut bytes: String) -> String {
    let end = Instant::now() + WAIT;
    while !bytes.contains("\x1b_Ga=T") {
        assert!(Instant::now() < end, "the image never came; screen:\n{}", t.screen());
        t.vt.run_production_loop_for(Duration::from_millis(20)).await;
        let out = t.vt.output();
        t.parser.process(&out);
        bytes += &String::from_utf8_lossy(&out);
    }
    bytes
}

/// A Kitty image shown in fullscreen is deleted before the alternate screen goes, and drawn again
/// where the inline transcript has it.
#[tokio::test]
async fn an_image_shown_in_fullscreen_leaves_no_ghost() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("p.png");
        image::RgbaImage::from_pixel(64, 64, image::Rgba([40, 120, 220, 255])).save(&pic).unwrap();
        let config = json!({ "terminal_caps": [{ "caps": { "images": "kitty", "cell_px": [8, 16] } }] });
        let mut t = term(json!([]), config, true, 80, 20).await;
        let _ = t.vt.output();
        global(&t.vt.host, "PIC", pic.display().to_string());
        exec(&t.vt.host, r#"mare.ui.finish(mare.ui.push("info", { node = mare.ui.image({ path = PIC }) }))"#).await;
        t.vt.reset_loop_state();
        let shown = draw_until_placed(&mut t, String::new()).await;
        assert!(!shown.contains("\x1b[?1049l"));
        let (bytes, _) = switch(&mut t, false).await;
        let (alternate, main) = bytes.split_once("\x1b[?1049l").expect("left the alternate screen");
        assert!(alternate.contains("a=d,d=i"), "the image stays on the alternate screen: {alternate:?}");
        draw_until_placed(&mut t, main.to_string()).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await;
}

/// Without a TUI the call returns instead of waiting for an answer nobody gives.
#[tokio::test]
async fn set_fullscreen_without_a_tui_is_blocked() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        let answer: String = eval(&h, "return mare.json.encode(mare.ui.set_fullscreen(true))").await;
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer, json!({ "status": "blocked", "fullscreen": false, "reason": "no-tui" }));
    })
    .await;
}
