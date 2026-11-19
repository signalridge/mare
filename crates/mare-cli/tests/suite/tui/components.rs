//! M9 U3: Animation scheduling (widgets & containers), 3 generic fallback structures,
//! component failure notices, and component render fixtures.
//!
//! Sibling test references:
//! - Codex `codex-rs/tui/src/status_indicator_widget/effects_tests.rs:9-57` (shimmer/progress +
//!   master animations switch snapshot) and `codex-rs/tui/src/screen_reader_tests.rs:130`
//!   (no-animation frame request assertion)
//! - Kimi Code `packages/pi-tui/test/tui-render.test.ts:178` (controllable clock & timer
//!   start/stop), `apps/kimi-code/test/tui/components/editor/wrapping-select-list.test.ts:79`
//!   (selected item style), and `apps/vis/web/test/renderers.test.ts:1-60` (fixture-driven
//!   component renderers)
//! - dsh `packages/test-support/client-runtime/tests/runtime.client.spec.tsx:71` (slot fallback ->
//!   live registration -> unload -> fallback)
//! - mini.nvim `tests/test_test.lua:965-1000` (reference screenshot & double-width char testing)

use super::*;

#[tokio::test]
async fn widget_and_container_animation_scheduling_and_reduce_motion() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();
        assert!(!t.vt.animating(), "idle app should not be animating");

        // Place an animated node (Frames inside Block -> Split -> Indent -> Clip) in a widget.
        exec(
            &t.vt.host,
            r#"
            local ui = mare.ui
            local anim = ui.Frames({
                ui.Line({ ui.Span("ANIM-A") }),
                ui.Line({ ui.Span("ANIM-B") }),
            }, 80, ui.Line({ ui.Span("STILL-X") }))
            local nested = ui.Block(
                ui.Split(ui.Indent("> ", ui.Clip(anim, 1)), ui.Line({ ui.Span("right") })),
                { title = "Widget" }
            )
            ui.set_widget("anim_widget", "above-editor", nested)
            "#,
        )
        .await;
        t.step().await;

        assert!(t.vt.animating(), "widget with animation inside Block/Split/Indent/Clip must drive redraws");
        assert!(
            t.screen().contains("ANIM-A") || t.screen().contains("ANIM-B"),
            "animated widget should render active frame; screen:\n{}",
            t.screen()
        );

        // Enable reduce_motion: must render the still frame and stop scheduling widget ticks.
        exec(&t.vt.host, "mare.o.reduce_motion = true").await;
        t.step().await;
        assert!(!t.vt.animating(), "reduce_motion without active working turn should not schedule animation ticks");
        assert!(t.screen().contains("STILL-X"), "reduce_motion must render the still frame; screen:\n{}", t.screen());
    })
    .await;
}

#[tokio::test]
async fn confirm_fallback_notifies_once_uses_choice_marker_and_remains_operable() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            function mare.ui.Confirm:render(_c)
                error("broken confirm")
            end
            "#,
        )
        .await;

        let h = t.vt.host.clone();
        let answer =
            tokio::task::spawn_local(async move { eval::<bool>(&h, "return mare.ui.confirm('Delete item?')").await });

        t.until("confirm fallback dialog", |s| {
            s.contains("Confirm") && s.contains("Delete item?") && s.contains("[Y]es") && s.contains("[N]o")
        })
        .await;

        let screen = t.screen();
        assert!(
            screen.contains("▸ [Y]es") || screen.contains("❯ [Y]es"),
            "choice fallback must mark selected option with a prefix marker; screen:\n{screen}"
        );

        // Still operable: Tab/Right moves selection to No, Enter confirms false.
        t.key(KeyCode::Tab, Modifiers::NONE);
        t.until("selection moves to No", |s| s.contains("▸ [N]o") || s.contains("❯ [N]o")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert!(!answer.await.unwrap(), "Enter on No must return false");

        // Notice is visible once the modal closes (not deferred behind pop_top).
        t.until("component failure notice", |s| s.contains("mare.ui.Confirm:render")).await;

        // Second failure of the same component does not emit a duplicate notice.
        t.vt.dismiss_notices();
        let h2 = t.vt.host.clone();
        let answer2 =
            tokio::task::spawn_local(async move { eval::<bool>(&h2, "return mare.ui.confirm('Second?')").await });
        t.until("second confirm fallback", |s| s.contains("Second?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(answer2.await.unwrap(), "y must still confirm yes");
        assert!(
            !t.screen().contains("mare.ui.Confirm:render"),
            "same component failure must only notify once; screen:\n{}",
            t.screen()
        );
    })
    .await;
}

#[tokio::test]
async fn select_fallback_notifies_once_uses_frame_and_remains_operable() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            function mare.ui.Select:frame(_s)
                error("broken select frame")
            end
            "#,
        )
        .await;

        let h = t.vt.host.clone();
        let picked = tokio::task::spawn_local(async move {
            eval::<Option<i64>>(&h, "return mare.ui.select({ title = 'Pick one', items = { 'alpha', 'beta' } })").await
        });

        t.until("select fallback frame", |s| s.contains("Pick one") && s.contains("alpha") && s.contains("beta")).await;

        // Still operable: Down + Enter picks beta (index 2).
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.step().await;
        assert_eq!(picked.await.unwrap(), Some(2));
        t.until("Select:frame failure notice", |s| s.contains("mare.ui.Select:frame")).await;
    })
    .await;
}

#[tokio::test]
async fn keyhints_fallback_notifies_once_and_renders_lines() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            function mare.ui.KeyHints:render(_hints)
                error("broken keyhints")
            end
            "#,
        )
        .await;

        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("key menu with fallback keyhints", |s| s.contains("Keys") && s.contains("Esc back")).await;
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("key menu closes and failure notice shows", |s| {
            !s.contains("Esc back") && s.contains("mare.ui.KeyHints:render")
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn stable_frames_do_not_reinvoke_lua_components() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            _G.__kh_calls = 0
            local orig_kh = mare.ui.KeyHints.render
            function mare.ui.KeyHints:render(hints)
                _G.__kh_calls = _G.__kh_calls + 1
                return orig_kh(self, hints)
            end
            "#,
        )
        .await;

        t.key(KeyCode::Char('?'), Modifiers::NONE);
        t.until("key menu open", |s| s.contains("Keys") && s.contains("Esc back")).await;
        let first_calls: i64 = eval(&t.vt.host, "return _G.__kh_calls").await;
        assert_eq!(first_calls, 1, "KeyHints:render should be called once on open");

        // Render 5 more stable frames without state changes.
        for _ in 0..5 {
            t.step().await;
        }
        let after_calls: i64 = eval(&t.vt.host, "return _G.__kh_calls").await;
        assert_eq!(after_calls, 1, "stable frames must not re-invoke Lua components");

        t.key(KeyCode::Escape, Modifiers::NONE);
    })
    .await;
}

#[tokio::test]
async fn component_render_fixtures() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.vt.dismiss_notices();

        // 1. Confirm fallback fixture (Frame + Choice)
        exec(
            &t.vt.host,
            r#"
            function mare.ui.Confirm:render(_c)
                return nil
            end
            "#,
        )
        .await;
        let h = t.vt.host.clone();
        let confirm =
            tokio::task::spawn_local(
                async move { eval::<bool>(&h, "return mare.ui.confirm('Deploy release?')").await },
            );
        t.until("confirm fixture", |s| s.contains("Deploy release?")).await;
        insta::assert_snapshot!("confirm_fallback_fixture", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        let _ = confirm.await;

        // 2. Select default + KeyHints fallback fixture (Lines)
        exec(
            &t.vt.host,
            r#"
            function mare.ui.KeyHints:render(_hints)
                return nil
            end
            "#,
        )
        .await;
        let h2 = t.vt.host.clone();
        let sel = tokio::task::spawn_local(async move {
            eval::<Option<i64>>(
                &h2,
                "return mare.ui.select({ title = 'Choose target', items = { 'staging', 'production' } })",
            )
            .await
        });
        t.until("select fixture", |s| s.contains("Choose target") && s.contains("staging")).await;
        insta::assert_snapshot!("select_with_keyhints_fallback_fixture", t.snap().await);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        let _ = sel.await;

        // 3. Animated widget under reduce_motion (still frame)
        exec(
            &t.vt.host,
            r#"
            local ui = mare.ui
            mare.o.reduce_motion = true
            ui.set_widget("fixture_w", "above-editor", ui.Block(
                ui.Frames({
                    ui.Line({ ui.Span("RUNNING-1") }),
                }, 80, ui.Line({ ui.Span("STATIC-READY") })),
                { title = "Status" }
            ))
            "#,
        )
        .await;
        t.until("static widget fixture", |s| s.contains("STATIC-READY")).await;
        insta::assert_snapshot!("widget_reduce_motion_fixture", t.snap().await);
    })
    .await;
}

#[tokio::test]
async fn empty_frames_node_and_covered_widget_do_not_schedule_animation() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();

        // 1. Empty frames list always draws `still` and must NOT schedule animation ticks.
        exec(
            &t.vt.host,
            r#"
            local ui = mare.ui
            ui.set_widget("empty_frames", "above-editor", ui.Frames({}, 80, ui.Line({ ui.Span("ONLY-STILL") })))
            "#,
        )
        .await;
        t.until("only-still widget", |s| s.contains("ONLY-STILL")).await;
        assert!(!t.vt.animating(), "empty Frames node must not schedule animation redraws");

        // 2. Animated widget covered by a static transcript must stop animating.
        exec(
            &t.vt.host,
            r#"
            mare.ui.set_widget("empty_frames", "above-editor", mare.ui.Spinner("spinning"))
            "#,
        )
        .await;
        t.step().await;
        assert!(t.vt.animating(), "visible spinner widget should animate");

        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("transcript opens", |s| s.contains("Transcript")).await;
        assert!(!t.vt.animating(), "animated widget covered by static transcript must not animate");
    })
    .await;
}

#[tokio::test]
async fn keyhints_fallback_narrow_width_preserves_ellipsis() {
    local(async {
        let mut t = Term::new(json!([]), 24, 16).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            function mare.ui.KeyHints:render(_hints)
                return nil
            end
            "#,
        )
        .await;

        let h = t.vt.host.clone();
        let sel = tokio::task::spawn_local(async move {
            eval::<Option<i64>>(&h, "return mare.ui.select({ title = 'Pick', items = { 'a', 'b' } })").await
        });
        t.until("narrow select with fallback keyhints", |s| s.contains("Pick") && s.contains("Enter")).await;
        let screen = t.screen();
        let last_line = screen.lines().last().unwrap_or_default();
        assert!(
            last_line.contains('…'),
            "narrow KeyHints fallback must preserve truncation ellipsis '…'; last line: {last_line:?}\nscreen:\n{screen}"
        );
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        let _ = sel.await;
    })
    .await;
}

#[tokio::test]
async fn component_failure_while_transcript_open_still_notifies() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();

        // Open transcript first.
        t.key(KeyCode::Char('t'), Modifiers::CONTROL);
        t.until("transcript opens", |s| s.contains("Transcript")).await;

        exec(
            &t.vt.host,
            r#"
            function mare.ui.Confirm:render(_c)
                error("transcript confirm boom")
            end
            "#,
        )
        .await;

        let h = t.vt.host.clone();
        let answer =
            tokio::task::spawn_local(async move { eval::<bool>(&h, "return mare.ui.confirm('On transcript?')").await });
        t.until("confirm on transcript", |s| s.contains("On transcript?")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(answer.await.unwrap());

        // While STILL in transcript, the failure notice must be shown!
        t.until("failure notice visible in transcript", |s| s.contains("mare.ui.Confirm:render")).await;
    })
    .await;
}

#[tokio::test]
async fn modal_info_and_confirm_node_animate_and_empty_confirm_falls_back() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.vt.dismiss_notices();

        // 1. Modal::Info with Spinner drives animation
        let h = t.vt.host.clone();
        let overlay = tokio::task::spawn_local(async move {
            exec(&h, r#"mare.ui.overlay("InfoTitle", mare.ui.Spinner("info-spin"))"#).await;
        });
        t.until("info overlay", |s| s.contains("InfoTitle") && s.contains("info-spin")).await;
        assert!(t.vt.animating(), "Modal::Info containing Spinner must drive animation");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        let _ = overlay.await;

        // 2. Confirm:render returning {} (empty non-nil) triggers fallback + notice + remains operable
        exec(
            &t.vt.host,
            r#"
            function mare.ui.Confirm:render(_c)
                return {}
            end
            "#,
        )
        .await;
        let h2 = t.vt.host.clone();
        let ans =
            tokio::task::spawn_local(async move { eval::<bool>(&h2, "return mare.ui.confirm('Empty table?')").await });
        t.until("confirm fallback on empty table", |s| {
            s.contains("Confirm") && s.contains("Empty table?") && s.contains("▸ [Y]es")
        })
        .await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(ans.await.unwrap());
        t.until("empty confirm failure notice", |s| s.contains("mare.ui.Confirm:render")).await;

        // 3. Confirm:render returning Frames animates when reduce_motion=false
        exec(
            &t.vt.host,
            r#"
            function mare.ui.Confirm:render(c)
                return mare.ui.Block(
                    mare.ui.Frames({
                        mare.ui.Line({ mare.ui.Span("C-ANIM: " .. c.prompt) }),
                    }, 80, mare.ui.Line({ mare.ui.Span("C-STILL: " .. c.prompt) })),
                    { title = "Confirm" }
                )
            end
            "#,
        )
        .await;
        let h3 = t.vt.host.clone();
        let ans2 =
            tokio::task::spawn_local(async move { eval::<bool>(&h3, "return mare.ui.confirm('Animated?')").await });
        t.until("animated confirm", |s| s.contains("C-ANIM: Animated?")).await;
        assert!(
            !t.screen().contains("C-STILL:"),
            "Confirm node must not force STATIC_FRAME when reduce_motion is false"
        );
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.step().await;
        assert!(!ans2.await.unwrap());
    })
    .await;
}

#[tokio::test]
async fn select_fallback_snapshot_and_selected_style() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.vt.dismiss_notices();
        exec(
            &t.vt.host,
            r#"
            function mare.ui.Select:frame(_s)
                error("broken select")
            end
            "#,
        )
        .await;

        let h = t.vt.host.clone();
        let picked = tokio::task::spawn_local(async move {
            eval::<Option<i64>>(&h, "return mare.ui.select({ title = 'Fallback Select', items = { 'alpha', 'beta' } })")
                .await
        });
        t.until("select fallback", |s| s.contains("Fallback Select") && s.contains("alpha")).await;

        // Verify selected row ('alpha') has highlight background styling in terminal cells.
        let screen_obj = t.parser.screen();
        let mut found_styled_row = false;
        for row in 0..24 {
            let line = screen_obj.contents_between(row, 0, row, 69);
            if line.contains("alpha") {
                // Find the column of 'a' in 'alpha' and check it has a non-default bg or bold
                if let Some(col) = line.find("alpha")
                    && let Some(cell) = screen_obj.cell(row, col as u16)
                {
                    found_styled_row = cell.bgcolor() != vt100::Color::Default || cell.bold() || cell.inverse();
                }
                break;
            }
        }
        assert!(found_styled_row, "selected row in Select fallback must have highlight styling");
        insta::assert_snapshot!("select_fallback_fixture", t.snap().await);

        t.key(KeyCode::Escape, Modifiers::NONE);
        t.step().await;
        let _ = picked.await;
    })
    .await;
}

#[tokio::test]
async fn component_failure_recovery_and_refailure_notifies_again() {
    local(async {
        let mut t = Term::new(json!([]), 70, 24).await;
        t.vt.dismiss_notices();

        // 1. Fail -> notifies once
        exec(&t.vt.host, "function mare.ui.Confirm:render() error('fail 1') end").await;
        let h = t.vt.host.clone();
        let a1 = tokio::task::spawn_local(async move { eval::<bool>(&h, "return mare.ui.confirm('Step 1')").await });
        t.until("step 1", |s| s.contains("Step 1")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(a1.await.unwrap());
        t.until("first failure notice", |s| s.contains("fail 1")).await;
        t.vt.dismiss_notices();

        // 2. Recover -> succeeds (clears failed state)
        exec(
            &t.vt.host,
            r#"
            function mare.ui.Confirm:render(c)
                return mare.ui.Block(mare.ui.Line({ mare.ui.Span("OK: " .. c.prompt) }), { title = "Confirm" })
            end
            "#,
        )
        .await;
        let h2 = t.vt.host.clone();
        let a2 = tokio::task::spawn_local(async move { eval::<bool>(&h2, "return mare.ui.confirm('Step 2')").await });
        t.until("step 2", |s| s.contains("OK: Step 2")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(a2.await.unwrap());

        // 3. Fail again -> notifies again
        exec(&t.vt.host, "function mare.ui.Confirm:render() error('fail 2') end").await;
        let h3 = t.vt.host.clone();
        let a3 = tokio::task::spawn_local(async move { eval::<bool>(&h3, "return mare.ui.confirm('Step 3')").await });
        t.until("step 3", |s| s.contains("Step 3")).await;
        t.key(KeyCode::Char('y'), Modifiers::NONE);
        t.step().await;
        assert!(a3.await.unwrap());
        t.until("second failure notice after recovery", |s| s.contains("fail 2")).await;
    })
    .await;
}

#[tokio::test]
async fn production_animation_timer_advances_frames_and_stops_when_removed() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.dismiss_notices();

        // Install an animated Spinner widget.
        exec(&t.vt.host, r#"mare.ui.set_widget("timer_w", "above-editor", mare.ui.Spinner("ticking"))"#).await;
        t.step().await;
        assert!(t.vt.animating());

        tokio::time::pause();
        let now = tokio::time::Instant::now().into_std();
        let sched = mare_tui::schedule::Schedule::new(now);
        let mut anim_at = now + mare_tui::schedule::IDLE;
        let f0 = t.vt.anim_frame_count();

        // Drive timer via virtual clock advance (no wall-clock sleep).
        let (tick_res, _) = tokio::join!(t.vt.wait_animation_tick(&mut anim_at, &sched), async {
            tokio::task::yield_now().await;
            tokio::time::advance(mare_tui::schedule::IDLE).await;
        });
        assert!(tick_res, "animation timer must fire while widget animates");
        assert_eq!(t.vt.anim_frame_count(), f0.wrapping_add(1), "frame counter must advance on timer tick");

        // Remove widget -> timer must NOT fire.
        tokio::time::resume();
        exec(&t.vt.host, r#"mare.ui.set_widget("timer_w", "above-editor", nil)"#).await;
        t.step().await;
        assert!(!t.vt.animating());
        let f1 = t.vt.anim_frame_count();
        let fired = t.vt.wait_animation_tick(&mut anim_at, &sched).await;
        assert!(!fired, "animation timer must stop when animated widget is removed");
        assert_eq!(t.vt.anim_frame_count(), f1);
    })
    .await;
}
