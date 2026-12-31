use super::*;

#[test]
fn gap_rendering_keeps_small_counts_and_caps_oversized_counts() {
    let theme = Theme::default();
    for count in [0, 1, 999, 1_000] {
        assert_eq!(render_node(&Node::Gap(count), 40, &theme, 0).len(), count);
    }
    assert_eq!(render_node(&Node::Gap(1_001), 40, &theme, 0).len(), 1_000);
    assert_eq!(render_node(&Node::Gap(usize::MAX), 40, &theme, 0).len(), 1_000);
}

#[test]
fn large_list_height_materializes_only_existing_items() {
    let theme = Theme::default();
    let list = Node::List { items: vec![Line::raw("one")], selected: Some(0), focused: true, height: usize::MAX };
    assert_eq!(render_node(&list, 40, &theme, 0).len(), 1);
    let block = Node::Block {
        title: Vec::new(),
        footer: None,
        border_style: "MareBorder".into(),
        border: None,
        child: Box::new(list),
    };
    assert_eq!(render_node(&block, 40, &theme, 0).len(), 3);
}

#[test]
fn a_clipped_preview_counts_its_hidden_lines_in_the_right_number() {
    let theme = Theme::default();
    let text = |lines: &[Line]| {
        lines.iter().map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>()).collect::<Vec<_>>()
    };
    let rows = |n: usize| Box::new(Node::Lines((0..n).map(|i| Node::Line(Line::raw(format!("row {i}")))).collect()));
    let one = text(&render_node(&Node::Clip { max: 2, tail: false, omitted: 0, child: rows(3) }, 40, &theme, 0));
    assert_eq!(one.last().unwrap(), "… 1 more line (ctrl+o to expand)");
    let two = text(&render_node(&Node::Clip { max: 2, tail: true, omitted: 0, child: rows(4) }, 40, &theme, 0));
    assert_eq!(two[0], "… 2 more lines (ctrl+o to expand)");
    let bounded = text(&render_node(&Node::Clip { max: 5, tail: false, omitted: 95, child: rows(5) }, 50, &theme, 0));
    assert_eq!(bounded.len(), 6);
    assert_eq!(bounded.last().unwrap(), "… 95 output lines omitted (ctrl+o for details)");
    let both = text(&render_node(&Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) }, 50, &theme, 0));
    assert_eq!(both[2], "… 3 more lines (ctrl+o to expand)");
    assert_eq!(both[3], "… 95 output lines omitted (ctrl+o for details)");

    let rebound = text(&render_node_with_expand_key(
        &Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) },
        50,
        &theme,
        0,
        Some("Ctrl+X"),
    ));
    assert_eq!(rebound[2], "… 3 more lines (Ctrl+X to expand)");
    assert_eq!(rebound[3], "… 95 output lines omitted (Ctrl+X for details)");

    let unbound = text(&render_node_with_expand_key(
        &Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) },
        50,
        &theme,
        0,
        None,
    ));
    assert_eq!(unbound[2], "… 3 more lines");
    assert_eq!(unbound[3], "… 95 output lines omitted");

    let ascii_theme = Theme { icons: "ascii".into(), ..Theme::default() };
    let ascii = text(&render_node_with_expand_key(
        &Node::Clip { max: 2, tail: false, omitted: 95, child: rows(5) },
        50,
        &ascii_theme,
        0,
        Some("Ctrl+X"),
    ));
    assert_eq!(ascii[2], "... 3 more lines (Ctrl+X to expand)");
    assert_eq!(ascii[3], "... 95 output lines omitted (Ctrl+X for details)");
}

#[test]
fn clip_hints_follow_i18n_and_ignore_stale_cache_on_locale_switch() {
    let theme = Theme::default();
    let text = |lines: &[Line]| {
        lines.iter().map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>()).collect::<Vec<_>>()
    };
    let rows = |n: usize| Box::new(Node::Lines((0..n).map(|i| Node::Line(Line::raw(format!("row {i}")))).collect()));
    let node = Node::Clip { max: 2, tail: false, omitted: 5, child: rows(3) };
    let store = mare_shared::i18n::Store::default();
    let tx = store.bind(mare_shared::i18n::CORE_NS);

    let en = text(&render_node_for_block_tr(&node, 60, &theme, 0, Some("Ctrl+O"), 77, Some(tx)));
    assert_eq!(en[2], "… 1 more line (Ctrl+O to expand)");
    assert_eq!(en[3], "… 5 output lines omitted (Ctrl+O for details)");

    let mut dict = std::collections::HashMap::new();
    dict.insert(
        "{ellipsis} {count} more line ({key} to expand)".to_owned(),
        "{ellipsis} MORE_SENTINEL:{count}:{key}".to_owned(),
    );
    dict.insert(
        "{ellipsis} {count} output lines omitted ({key} for details)".to_owned(),
        "{ellipsis} OMIT_SENTINEL:{count}:{key}".to_owned(),
    );
    store.put(1, mare_shared::i18n::CORE_NS, "xx", dict);
    store.set_chain(vec!["xx".to_owned()]);

    let xx = text(&render_node_for_block_tr(&node, 60, &theme, 0, Some("Ctrl+O"), 77, Some(tx)));
    assert_eq!(xx[2], "… MORE_SENTINEL:1:Ctrl+O");
    assert_eq!(xx[3], "… OMIT_SENTINEL:5:Ctrl+O");
}

#[test]
fn diff_fold_enforces_total_budget_preserves_status_and_keeps_generic_clip_strict() {
    let theme = Theme::default();
    let mut items = Vec::new();
    for i in 1..=10 {
        items.push(Node::Line(Line::raw(format!("file_{i:02}.txt"))));
        items.push(Node::Diff {
            old: String::new(),
            new: (1..=5).map(|n| format!("line_{i}_{n}\n")).collect(),
            path: Some(format!("file_{i:02}.txt")),
        });
    }
    // Generic Node::Clip must strictly cap total content lines at `max` (8 content + 1 hint = 9).
    let generic_clipped = render_node_with_expand_key(
        &Node::Clip { max: 8, tail: false, omitted: 0, child: Box::new(Node::Lines(items.clone())) },
        60,
        &theme,
        0,
        Some("Ctrl+X"),
    );
    assert_eq!(generic_clipped.len(), 9, "generic Clip must emit max(8) content lines + 1 hint");
    assert!(generic_clipped.last().unwrap().plain().contains("more lines (Ctrl+X to expand)"));

    // Node::DiffFold shares total diff budget (8 diff rows) and preserves status lines after exhaustion.
    items.push(Node::Line(Line::raw("Deleted legacy.txt")));
    let folded = render_node_with_expand_key(
        &Node::DiffFold { max: 8, child: Box::new(Node::Lines(items)) },
        60,
        &theme,
        0,
        Some("Ctrl+X"),
    );
    let plain: Vec<String> = folded.iter().map(Line::plain).collect();
    let diff_rows = plain
        .iter()
        .filter(|l| !l.starts_with("file_") && !l.starts_with("Deleted ") && !l.contains("more line"))
        .count();
    assert_eq!(diff_rows, 8, "total rendered diff rows across 10 files must stay <= 8: {plain:?}");
    assert!(!plain.iter().any(|l| l == "file_09.txt" || l == "file_10.txt"), "{plain:?}");
    assert!(plain.iter().any(|l| l == "Deleted legacy.txt"), "Deleted status must stay visible: {plain:?}");
    assert!(plain.iter().any(|l| l.contains("more lines (Ctrl+X to expand)")), "{plain:?}");
}

#[test]
fn frames_play_by_the_clock_hold_still_and_sit_in_a_row() {
    let theme = Theme::default();
    let line = |s: &str| Node::Line(Line::raw(s));
    let anim = Node::Frames { frames: vec![line("a"), line("b")], ms: 1_000_000, still: Box::new(line("=")) };
    let row = Node::Row(vec![anim, line(" label"), Node::Lines(vec![line(" tail"), line("dropped")])]);
    let text = |frame| {
        render_node(&row, 40, &theme, frame)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
    };
    // one row; the first line of each child; frame by wall clock (a 1000 s frame: still "a")
    assert_eq!(text(0), ["a label tail"]);
    assert_eq!(text(STATIC_FRAME), ["= label tail"], "reduce_motion: the still frame");
    assert!(cache::node_key(&row, 40).is_none(), "an animation is never cached");
}

#[test]
fn spinner_wall_clock_advances_with_clock_and_keeps_explicit_and_static_deterministic() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static OFFSET_MS: AtomicU64 = AtomicU64::new(0);
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    fn mock_now() -> std::time::Instant {
        *BASE.get_or_init(std::time::Instant::now) + std::time::Duration::from_millis(OFFSET_MS.load(Ordering::Relaxed))
    }

    let theme = Theme::default();
    OFFSET_MS.store(0, Ordering::Relaxed);
    set_clock(mock_now);

    let g0 = spinner_glyph(&theme, WALL_CLOCK_FRAME).to_string();
    assert_eq!(g0, spinner_glyph(&theme, 0));

    // Advance mock clock by 80ms -> WALL_CLOCK_FRAME advances without changing `frame` arg!
    OFFSET_MS.store(80, Ordering::Relaxed);
    let g1 = spinner_glyph(&theme, WALL_CLOCK_FRAME).to_string();
    assert_ne!(g1, g0, "WALL_CLOCK_FRAME must advance after 80ms on animation clock");
    assert_eq!(g1, spinner_glyph(&theme, 1));

    // Explicit snapshot index 0 and STATIC_FRAME stay deterministic regardless of clock.
    assert_eq!(spinner_glyph(&theme, 0), g0);
    assert_eq!(spinner_glyph(&theme, STATIC_FRAME), theme.spinner_glyph(0, true));

    // Restore real clock for subsequent tests on this thread.
    set_clock(std::time::Instant::now);
}

#[test]
fn elapsed_node_composes_in_row_and_respects_clock_and_static_mode() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static OFFSET_MS: AtomicU64 = AtomicU64::new(0);
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    fn mock_now() -> std::time::Instant {
        *BASE.get_or_init(std::time::Instant::now) + std::time::Duration::from_millis(OFFSET_MS.load(Ordering::Relaxed))
    }

    let theme = Theme::default();
    OFFSET_MS.store(0, Ordering::Relaxed);
    set_clock(mock_now);

    let sampled = anim_millis();
    let row = Node::Row(vec![
        Node::Line(Line::raw("worker · ")),
        Node::Elapsed { base_ms: 4_000, sampled_anim_ms: sampled, running: true, style: Style::named("MareDim") },
    ]);
    assert_eq!(render_node(&row, 40, &theme, WALL_CLOCK_FRAME)[0].plain(), "worker · 4s");
    assert!(cache::node_key(&row, 40).is_none(), "running Elapsed must not be cached");

    OFFSET_MS.store(61_000, Ordering::Relaxed);
    assert_eq!(render_node(&row, 40, &theme, WALL_CLOCK_FRAME)[0].plain(), "worker · 1m05s");
    assert_eq!(render_node(&row, 40, &theme, STATIC_FRAME)[0].plain(), "worker · 4s");
    assert_eq!(render_node(&row, 40, &theme, 3)[0].plain(), "worker · 7s");

    let frozen =
        Node::Elapsed { base_ms: 42_000, sampled_anim_ms: sampled, running: false, style: Style::named("MareDim") };
    assert_eq!(render_node(&frozen, 40, &theme, WALL_CLOCK_FRAME)[0].plain(), "42s");
    assert!(cache::node_key(&frozen, 40).is_some(), "frozen Elapsed is cacheable");

    set_clock(std::time::Instant::now);
}

#[test]
fn code_diff_and_unified_nodes_cache_across_repeated_renders_and_invalidate_on_theme_change() {
    let theme = Theme::default();
    let lang = "rs".to_string();
    let code_body =
        (0..120).map(|i| format!("// uniq_731_render_test\nfn item_{i}() -> usize {{ {i} }}\n")).collect::<String>();
    let code = Node::Code { code: code_body.clone(), lang: lang.clone() };
    let diff_old = (0..80).map(|i| format!("// uniq_731\nlet v{i} = {i};\n")).collect::<String>();
    let diff_new = (0..80).map(|i| format!("// uniq_731\nlet v{i} = {};\n", i + 1)).collect::<String>();
    let diff = Node::Diff { old: diff_old.clone(), new: diff_new.clone(), path: Some("lib_731.rs".into()) };
    let unified_src =
        (0..80).map(|i| format!("@@ -{},1 +{},1 @@\n-old_731_{i}\n+new_731_{i}\n", i + 1, i + 1)).collect::<String>();
    let unified = Node::Unified { diff: unified_src.clone(), path: Some("u_731.rs".into()), lines: Some(120) };

    let t0 = std::time::Instant::now();
    let c1 = render_node(&code, 80, &theme, 0);
    let d1 = render_node(&diff, 80, &theme, 0);
    let u1 = render_node(&unified, 80, &theme, 0);
    let cold = t0.elapsed();

    assert_eq!(
        cache::CODE_DIFF.get_or_insert(cache::code_diff_key(0, &(&code_body, &lang), 80, &theme), || {
            panic!("Code render must hit CODE_DIFF cache")
        }),
        c1
    );
    assert_eq!(
        cache::CODE_DIFF.get_or_insert(
            cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &theme),
            || panic!("Diff render must hit CODE_DIFF cache"),
        ),
        d1
    );
    assert_eq!(
        cache::CODE_DIFF.get_or_insert(
            cache::code_diff_key(2, &(&unified_src, Some("u_731.rs"), &Some(120usize)), 80, &theme),
            || panic!("Unified render must hit CODE_DIFF cache"),
        ),
        u1
    );

    let t1 = std::time::Instant::now();
    for _ in 0..20 {
        assert_eq!(render_node(&code, 80, &theme, 0), c1);
        assert_eq!(render_node(&diff, 80, &theme, 0), d1);
        assert_eq!(render_node(&unified, 80, &theme, 0), u1);
    }
    let warm_per_round = t1.elapsed() / 20;
    eprintln!("[#731 cache] cold_3={cold:?} warm_3_avg={warm_per_round:?}");

    // Changing width, icons, or color_mode must miss cleanly and produce width/theme-accurate output.
    let base_diff_key = cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &theme);
    let base_code_key = cache::code_diff_key(0, &(&code_body, &lang), 80, &theme);
    let ascii_theme = Theme { icons: "ascii".into(), ..Default::default() };
    assert_ne!(cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &ascii_theme), base_diff_key);
    let c_narrow = render_node(&code, 16, &theme, 0);
    assert_ne!(c_narrow, c1);

    // Mutating any style consulted by code/diff renderers via `set_style` (without bumping
    // `theme_gen()`) must invalidate `code_diff_key`.
    for slot in [
        "md.code_block",
        "MareCodeBlock",
        "MareText",
        "MareDim",
        "MareMuted",
        "MareAccent",
        "MareDiffAddText",
        "MareDiffDeleteText",
    ] {
        let mut t = Theme::default();
        t.set_style(slot, Style::new().fg(Color::Rgb(0x12, 0x34, 0x56)).bg(Color::Rgb(0x65, 0x43, 0x21)));
        assert_ne!(
            cache::code_diff_key(0, &(&code_body, &lang), 80, &t),
            base_code_key,
            "mutating `{slot}` via set_style must change code_diff_key"
        );
        assert_ne!(
            cache::code_diff_key(1, &(&diff_old, &diff_new, Some("lib_731.rs")), 80, &t),
            base_diff_key,
            "mutating `{slot}` via set_style must change diff cache key"
        );
    }
    let mut add_text_theme = Theme::default();
    add_text_theme.set_style("MareDiffAddText", Style::new().fg(Color::Rgb(0xab, 0xcd, 0xef)));
    assert_ne!(render_node(&diff, 80, &add_text_theme, 0), d1);
}

#[test]
fn code_diff_cache_holds_over_128_diffs_without_evicting_first_entries() {
    let theme = Theme::default();
    let make = |i: usize| Node::Diff {
        old: format!("let a_{i}: usize = {i};\n"),
        new: format!("let a_{i}: usize = {};\n", i + 1),
        path: Some(format!("src/m_{i}.rs")),
    };
    for i in 0..160 {
        let _ = render_node(&make(i), 80, &theme, 0);
    }
    for i in [0usize, 64, 128, 159] {
        let d = make(i);
        let Node::Diff { old, new, path } = &d else { unreachable!() };
        let key = cache::code_diff_key(1, &(old, new, path.as_deref()), 80, &theme);
        let _ = cache::CODE_DIFF.get_or_insert(key, || panic!("diff {i} must stay in CODE_DIFF cache (>128)"));
    }
}

#[test]
fn clip_hints_are_truncated_to_pane_width_and_tail_clip_aligns_logical_lines() {
    let theme = Theme::default();
    // 1. Inside an indent prefix (2 cells) at width 36, clip hint must fit within 34 cells
    //    so total line width <= 36 (no terminal soft-wrap onto column 0).
    let child = Node::Lines((1..=8).map(|i| Node::Line(Line::raw(format!("line {i}")))).collect());
    let clipped = render_node_with_expand_key(
        &Node::Indent {
            first: vec![Span::raw("  ")],
            rest: vec![Span::raw("  ")],
            child: Box::new(Node::Clip { max: 2, tail: false, omitted: 0, child: Box::new(child) }),
        },
        36,
        &theme,
        0,
        Some("Ctrl+O"),
    );
    for l in &clipped {
        assert!(l.width() <= 36, "clipped hint exceeded pane width 36 (w={}): {:?}", l.width(), l.plain());
    }
    let hint_row = clipped.last().unwrap().plain();
    assert!(hint_row.starts_with("  … 6 more lines"), "{clipped:?}");

    // 2. Tail clip keeps whole wrapped logical lines instead of starting mid-logical line.
    let tail_child = Node::Lines(vec![
        Node::Paragraph {
            line: Line::raw("alpha_word_1 alpha_word_2 alpha_word_3 alpha_word_4"),
            indent: vec![],
            hard_wrap: false,
        },
        Node::Line(Line::raw("final row")),
    ]);
    let tail_clipped = render_node_with_expand_key(
        &Node::Clip { max: 2, tail: true, omitted: 0, child: Box::new(tail_child) },
        20,
        &theme,
        0,
        Some("Ctrl+O"),
    );
    let tail_plain: Vec<String> = tail_clipped.iter().map(Line::plain).collect();
    // First paragraph wraps into 3 rows at width 20; skipping whole logical lines leaves only "final row".
    assert!(
        tail_plain.iter().any(|l| l.contains("final row")) && !tail_plain.iter().any(|l| l.contains("alpha_word_4")),
        "tail clip must not start mid-logical line: {tail_plain:?}"
    );
}
