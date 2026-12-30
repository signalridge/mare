//! Accessibility-derived `reduce_motion` policy and startup capability ordering.
//!
//! Ported in shape from Codex `tui/src/screen_reader_tests.rs:5-52,73-103,105-161`
//! (persisted default renders without animation; explicit preference survives a positive probe).

use super::*;
use mare_binding::platform::A11yPrefs;
use mare_tui::schedule::{REDUCE_MOTION, Schedule};

fn anim_widget_lua() -> &'static str {
    r#"
    mare.ui.set_widget(
        'a11y-anim-probe',
        'above-editor',
        mare.ui.Frames(
            {
                mare.ui.Line({ mare.ui.Span('FRAME_A') }),
                mare.ui.Line({ mare.ui.Span('FRAME_B') }),
                mare.ui.Line({ mare.ui.Span('FRAME_C') }),
                mare.ui.Line({ mare.ui.Span('FRAME_D') }),
            },
            40,
            mare.ui.Line({ mare.ui.Span('STILL_MARK') })
        )
    )
    "#
}

/// Unset `reduce_motion` + OS reports a screen reader = still frames and reduce-motion grid.
/// Ported from Codex `tui/src/screen_reader_tests.rs:105-161`.
#[tokio::test]
async fn unset_reduce_motion_with_screen_reader_renders_still_frames() {
    local(async {
        let cfg = json!({
            "terminal_caps": [{ "caps": { "screen_reader": true } }]
        });
        let mut t = Term::with(json!([]), cfg, 100, 24).await;
        exec(&t.vt.host, anim_widget_lua()).await;
        t.until("still marker", |s| s.contains("STILL_MARK")).await;
        let first = t.screen();
        assert!(!t.vt.animating(), "screen_reader = true with unset reduce_motion must stop animation");
        assert!(first.contains("STILL_MARK"), "expected still marker, got:\n{first}");

        // Two draws 100 ms apart are identical.
        tokio::time::sleep(Duration::from_millis(100)).await;
        t.step().await;
        assert_eq!(t.screen(), first, "still frames must remain identical 100 ms apart");

        // Verify the reduce-motion scheduler grid directly for this state.
        let t0 = Instant::now();
        let mut sched = Schedule::new(t0);
        sched.anchor_anim_tick(t0);
        assert_eq!(sched.next_anim_deadline(t0, true, !t.vt.animating()), t0 + REDUCE_MOTION);
    })
    .await
}

/// Explicit `reduce_motion = false` wins over an OS-reported screen reader.
/// Ported from Codex `tui/src/screen_reader_tests.rs:5-52,73-103`.
#[tokio::test]
async fn explicit_reduce_motion_false_wins_over_os_screen_reader() {
    local(async {
        let cfg = json!({
            "reduce_motion": false,
            "terminal_caps": [{ "caps": { "screen_reader": true } }]
        });
        let mut t = Term::with(json!([]), cfg, 100, 24).await;
        exec(&t.vt.host, anim_widget_lua()).await;
        t.until("animated frame", |s| s.contains("FRAME_")).await;
        assert!(t.vt.animating(), "explicit reduce_motion = false must win over screen_reader = true");
        assert!(!t.screen().contains("STILL_MARK"), "expected animated frame, got:\n{}", t.screen());
    })
    .await
}

/// OS accessibility answer arriving before the first `publish_caps` never emits
/// `ui/caps-changed` early, and the first publish already includes it.
#[tokio::test]
async fn a11y_answer_before_first_publish_never_emits_caps_changed_early() {
    local(async {
        let env_a = TestEnv::new().await;
        let mut b = env_a.host().config(json!({ "model": "faux/echo", "logo": false })).no_session();
        b.opts.mode = Mode::Tui;
        b.opts.load_init = false;
        let mut vt_a = OwnedVt::new(env_a, b.opts, 100, 24).await;
        expose(&vt_a.host);
        exec(
            &vt_a.host,
            r#"
            CAPS_EVENTS = {}
            C.cordis:on('ui/caps-changed', function(c)
                CAPS_EVENTS[#CAPS_EVENTS + 1] = {
                    screen_reader = c.screen_reader,
                    prefers_reduced_motion = c.prefers_reduced_motion,
                }
            end)
            "#,
        )
        .await;
        exec(&vt_a.host, anim_widget_lua()).await;
        vt_a.vt.first_frame().await;
        vt_a.vt.a11y(A11yPrefs { screen_reader: None, prefers_reduced_motion: Some(true) });
        vt_a.vt.drain_pending();
        tokio::task::yield_now().await;
        let before_publish: usize = eval(&vt_a.host, "return #CAPS_EVENTS").await;
        assert_eq!(before_publish, 0, "a11y answer before first publish must not emit ui/caps-changed early");

        // Now trigger the first publish via frame().
        vt_a.vt.frame().await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while eval::<usize>(&vt_a.host, "return #CAPS_EVENTS").await == 0 && Instant::now() < deadline {
            vt_a.vt.drain_pending();
            tokio::task::yield_now().await;
        }
        let (count_a, reduced_a): (usize, bool) = eval(
            &vt_a.host,
            "local all_true = #CAPS_EVENTS >= 1\n\
             for _, e in ipairs(CAPS_EVENTS) do\n\
                 if e.prefers_reduced_motion ~= true then all_true = false end\n\
             end\n\
             return #CAPS_EVENTS, all_true",
        )
        .await;
        assert!(count_a >= 1, "first publish must emit ui/caps-changed");
        assert!(reduced_a, "every ui/caps-changed from the first publish must include prefers_reduced_motion = true");
        assert!(!vt_a.vt.animating(), "reduce_motion flag must be active after first publish");
    })
    .await
}

/// OS accessibility answer arriving after the first `publish_caps` flips motion to still,
/// while an all-unknown answer does not emit an extra `ui/caps-changed`.
#[tokio::test]
async fn a11y_answer_after_first_publish_updates_motion_and_skips_all_unknown() {
    local(async {
        let mut t = Term::new(json!([]), 100, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"
            CAPS_EVENTS_B = {}
            C.cordis:on('ui/caps-changed', function(c)
                CAPS_EVENTS_B[#CAPS_EVENTS_B + 1] = {
                    screen_reader = c.screen_reader,
                    prefers_reduced_motion = c.prefers_reduced_motion,
                }
            end)
            "#,
        )
        .await;
        exec(&t.vt.host, anim_widget_lua()).await;
        t.until("animated frame before OS answer", |s| s.contains("FRAME_")).await;
        assert!(t.vt.animating(), "without OS facts, motion must be enabled");
        let base_count: usize = eval(&t.vt.host, "return #CAPS_EVENTS_B").await;

        // All-unknown answer after publish must not re-publish.
        t.vt.a11y(A11yPrefs::default());
        t.step().await;
        assert_eq!(
            eval::<usize>(&t.vt.host, "return #CAPS_EVENTS_B").await,
            base_count,
            "all-unknown a11y answer must not emit an extra ui/caps-changed"
        );
        assert!(t.vt.animating(), "all-unknown answer must not reduce motion");

        // Positive screen_reader answer after publish flips to still frames.
        t.vt.a11y(A11yPrefs { screen_reader: Some(true), prefers_reduced_motion: None });
        t.until("still marker after OS answer", |s| s.contains("STILL_MARK")).await;
        assert!(!t.vt.animating(), "late screen_reader = true must stop animation");
        let (count_b, sr_b): (usize, bool) =
            eval(&t.vt.host, "return #CAPS_EVENTS_B, CAPS_EVENTS_B[#CAPS_EVENTS_B].screen_reader == true").await;
        assert!(count_b > base_count, "known a11y answer must emit ui/caps-changed");
        assert!(sr_b, "late ui/caps-changed must carry screen_reader = true");
    })
    .await
}
