//! layout tests: region table, `ui.layout` config, slot/align validation,
//! height-insufficient clipping order, and modal/overlay z-order & internal scrolling.

use super::*;

#[tokio::test]
async fn layout_config_reorders_hides_and_caps_regions() {
    local(async {
        let mut t = Term::new(json!([]), 80, 20).await;
        exec(
            &t.vt.host,
            r#"
            mare.o.ui = {
                layout = {
                    order = {
                        "status",
                        "live",
                        "above-editor",
                        "below-editor",
                        "editor",
                    },
                    regions = {
                        ["above-editor"] = { hidden = true },
                        ["below-editor"] = { max_height = 2 },
                    },
                },
            }
            mare.ui.set_widget("w_above", "above-editor", mare.ui.Line("HIDDEN_ABOVE_WIDGET"))
            mare.ui.set_widget("w_below", "below-editor", mare.ui.Lines({
                mare.ui.Line("BELOW_ROW_1"),
                mare.ui.Line("BELOW_ROW_2"),
                mare.ui.Line("BELOW_ROW_3"),
                mare.ui.Line("BELOW_ROW_4"),
            }))
            mare.ui.set_status("st_mark", "left", mare.ui.Line("TOP_STATUS_MARK"), 0, true)
            "#,
        )
        .await;
        t.until("reordered and capped layout", |s| {
            s.contains("TOP_STATUS_MARK") && s.contains("BELOW_ROW_1") && s.contains("BELOW_ROW_2")
        })
        .await;
        let screen = t.screen();
        assert!(!screen.contains("HIDDEN_ABOVE_WIDGET"), "hidden slot must not render:\n{screen}");
        assert!(!screen.contains("BELOW_ROW_3"), "max_height=2 must cap below-editor:\n{screen}");
        let status_row = screen.lines().position(|l| l.contains("TOP_STATUS_MARK")).unwrap();
        let below_row = screen.lines().position(|l| l.contains("BELOW_ROW_1")).unwrap();
        let editor_row = screen.lines().position(|l| l.contains("Ask mare")).unwrap();
        assert!(status_row < below_row, "status should be above below-editor:\n{screen}");
        assert!(below_row < editor_row, "below-editor should be above editor:\n{screen}");
    })
    .await;
}

#[tokio::test]
async fn layout_invalid_config_errors_and_keeps_previous_layout() {
    local(async {
        let mut t = Term::new(json!([]), 80, 20).await;
        // Establish a valid custom layout via `set_layout` (persists to `mare.o.ui`).
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_layout({ "status", "live", "editor" })
            mare.ui.set_status("st_keep", "left", mare.ui.Line("CUSTOM_TOP_STATUS"), 0, true)
            "#,
        )
        .await;
        t.until("custom top status", |s| s.contains("CUSTOM_TOP_STATUS")).await;

        let errs: Vec<String> = eval(
            &t.vt.host,
            r#"
            local out = {}
            local cases = {
                { "live", "status" },                       -- missing editor
                { "live", "editor" },                       -- missing status
                { "live", "editor", "editor", "status" },   -- duplicate editor
                { "live", "editer", "status" },             -- unknown region (typo)
                { "live", "modal", "editor", "status" },    -- overlay not allowed in config
            }
            for _, c in ipairs(cases) do
                local ok, err = pcall(mare.ui.set_layout, c)
                out[#out + 1] = ok and "OK" or tostring(err)
            end
            -- Pre-commit rejection via `mare.o.ui` & `mare.o.ui.layout`
            local ok_false, e_false = pcall(function() mare.o.ui = { layout = false } end)
            out[#out + 1] = ok_false and "OK" or tostring(e_false)
            local ok_miss, e_miss = pcall(function() mare.o.ui.layout = { "live", "status" } end)
            out[#out + 1] = ok_miss and "OK" or tostring(e_miss)
            local ok_cmp, e_cmp = pcall(function()
                mare.o.ui = { layout = { regions = { completion = { max_height = 2 } } } }
            end)
            out[#out + 1] = ok_cmp and "OK" or tostring(e_cmp)
            -- Nested mutations on already-set tables/arrays must also go through pre-commit validation
            mare.o.ui = {
                layout = {
                    order = { "status", "live", "editor" },
                    regions = { editor = { max_height = 5 } },
                },
            }
            local ok_nested_reg, e_nested_reg = pcall(function()
                mare.o.ui.layout.regions.editor.max_height = 0
            end)
            out[#out + 1] = ok_nested_reg and "OK" or tostring(e_nested_reg)
            local ok_nested_ord, e_nested_ord = pcall(function()
                mare.o.ui.layout.order[2] = "broken"
            end)
            out[#out + 1] = ok_nested_ord and "OK" or tostring(e_nested_ord)
            -- Changing another shell option must not overwrite `set_layout`'s persisted `mare.o.ui`
            mare.o.border = "single"
            return out
            "#,
        )
        .await;
        for (i, e) in errs.iter().enumerate() {
            assert_ne!(e, "OK", "case {i} should have failed validation");
        }
        assert!(errs[3].contains("editor"), "typo 'editer' should suggest 'editor': {}", errs[3]);

        // Verify `mare.o.ui.layout.order` and `regions.editor.max_height` still hold the previous valid values.
        let (order, ed_max): (Vec<String>, i64) = eval(
            &t.vt.host,
            "local out = {}; for i = 1, #mare.o.ui.layout.order do out[i] = mare.o.ui.layout.order[i] end; return out, mare.o.ui.layout.regions.editor.max_height",
        )
        .await;
        assert_eq!(order, vec!["status", "live", "editor"]);
        assert_eq!(ed_max, 5);

        // Previous valid layout (status at top) must still be intact on screen (even after `border = "single"`).
        t.step().await;
        let screen = t.screen();
        let status_row = screen.lines().position(|l| l.contains("CUSTOM_TOP_STATUS")).unwrap();
        let editor_row = screen.lines().position(|l| l.contains("Ask mare")).unwrap();
        assert!(status_row < editor_row, "previous layout must be preserved:\n{screen}");
    })
    .await;
}

#[tokio::test]
async fn slot_and_align_reject_unknown_names_with_closest_match() {
    local(async {
        let t = Term::new(json!([]), 80, 20).await;
        let errs: Vec<String> = eval(
            &t.vt.host,
            r#"
            local out = {}
            local ok1, e1 = pcall(mare.ui.set_widget, "w1", "above_editor", mare.ui.Line("x"))
            out[1] = ok1 and "OK" or tostring(e1)
            local ok2, e2 = pcall(mare.ui.set_status, "s1", "rihgt", mare.ui.Line("x"))
            out[2] = ok2 and "OK" or tostring(e2)
            local ok3, e3 = pcall(function()
                local ui = mare.services and mare.services.ui
                if ui and ui.status then
                    ui:status({ id = "s2" }, "s2", { align = "center", render = function() return mare.ui.Line("x") end })
                else
                    mare.ui.set_status("s2", "center", mare.ui.Line("x"))
                end
            end)
            out[3] = ok3 and "OK" or tostring(e3)
            return out
            "#,
        )
        .await;
        assert!(errs[0].contains("above-editor"), "should suggest above-editor: {}", errs[0]);
        assert!(errs[1].contains("right"), "should suggest right: {}", errs[1]);
        assert_ne!(errs[2], "OK", "unknown align 'center' should error: {}", errs[2]);
    })
    .await;
}

#[tokio::test]
async fn height_clipping_order_and_modal_visibility() {
    local(async {
        // Small terminal: 80x9 -> max_h = 8.
        let mut t = Term::new(json!([{ "text": "line1\n\nline2\n\nline3\n\nline4", "delay_ms": 20 }]), 80, 9).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_widget("w1", "above-editor", mare.ui.Lines({
                mare.ui.Line("SLOT_LINE_1"),
                mare.ui.Line("SLOT_LINE_2"),
                mare.ui.Line("SLOT_LINE_3"),
                mare.ui.Line("SLOT_LINE_4"),
            }))
            mare.ui.working("Thinking", "work", {})
            mare.ui.set_status("left", "left", mare.ui.Line("KEEP_SEG"), 0, true)
            mare.ui.set_status("extra", "left", mare.ui.Line("DROP_SEG"), 1, false)
            "#,
        )
        .await;
        t.until("slot and working rendered", |s| s.contains("SLOT_LINE_4") && s.contains("KEEP_SEG")).await;
        let screen = t.screen();
        // Editor (3 lines) + status (1 line) + working (1 line) = 5 lines, leaving 3 lines for slot.
        // SLOT_LINE_1 must be clipped from the slot while working and status remain!
        assert!(!screen.contains("SLOT_LINE_1"), "SLOT_LINE_1 must be clipped when height is tight:\n{screen}");
        assert!(screen.contains("Thinking"), "working should survive when slot shrinks:\n{screen}");
        assert!(screen.contains("KEEP_SEG"), "status should survive:\n{screen}");

        // Now open key menu modal (`?`) on this short terminal: modal must scroll internally,
        // keep both top (`─ Keys ─`) and bottom (` of `) borders visible, and advance selection on Down.
        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("key menu modal", |s| s.contains("─ Keys ─") && s.contains(" of ")).await;
        let before = t.screen();
        assert!(before.contains("1 of "), "expected footer '1 of ...':\n{before}");
        t.key(KeyCode::Down, Modifiers::NONE);
        t.until("key menu scrolled/moved", |s| s.contains("2 of ")).await;
        let after = t.screen();
        assert!(
            after.contains("─ Keys ─") && after.contains("╰") && after.contains("2 of "),
            "modal borders and scrolled footer must remain visible:\n{after}"
        );
    })
    .await;
}

#[tokio::test]
async fn omitted_live_region_still_renders_streaming_output() {
    local(async {
        let mut t = Term::new(json!([{ "text": "STREAMED_LIVE_OUTPUT" }]), 80, 16).await;
        exec(
            &t.vt.host,
            r#"
            mare.o.ui = { layout = { order = { "status", "editor" } } }
            "#,
        )
        .await;
        t.submit("hello").await;
        t.until("streamed output visible despite live omitted from order", |s| s.contains("STREAMED_LIVE_OUTPUT"))
            .await;
    })
    .await;
}

#[tokio::test]
async fn editor_max_height_bounds_entire_region_including_borders() {
    local(async {
        let mut t = Term::new(json!([]), 80, 16).await;
        exec(
            &t.vt.host,
            r#"
            mare.o.ui = { layout = { regions = { editor = { max_height = 4 } } } }
            mare.ui.set_editor("L1\nL2\nL3\nL4\nL5")
            "#,
        )
        .await;
        t.until("editor rendered with L5", |s| s.contains("L5")).await;
        let screen = t.screen();
        let top = screen.lines().position(|l| l.starts_with('╭')).unwrap();
        let bot = screen.lines().position(|l| l.starts_with('╰')).unwrap();
        assert!(bot - top < 4, "editor region including borders must be <= 4 rows:\n{screen}");

        // Graceful degradation when max_height < 3 (e.g. 1 row).
        exec(
            &t.vt.host,
            r#"
            mare.o.ui = { layout = { regions = { editor = { max_height = 1 } } } }
            "#,
        )
        .await;
        t.until("editor degraded to 1 row without borders", |s| !s.contains('╭') && s.contains("L5")).await;
    })
    .await;
}

#[tokio::test]
async fn oversized_modals_stay_within_terminal_height() {
    local(async {
        // Short narrow terminal: 76x9 -> max_h = 8, wide = false (< 84).
        let mut t = Term::new(json!([]), 76, 9).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                mare.ui.select({
                    title = "Pick",
                    items = {
                        { label = "Alpha", preview = mare.ui.Lines({
                            mare.ui.Line("PV_1"), mare.ui.Line("PV_2"), mare.ui.Line("PV_3"),
                            mare.ui.Line("PV_4"), mare.ui.Line("PV_5"), mare.ui.Line("PV_6"),
                        }) },
                        { label = "Beta" },
                        { label = "Gamma" },
                    },
                })
                mare.ui.confirm(("Very long confirmation message "):rep(12))
                mare.ui.input({ title = "Notes", default = "R1\nR2\nR3\nR4\nR5\nR6\nR7\nR8" })
            end)
            "#,
        )
        .await;
        t.until("narrow select with preview fits in 8 rows", |s| s.contains("─ Pick ─") && s.contains("1 of 3")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);

        // Long confirm title on 76x9 must keep [Y]es [N]o buttons visible.
        t.until("confirm buttons visible", |s| s.contains("─ Confirm ─") && s.contains("[Y]es") && s.contains("[N]o"))
            .await;
        t.key(KeyCode::Escape, Modifiers::NONE);

        // Multiline input modal on 76x9 must keep both inner & outer borders and cursor line visible.
        t.until("multiline input modal fits with borders", |s| {
            s.contains("─ Notes ─") && s.contains("R8") && s.matches('╭').count() >= 2 && s.matches('╰').count() >= 2
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn oversized_modals_scroll_internally_to_tail() {
    local(async {
        // Short narrow terminal: 76x9 -> max_h = 8, wide = false (< 84).
        let mut t = Term::new(json!([]), 76, 9).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                mare.ui.select({
                    title = "NotesPick",
                    body = {
                        "BODY_LINE_01", "BODY_LINE_02", "BODY_LINE_03", "BODY_LINE_04",
                        "BODY_LINE_05", "BODY_LINE_06", "BODY_LINE_07", "BODY_TAIL_MARKER",
                    },
                    items = { { label = "Item1" }, { label = "Item2" } },
                })
                mare.ui.select({
                    title = "PreviewPick",
                    items = {
                        { label = "Alpha", preview = mare.ui.Lines({
                            mare.ui.Line("PV_1"), mare.ui.Line("PV_2"), mare.ui.Line("PV_3"),
                            mare.ui.Line("PV_4"), mare.ui.Line("PV_5"), mare.ui.Line("PV_TAIL_MARKER"),
                        }) },
                        { label = "Beta" },
                    },
                })
                mare.ui.confirm(("Very long confirmation message "):rep(12) .. "CONFIRM_TAIL_MARKER")
            end)
            "#,
        )
        .await;

        t.until("select with body opened", |s| s.contains("─ NotesPick ─") && s.contains("BODY_LINE_01")).await;
        let body_init = t.screen();
        assert!(!body_init.contains("BODY_TAIL_MARKER"), "body tail should initially be off-screen:\n{body_init}");
        t.key(KeyCode::PageDown, Modifiers::CONTROL);
        t.until("select body scrolled to tail", |s| s.contains("BODY_TAIL_MARKER")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);

        t.until("select with preview opened", |s| s.contains("─ PreviewPick ─") && s.contains("PV_1")).await;
        let pv_init = t.screen();
        assert!(!pv_init.contains("PV_TAIL_MARKER"), "preview tail should initially be off-screen:\n{pv_init}");
        t.key(KeyCode::PageDown, Modifiers::SHIFT);
        t.until("select preview scrolled to tail", |s| s.contains("PV_TAIL_MARKER")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);

        // Long confirm message: initially clipped, scrolls to CONFIRM_TAIL_MARKER while keeping buttons visible.
        t.until("confirm opened", |s| s.contains("─ Confirm ─") && s.contains("[Y]es") && s.contains("[N]o")).await;
        let confirm_init = t.screen();
        assert!(
            !confirm_init.contains("CONFIRM_TAIL_MARKER"),
            "confirm tail should initially be off-screen:\n{confirm_init}"
        );
        t.key(KeyCode::End, Modifiers::NONE);
        t.until("confirm scrolled to tail", |s| {
            s.contains("CONFIRM_TAIL_MARKER") && s.contains("[Y]es") && s.contains("[N]o")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn repro_437_double_bordered_input_modal_fits_at_max_h_4() {
    local(async {
        // 60x5 -> max_h = (5 - 1).max(4) = 4.
        let mut t = Term::new(json!([]), 60, 5).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                mare.ui.input({ title = "Notes", default = "hello" })
                mare.ui.input({ title = "Multi", default = "L1\nL2\nL3" })
                mare.ui.input({ title = "Secret", default = "pass", secret = true })
            end)
            "#,
        )
        .await;
        t.until("input modal rendered", |s| s.contains("hello")).await;
        let screen = t.screen();
        let assert_fits_4_rows = |screen: &str, title: &str, body: &str| {
            let lines: Vec<&str> = screen.lines().collect();
            let top = lines.iter().position(|l| l.contains('╭') && l.contains(title));
            let bot = lines.iter().position(|l| l.contains('╰'));
            assert!(
                top.is_some()
                    && bot.is_some()
                    && bot.unwrap() > top.unwrap()
                    && bot.unwrap() - top.unwrap() < 4
                    && lines[top.unwrap() + 1..bot.unwrap()].iter().any(|l| l.contains('│') && l.contains(body)),
                "at max_h=4 modal {title} must fit top border, body {body:?}, and bottom border in <=4 rows:\n{screen}"
            );
        };
        assert_fits_4_rows(&screen, "Notes", "hello");
        t.key(KeyCode::Escape, Modifiers::NONE);

        t.until("multiline input modal at max_h=4", |s| s.contains("─ Multi ─") && s.contains("L3")).await;
        let multi = t.screen();
        assert_fits_4_rows(&multi, "Multi", "L3");
        t.key(KeyCode::Escape, Modifiers::NONE);

        t.until("secret fallback input modal at max_h=4", |s| s.contains("─ Secret ─") && s.contains("••••")).await;
        let secret = t.screen();
        assert_fits_4_rows(&secret, "Secret", "••••");
    })
    .await;
}

#[tokio::test]
async fn repro_284_resize_reflow_combines_history_and_live_area_in_single_sync_update() {
    local(async {
        let mut t = Term::new(json!([{ "text": "COMMITTED_HISTORY_MARKER" }]), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;

        t.submit("hello").await;
        t.idle().await;
        t.until_vt("committed history", |t| t.history().contains("COMMITTED_HISTORY_MARKER")).await;

        t.vt.type_str("LIVE_DRAFT_MARKER");
        t.step().await;

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();
        let t0 = tokio::time::Instant::now().into_std();

        // Width resize through production event loop past the 75ms reflow debounce.
        t.parser.screen_mut().set_size(nz(24), nz(60));
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize { cols: 60, rows: 24, pixel_width: None, pixel_height: None }),
            t0,
        );
        t.vt.run_production_loop_for(Duration::from_millis(120)).await;
        let rebuild_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(rebuild_out.as_bytes());

        let replay_pos = rebuild_out.find("\x1b[3J").unwrap_or_else(|| {
            panic!("expected resize rebuild CSI 3J in output: {rebuild_out:?}");
        });
        let block_start = rebuild_out[..replay_pos]
            .rfind("\x1b[?2026h")
            .expect("expected synchronized update start before CSI 3J");
        let block_end = rebuild_out[replay_pos..]
            .find("\x1b[?2026l")
            .map(|rel| replay_pos + rel)
            .expect("expected synchronized update end after CSI 3J");
        let rebuild_sync_block = &rebuild_out[block_start..block_end];
        assert!(
            rebuild_sync_block.contains("COMMITTED_HISTORY_MARKER") && rebuild_sync_block.contains("LIVE_DRAFT_MARKER"),
            "synchronized resize replay block must include both rebuilt history and redrawn live editor in the same update:\n{rebuild_sync_block:?}"
        );
        let hist_pos = rebuild_sync_block.find("COMMITTED_HISTORY_MARKER").unwrap();
        let live_pos = rebuild_sync_block.find("LIVE_DRAFT_MARKER").unwrap();
        assert!(hist_pos < live_pos, "history replay must precede live editor in sync block: {rebuild_sync_block:?}");

        // Height-only resize triggers Due::Repaint (erase + live redraw): must also share one sync update.
        t.parser.screen_mut().set_size(nz(20), nz(60));
        let t1 = tokio::time::Instant::now().into_std();
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize { cols: 60, rows: 20, pixel_width: None, pixel_height: None }),
            t1,
        );
        t.vt.run_production_loop_for(Duration::from_millis(120)).await;
        let repaint_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        let repaint_sync_pos = repaint_out.find("\x1b[?2026h").expect("expected sync start on repaint");
        let repaint_end = repaint_out[repaint_sync_pos..]
            .find("\x1b[?2026l")
            .map(|rel| repaint_sync_pos + rel)
            .expect("expected sync end on repaint");
        let repaint_sync_block = &repaint_out[repaint_sync_pos..repaint_end];
        assert!(
            repaint_sync_block.contains("\x1b[J") && repaint_sync_block.contains("LIVE_DRAFT_MARKER"),
            "Due::Repaint erase and live-area redraw must share one synchronized update:\n{repaint_sync_block:?}"
        );
        assert!(
            repaint_sync_block.find("\x1b[J").unwrap() < repaint_sync_block.find("LIVE_DRAFT_MARKER").unwrap(),
            "erase must precede live redraw in repaint sync block: {repaint_sync_block:?}"
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_rapid_multiple_resizes_in_one_frame_coalesce_cleanly() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        // Type a draft that fits on 1 row at 120 cols (width ~100), wraps to 2 rows at 80 cols,
        // and wraps to 3 physical rows at 40 cols so intermediate cursor-row math would under-erase.
        let draft = format!("HEAD_MARKER_{}_TAIL_MARKER", "x".repeat(76));
        t.vt.type_str(&draft);
        t.step().await;
        assert!(t.screen().contains("HEAD_MARKER_") && t.screen().contains("_TAIL_MARKER"));

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();
        let t0 = tokio::time::Instant::now().into_std();

        // Send 120 -> 80 -> 40 back-to-back before rendering a frame.
        for cols in [80u16, 40] {
            t.parser.screen_mut().set_size(nz(24), nz(cols));
            t.vt.send_tty_event_at(
                mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize {
                    cols,
                    rows: 24,
                    pixel_width: None,
                    pixel_height: None,
                }),
                t0,
            );
        }
        t.vt.run_production_loop_for(Duration::from_millis(10)).await;
        let burst_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(burst_out.as_bytes());

        assert_eq!(
            burst_out.matches("\x1b[?2026h").count(),
            1,
            "rapid 120->80->40 burst before render must emit a single sync update: {burst_out:?}"
        );
        assert_eq!(
            burst_out.matches("\x1b[?2026l").count(),
            1,
            "rapid 120->80->40 burst must close the single sync update: {burst_out:?}"
        );
        let screen = t.screen();
        assert_eq!(
            screen.matches("HEAD_MARKER_").count(),
            1,
            "screen at 40 cols must contain exactly 1 HEAD_MARKER_ with no stale ghost lines:\n{screen}"
        );
        assert_eq!(
            screen.matches("_TAIL_MARKER").count(),
            1,
            "screen at 40 cols must contain exactly 1 _TAIL_MARKER with no stale ghost lines:\n{screen}"
        );
        assert_eq!(
            screen.matches('╭').count(),
            1,
            "screen at 40 cols must have exactly 1 top editor border:\n{screen}"
        );
        assert_eq!(
            screen.matches('╰').count(),
            1,
            "screen at 40 cols must have exactly 1 bottom editor border:\n{screen}"
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_stale_replay_invalidated_by_subsequent_resize_before_flush() {
    local(async {
        let mut t = Term::new(json!([{ "text": "COMMITTED_HISTORY_RESIZE_TEST" }]), 120, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        t.submit("hello").await;
        t.idle().await;
        t.until_vt("committed history", |t| t.history().contains("COMMITTED_HISTORY_RESIZE_TEST")).await;

        t.vt.type_str("DRAFT_BEFORE_STALE_REPLAY");
        t.step().await;

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();

        // Simulate a replay staged at 80 cols (e.g. debounced rebuild completes right before a new
        // resize event arrives) without flushing a frame yet, then immediately resize to 40 cols.
        t.parser.screen_mut().set_size(nz(24), nz(80));
        t.vt.resize(80, 24);
        let t0 = tokio::time::Instant::now().into_std();
        t.parser.screen_mut().set_size(nz(24), nz(40));
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize {
                cols: 40,
                rows: 24,
                pixel_width: None,
                pixel_height: None,
            }),
            t0,
        );

        // Before the 75ms reflow debounce for 40 cols expires, the first frame must discard the
        // stale 80-col replay (no CSI 3J) and erase+redraw the live area cleanly at 40 cols.
        t.vt.run_production_loop_for(Duration::from_millis(10)).await;
        let early_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(early_out.as_bytes());
        assert!(
            !early_out.contains("\x1b[3J"),
            "stale 80-col replay must be discarded when width resizes to 40 before flush: {early_out:?}"
        );
        assert!(
            early_out.contains("DRAFT_BEFORE_STALE_REPLAY"),
            "live area must still redraw cleanly at 40 cols: {early_out:?}"
        );

        // Past the 75ms debounce, the rebuilt 40-col replay and 40-col live area flush in one sync frame.
        t.vt.run_production_loop_for(Duration::from_millis(110)).await;
        let rebuild_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(rebuild_out.as_bytes());
        let replay_pos = rebuild_out.find("\x1b[3J").expect("expected rebuilt 40-col CSI 3J after debounce");
        let block_start = rebuild_out[..replay_pos].rfind("\x1b[?2026h").expect("expected BSU before CSI 3J");
        let block_end = rebuild_out[replay_pos..]
            .find("\x1b[?2026l")
            .map(|rel| replay_pos + rel)
            .expect("expected ESU after CSI 3J");
        let sync_block = &rebuild_out[block_start..block_end];
        assert!(
            sync_block.contains("COMMITTED_HISTORY_RESIZE_TEST") && sync_block.contains("DRAFT_BEFORE_STALE_REPLAY"),
            "rebuilt 40-col history and live area must share one sync block:\n{sync_block:?}"
        );
        let screen = t.screen();
        assert_eq!(screen.matches('╭').count(), 1, "expected clean single top border:\n{screen}");
        assert_eq!(screen.matches('╰').count(), 1, "expected clean single bottom border:\n{screen}");
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_height_resize_after_staged_replay_preserves_history_rebuild() {
    local(async {
        let mut t = Term::new(json!([{ "text": "COMMITTED_80_COLS_HISTORY" }]), 120, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        t.submit("hello").await;
        t.idle().await;
        t.until_vt("committed history", |t| t.history().contains("COMMITTED_80_COLS_HISTORY")).await;

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();

        // Resize 120 -> 80 and complete the 80-col rebuild without flushing frame() yet
        // (`rendered_width` stays 120 while `rebuilt_width` becomes 80 and replay is staged at 80).
        t.parser.screen_mut().set_size(nz(24), nz(80));
        t.vt.resize(80, 24);

        // A same-width height-only resize (80x20) arrives before the frame flushes.
        let t0 = tokio::time::Instant::now().into_std();
        t.parser.screen_mut().set_size(nz(20), nz(80));
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize {
                cols: 80,
                rows: 20,
                pixel_width: None,
                pixel_height: None,
            }),
            t0,
        );

        t.vt.run_production_loop_for(Duration::from_millis(120)).await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(out.as_bytes());
        assert!(
            out.contains("\x1b[3J") && out.contains("COMMITTED_80_COLS_HISTORY"),
            "same-width height-only resize must preserve pending 80-col history rebuild: {out:?}"
        );
        assert!(
            t.history().contains("COMMITTED_80_COLS_HISTORY"),
            "history must remain visible after height resize:\n{}",
            t.history()
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_force_rebuild_interrupted_by_resize_preserves_expand_under_preserve_mode() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "terminal": { "reflow": { "mode": "preserve" } } }), 100, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        // Seed an older compact reasoning block followed by 30 spacer rows so the reasoning block
        // sits above the 24-row viewport; only a `Force` rebuild (`CSI 3J`) expands older scrollback.
        exec(
            &t.vt.host,
            r#"
            local rid = mare.ui.push("reasoning", { markdown = "EXPANDED_OLD_REASONING" })
            mare.ui.finish(rid)
            for i = 1, 30 do
                local tid = mare.ui.push("tool", { node = ui.Line({ ui.Span(string.format("SPACER_ROW_%02d", i)) }) })
                mare.ui.finish(tid)
            end
            "#,
        )
        .await;
        t.until_vt("spacer rows committed", |t| t.history().contains("SPACER_ROW_30")).await;
        assert!(
            !t.history().contains("EXPANDED_OLD_REASONING"),
            "reasoning block must start compact above the viewport:\n{}",
            t.history()
        );

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();

        // Trigger Ctrl+O (`Force` rebuild) and stage its 100-col replay without flushing frame() yet.
        t.vt.key(KeyEvent::new(KeyCode::Char('o'), Modifiers::CONTROL));
        t.vt.resize(100, 24);

        // Interrupt the pending `Force` replay with a width resize (100 -> 80) before flush.
        let t0 = tokio::time::Instant::now().into_std();
        t.parser.screen_mut().set_size(nz(24), nz(80));
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize {
                cols: 80,
                rows: 24,
                pixel_width: None,
                pixel_height: None,
            }),
            t0,
        );

        t.vt.run_production_loop_for(Duration::from_millis(120)).await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(out.as_bytes());
        assert!(
            out.contains("\x1b[3J"),
            "interrupted Force rebuild must requeue Force (CSI 3J) rather than degrading to Resize preserve: {out:?}"
        );
        assert!(
            t.history().contains("EXPANDED_OLD_REASONING"),
            "expanded older reasoning block must appear after interrupted Force rebuild:\n{}",
            t.history()
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_preserve_mode_visible_replay_height_shrink_does_not_duplicate_history() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "terminal": { "reflow": { "mode": "preserve" } } }), 80, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        exec(
            &t.vt.host,
            r#"
            for i = 1, 30 do
                mare.ui.print(string.format("PRESERVE_LINE_%02d", i))
            end
            "#,
        )
        .await;
        t.until_vt("30 preserve lines committed", |t| t.history().contains("PRESERVE_LINE_30")).await;

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();

        // Width resize 80 -> 70 stages a visible-tail replay sized for 24 rows without flushing frame().
        t.parser.screen_mut().set_size(nz(24), nz(70));
        t.vt.resize(70, 24);

        // Shrink height (70x24 -> 70x10) before the 24-row visible replay flushes.
        let t0 = tokio::time::Instant::now().into_std();
        t.parser.screen_mut().set_size(nz(10), nz(70));
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize {
                cols: 70,
                rows: 10,
                pixel_width: None,
                pixel_height: None,
            }),
            t0,
        );

        t.vt.run_production_loop_for(Duration::from_millis(150)).await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(out.as_bytes());
        let hist = t.history();
        let dups: Vec<(usize, usize)> = (1..=30)
            .filter_map(|i| {
                let c = hist.matches(&format!("PRESERVE_LINE_{i:02}")).count();
                (c > 1).then_some((i, c))
            })
            .collect();
        let missing: Vec<usize> = (1..=30)
            .filter(|i| hist.matches(&format!("PRESERVE_LINE_{i:02}")).count() == 0)
            .collect();
        assert!(
            out.contains("\x1b[H\x1b[J") && out.contains("PRESERVE_LINE_30") && !out.contains("\x1b[3J"),
            "rescheduled visible-tail replay at shrunk height must emit without CSI 3J: {out:?}"
        );
        assert!(
            dups.is_empty() && missing.is_empty(),
            "height shrink while visible replay is pending must neither duplicate nor drop history lines (dups={dups:?}, missing={missing:?}):\n{hist}"
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_ctrl_l_preserve_mode_interrupted_by_resize_keeps_force_rebuild() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "terminal": { "reflow": { "mode": "preserve" } } }), 100, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        exec(
            &t.vt.host,
            r#"
            for i = 1, 30 do
                mare.ui.print(string.format("CTRL_L_ROW_%02d", i))
            end
            "#,
        )
        .await;
        t.until_vt("30 rows committed", |t| t.history().contains("CTRL_L_ROW_30")).await;

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();

        // Ctrl+L calls rebuild_history() (`Force`) directly without touching ReflowState::last_trigger.
        t.vt.key(KeyEvent::new(KeyCode::Char('l'), Modifiers::CONTROL));

        // Interrupt the pending Ctrl+L replay with a width resize (100 -> 80) before frame() flushes.
        let t0 = tokio::time::Instant::now().into_std();
        t.parser.screen_mut().set_size(nz(24), nz(80));
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize {
                cols: 80,
                rows: 24,
                pixel_width: None,
                pixel_height: None,
            }),
            t0,
        );

        t.vt.run_production_loop_for(Duration::from_millis(120)).await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(out.as_bytes());
        assert!(
            out.contains("\x1b[3J"),
            "interrupted Ctrl+L Force replay must survive resize as CSI 3J under preserve mode: {out:?}"
        );
        assert!(
            t.history().contains("CTRL_L_ROW_01") && t.history().contains("CTRL_L_ROW_30"),
            "full history from Ctrl+L must remain present after resize:\n{}",
            t.history()
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_ctrl_o_interrupted_by_transcript_overlay_preserves_force_rebuild() {
    local(async {
        let mut t =
            Term::with(json!([]), json!({ "terminal": { "reflow": { "mode": "preserve" } } }), 100, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        exec(
            &t.vt.host,
            r#"
            local rid = mare.ui.push("reasoning", { markdown = "EXPANDED_AFTER_TRANSCRIPT_REASONING" })
            mare.ui.finish(rid)
            for i = 1, 30 do
                local tid = mare.ui.push("tool", { node = ui.Line({ ui.Span(string.format("TRANSCRIPT_SPACER_%02d", i)) }) })
                mare.ui.finish(tid)
            end
            "#,
        )
        .await;
        t.until_vt("spacer rows committed", |t| t.history().contains("TRANSCRIPT_SPACER_30")).await;
        assert!(!t.history().contains("EXPANDED_AFTER_TRANSCRIPT_REASONING"));

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();

        // Trigger Ctrl+O (`Force` rebuild) and stage its replay without flushing frame() yet.
        t.vt.key(KeyEvent::new(KeyCode::Char('o'), Modifiers::CONTROL));
        t.vt.resize(100, 24);

        // Interrupt by opening transcript (Ctrl+T -> renderer.erase()), then closing it (Esc).
        let t0 = tokio::time::Instant::now().into_std();
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::Key(KeyEvent::new(KeyCode::Char('t'), Modifiers::CONTROL)),
            t0,
        );
        t.vt.run_production_loop_for(Duration::from_millis(30)).await;
        let _ = t.vt.output();

        let t1 = tokio::time::Instant::now().into_std();
        t.vt.send_tty_event_at(mare_tui::tty::Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)), t1);
        t.vt.run_production_loop_for(Duration::from_millis(150)).await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(out.as_bytes());
        assert!(
            out.contains("\x1b[3J"),
            "Ctrl+O Force rebuild interrupted by opening/closing transcript must still flush CSI 3J: {out:?}"
        );
        assert!(
            t.history().contains("EXPANDED_AFTER_TRANSCRIPT_REASONING"),
            "expanded older reasoning must appear after closing transcript:\n{}",
            t.history()
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_resize_then_ctrl_l_then_debounced_resize_preserves_force_replay() {
    local(async {
        let mut t = Term::with(json!([]), json!({ "terminal": { "reflow": { "mode": "preserve" } } }), 100, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        exec(
            &t.vt.host,
            r#"
            for i = 1, 30 do
                mare.ui.print(string.format("RESIZE_CTRL_L_ROW_%02d", i))
            end
            "#,
        )
        .await;
        t.until_vt("30 rows committed", |t| t.history().contains("RESIZE_CTRL_L_ROW_30")).await;

        tokio::time::pause();
        t.vt.reset_loop_state();
        let _ = t.vt.output();

        // 1. Schedule a debounced Resize rebuild (100 -> 80) without letting the 75ms timer fire yet.
        let t0 = tokio::time::Instant::now().into_std();
        t.parser.screen_mut().set_size(nz(24), nz(80));
        t.vt.send_tty_event_at(
            mare_tui::tty::Event::WindowResized(mare_tui::tty::WindowSize {
                cols: 80,
                rows: 24,
                pixel_width: None,
                pixel_height: None,
            }),
            t0,
        );
        t.vt.run_production_loop_for(Duration::from_millis(10)).await;
        let _ = t.vt.output();

        // 2. Press Ctrl+L while the debounced Resize is in flight, staging an un-flushed Force replay.
        t.vt.key(KeyEvent::new(KeyCode::Char('l'), Modifiers::CONTROL));

        // 3. Under backpressure, the debounced Resize rebuild fires BEFORE the staged Force replay
        //    has flushed; `rebuild_history_with_mode` must merge staged Force priority before deciding
        //    `preserve_scrollback`, so flushing the frame still emits CSI 3J.
        t.vt.resize(80, 24);
        t.vt.frame().await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        t.parser.process(out.as_bytes());
        assert!(
            out.contains("\x1b[3J"),
            "debounced Resize firing while Ctrl+L Force replay is still staged must preserve CSI 3J: {out:?}"
        );
        assert!(
            t.history().contains("RESIZE_CTRL_L_ROW_01") && t.history().contains("RESIZE_CTRL_L_ROW_30"),
            "all history rows must be replayed:\n{}",
            t.history()
        );
        tokio::time::resume();
    })
    .await
}

#[tokio::test]
async fn repro_284_resize_then_ctrl_t_erase_before_frame_leaves_no_stale_rows() {
    local(async {
        let mut t = Term::new(json!([]), 120, 24).await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        t.step().await;

        // Put a long line followed by a second line (`Alt+Enter` / newline) so at 120 cols line 1
        // is 1 row, while at 40 cols it wraps to 3 physical rows above the cursor.
        let draft = format!("HEAD_ERASE_{}_LINE1", "x".repeat(70));
        t.vt.type_str(&draft);
        t.vt.key(KeyEvent::new(KeyCode::Enter, Modifiers::ALT));
        t.vt.type_str("SECOND_LINE");
        t.step().await;
        assert!(t.screen().contains("HEAD_ERASE_") && t.screen().contains("SECOND_LINE"));
        let _ = t.vt.output();

        // Narrow 120 -> 40 so the top border + line 1 wrap across multiple physical rows, then open
        // transcript (Ctrl+T) before any frame() runs: immediate erase() must clear all wrapped rows.
        t.parser.screen_mut().set_size(nz(24), nz(40));
        t.vt.resize(40, 24);
        t.vt.key(KeyEvent::new(KeyCode::Char('t'), Modifiers::CONTROL));
        let raw_before_alt = t.vt.output();
        let before_alt_enter = {
            let s = String::from_utf8_lossy(&raw_before_alt);
            s.split("\x1b[?1049h").next().unwrap_or(&s).to_string()
        };
        assert!(
            before_alt_enter.contains("\x1b[6A\r\x1b[0m\x1b[J"),
            "immediate erase() before frame after 120->40 resize must move up 6 wrapped rows (3 border + 3 draft line 1): {before_alt_enter:?}"
        );
        t.parser.process(before_alt_enter.as_bytes());
        let main_after_erase = t.screen();
        assert!(
            !main_after_erase.contains("HEAD_ERASE_")
                && !main_after_erase.contains("SECOND_LINE")
                && !main_after_erase.contains('╭'),
            "immediate erase() before frame after width resize must clear all wrapped live rows (erase={before_alt_enter:?}):\n{main_after_erase}"
        );
    })
    .await
}

#[tokio::test]
async fn slot_max_height_keeps_bottom_of_above_editor_and_top_of_below_editor() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_layout({
                regions = {
                    ["above-editor"] = { max_height = 2 },
                    ["below-editor"] = { max_height = 2 },
                },
            })
            mare.ui.set_widget("w_above", "above-editor", mare.ui.Lines({
                mare.ui.Line("ABOVE_DROP_1"),
                mare.ui.Line("ABOVE_KEEP_2"),
                mare.ui.Line("ABOVE_KEEP_3"),
            }))
            mare.ui.set_widget("w_below", "below-editor", mare.ui.Lines({
                mare.ui.Line("BELOW_KEEP_1"),
                mare.ui.Line("BELOW_KEEP_2"),
                mare.ui.Line("BELOW_DROP_3"),
            }))
            "#,
        )
        .await;
        t.until("slot max_height truncation settled", |s| {
            s.contains("ABOVE_KEEP_2")
                && s.contains("ABOVE_KEEP_3")
                && s.contains("BELOW_KEEP_1")
                && s.contains("BELOW_KEEP_2")
        })
        .await;
        let screen = t.screen();
        assert!(!screen.contains("ABOVE_DROP_1"), "above-editor trims from top:\n{screen}");
        assert!(!screen.contains("BELOW_DROP_3"), "below-editor trims from bottom:\n{screen}");

        // Under severe vertical height squeeze, protected priority-2 below-editor lines
        // survive while Working and unprotected slot lines yield first.
        t.vt.resize(80, 7);
        exec(
            &t.vt.host,
            r#"
            mare.ui.working("Compacting conversation", "working")
            mare.ui.set_widget("w_below", "below-editor", mare.ui.Lines({
                mare.ui.Protect(mare.ui.Line("PIN_PRIORITY_2"), 2),
                mare.ui.Line("BELOW_UNPROTECTED"),
            }))
            "#,
        )
        .await;
        t.until("priority-2 below-editor row survives squeeze", |s| s.contains("PIN_PRIORITY_2")).await;
        let tight = t.screen();
        assert!(!tight.contains("BELOW_UNPROTECTED"), "unprotected below-editor line sheds first:\n{tight}");
    })
    .await;
}

/// Issue #862: a modal overlapping the editor on a 40x10 terminal must not leave orphan editor
/// border fragments below the modal box.
#[tokio::test]
async fn short_screen_modal_overlapping_editor_leaves_no_orphan_border_rows() {
    local(async {
        let mut t = Term::new(json!([]), 40, 10).await;
        t.until_vt("startup settled", |t| !t.vt.starting()).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            mare.task.spawn(function()
                mare.ui.select({
                    title = "ShortPick",
                    items = { "one", "two", "three", "four", "five", "six" },
                })
            end)
            "#,
        )
        .await;
        t.until("short select open", |s| s.contains("ShortPick")).await;
        let screen = t.screen();
        let lines: Vec<&str> = screen.lines().collect();
        let bottom_box = lines.iter().rposition(|l| l.contains('╰') && l.contains('╯')).unwrap_or(0);
        assert!(bottom_box > 0, "modal bottom border missing:\n{screen}");
        for (idx, row) in lines.iter().enumerate().skip(bottom_box + 1) {
            assert!(
                !row.contains('╰')
                    && !row.contains('╭')
                    && !row.contains('╯')
                    && !row.contains('╮')
                    && !row.contains('❯'),
                "orphan editor border fragment on row {idx} below modal:\n{screen}"
            );
        }
    })
    .await;
}

/// #1083: When vertical room permits (`live.len() < max_h`), keep a 1-row blank bottom margin
/// below the status/footer row; when vertical room is tight, drop the blank margin before
/// clipping chrome.
#[tokio::test]
async fn bottom_breathing_space_leaves_blank_last_row_when_room_permits_and_drops_when_tight() {
    local(async {
        let reply = (1..=30).map(|i| format!("SCROLL_ROW_{i}")).collect::<Vec<_>>().join("\n\n");
        let mut t = Term::new(json!([{ "text": reply }]), 80, 26).await;
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_status("st_pad", "left", mare.ui.Line("BOTTOM_STATUS_MARK"), 0, true)
            "#,
        )
        .await;
        t.until("status rendered", |s| s.contains("BOTTOM_STATUS_MARK")).await;
        // Emit enough scrollback lines to fill the 26-row terminal so the live area sits at the bottom.
        t.submit("fill scrollback").await;
        t.until("scrollback filled and prompt idle", |s| {
            s.contains("SCROLL_ROW_30") && s.contains("Ask mare") && s.contains("BOTTOM_STATUS_MARK")
        })
        .await;

        let physical_rows: Vec<String> = t.parser.screen().rows(0, 80).collect();
        assert_eq!(physical_rows.len(), 26, "{physical_rows:?}");
        assert!(
            physical_rows[24].contains("BOTTOM_STATUS_MARK"),
            "status bar should sit on row 24 (1 row above bottom):\n{}",
            physical_rows.join("\n")
        );
        assert!(
            physical_rows[25].trim().is_empty(),
            "bottom-most physical row 25 must remain blank breathing space:\n{}",
            physical_rows.join("\n")
        );

        // Compact 24-row and tight 6-row terminals drop the bottom pad to preserve full chrome capacity.
        t.vt.resize(80, 24);
        t.until("compact 24-row resize settled", |s| s.contains("BOTTOM_STATUS_MARK") && s.contains("❯")).await;
        t.vt.resize(80, 6);
        t.until("tight resize settled", |s| s.contains("BOTTOM_STATUS_MARK") && s.contains("❯")).await;
        assert!(t.screen().contains("BOTTOM_STATUS_MARK"));
    })
    .await;
}
