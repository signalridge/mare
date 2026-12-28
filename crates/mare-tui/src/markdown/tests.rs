use super::*;

fn plain(lines: &[Line]) -> Vec<String> {
    lines.iter().map(|l| l.plain()).collect()
}

const DOC: &str = "# Title\n\nSome **bold** and *italic* text with `code` and a [link](https://x.y).\n\n- one\n- two\n  - nested 中文 item that is long enough to wrap around the width\n  - [x] done\n  - [ ] todo\n- three\n\n1. first\n2. second\n\n> quoted text that is fairly long and should wrap nicely in the gutter\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n| 名前 | Value | Note |\n|:--|--:|:-:|\n| 中文 | 12 | ok |\n| b | 3456 | a much longer note cell |\n\n---\n\nEnd ~~struck~~.\n";

#[test]
fn widths_bounded() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    // everything but code lines (never wrapped) stays within the width
    let prose = DOC.replace("```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n", "");
    for w in [8, 20, 33, 40, 80] {
        for l in render_markdown(&prose, w, &t) {
            assert!(l.width() <= w, "width {w}: {:?} ({})", l.plain(), l.width());
        }
    }
}

#[test]
fn structure() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let p = plain(&render_markdown(DOC, 80, &t));
    assert_eq!(p[0], "Title");
    assert!(p.iter().any(|l| l.starts_with("• one")));
    assert!(p.iter().any(|l| l.starts_with("  ◦ nested")));
    assert!(p.iter().any(|l| l.starts_with("  [✓] done")));
    assert!(p.iter().any(|l| l.starts_with("  [ ] todo")));
    assert!(p.iter().any(|l| l.starts_with("2. second")));
    assert!(p.iter().any(|l| l.starts_with("▎ quoted")));
    let label_i = p.iter().position(|l| l.trim() == "rust").expect("rust label row");
    assert_eq!(p[label_i + 1], " fn main() { ");
    assert!(p.iter().any(|l| l.contains("link (https://x.y)")));
    // tight list: no blank between items
    let i = p.iter().position(|l| l.starts_with("• one")).unwrap();
    assert!(p[i + 1].starts_with("• two"));
}

#[test]
fn nested_hanging_indent() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let p = plain(&render_markdown("- outer item\n  - inner item with quite a few words to wrap\n", 20, &t));
    let i = p.iter().position(|l| l.starts_with("  ◦ inner")).unwrap();
    assert!(p[i + 1].starts_with("    "), "{p:?}");
}

#[test]
fn cjk_table() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let p = render_markdown("| 名前 | v |\n|--|--|\n| 中文中文 | 1 |\n", 40, &t);
    let rows: Vec<String> = plain(&p);
    // columns aligned: the second column starts at the same cell on every content row
    let col = |s: &str| str_width(s.trim_end().rsplit_once("  ").map(|(a, _)| a).unwrap_or(""));
    assert_eq!(col(&rows[0]), col(&rows[2]));
    assert!(rows[1].starts_with('━'));
    // narrow width: table shrinks and wraps
    for l in render_markdown("| aaaaaaaaaa | bbbbbbbbbbbb |\n|--|--|\n| 中文中文中文 | x |\n", 12, &t) {
        assert!(l.width() <= 12);
    }
}

#[test]
fn unclosed_fence_is_code() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let p = plain(&render_markdown("intro\n\n```python\ndef f():\n\n    return 1\n", 40, &t));
    // still streaming: the card's label says so on its own row above the code
    let label_i = p.iter().position(|l| l.trim() == "python ⋯").expect("streaming python label row");
    assert_eq!(p[label_i + 1], " def f(): ");
    assert!(p.iter().any(|l| l == "     return 1 "));
    assert_eq!(stable_split("intro\n\n```python\ndef f():\n\n    return 1\n"), "intro\n\n".len());
}

#[test]
fn streaming_render_from_is_the_tail_of_render() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let mut sm = StreamingMarkdown::new();
    let mut reference = StreamingMarkdown::new();
    for (i, ch) in DOC.char_indices() {
        let mut b = [0u8; 4];
        sm.push(ch.encode_utf8(&mut b));
        reference.push(ch.encode_utf8(&mut b));
        if i % 7 != 0 {
            continue;
        }
        let full = plain(&reference.render(40, &t));
        assert_eq!(full, plain(&render_markdown_stream_ref(&DOC[..i + ch.len_utf8()], 40, &t)));
        for skip in [0, 1, 3, full.len().saturating_sub(1), full.len(), full.len() + 2] {
            let want: Vec<String> = full.iter().skip(skip).cloned().collect();
            assert_eq!(plain(&sm.render_from(40, &t, skip)), want, "at {i}, skip {skip}");
        }
    }
}

/// What a from-scratch streaming render shows for `src` (no incremental state).
fn render_markdown_stream_ref(src: &str, w: usize, t: &Theme) -> Vec<Line> {
    let mut sm = StreamingMarkdown::new();
    sm.push(src);
    sm.render(w, t)
}

#[test]
fn streaming_matches_full_and_prefix_stable() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let mut s = StreamingMarkdown::new();
    let mut last_stable = 0;
    let mut prev_split_lines: Vec<String> = vec![];
    for (i, ch) in DOC.char_indices() {
        s.push(&DOC[i..i + ch.len_utf8()]);
        let r = plain(&s.render(40, &t));
        let split = stable_split(s.text());
        assert!(split >= last_stable);
        if split > 0 {
            let pre = plain(&render_markdown(&DOC[..split], 40, &t));
            assert_eq!(&r[..pre.len()], &pre[..]);
            // previously stable lines never change
            assert_eq!(&r[..prev_split_lines.len()], &prev_split_lines[..]);
            prev_split_lines = pre;
        }
        last_stable = split;
    }
    assert_eq!(plain(&s.render(40, &t)), plain(&render_markdown(DOC, 40, &t)));
}

#[test]
fn footnotes_are_collected_at_the_end_while_streaming_too() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let doc = "Claim[^1] and more[^n].\n\n[^1]: first note.\n\nMiddle paragraph.\n\n[^n]: second note.\n\n```\nraw [^1] stays\n```\n\nLast words.\n";
    let full = plain(&render_markdown(doc, 40, &t));
    assert_eq!(full[0], "Claim[1] and more[n].");
    let tail: Vec<&str> = full.iter().rev().take(3).rev().map(String::as_str).collect();
    assert_eq!(tail, ["[1] first note.", "", "[n] second note."], "{full:#?}");
    assert!(full.iter().any(|l| l.contains("raw [^1] stays")), "code is left alone: {full:#?}");
    let last_words = full.iter().position(|l| l == "Last words.").unwrap();
    assert!(last_words < full.len() - 3);
    // the reference is dim like a resolved one even when its block is rendered on its own
    let alone = render_markdown("Claim[^1] here.\n", 40, &t);
    assert_eq!(alone[0].plain(), "Claim[1] here.");
    assert!(alone[0].spans.iter().any(|s| s.text == "[1]" && s.style == t.style("md.footnote")));
    // streaming: the notes stay below the growing tail and the result matches the full render
    let mut s = StreamingMarkdown::new();
    for (i, ch) in doc.char_indices() {
        s.push(&doc[i..i + ch.len_utf8()]);
        let r = plain(&s.render(40, &t));
        if r.iter().any(|l| l.starts_with("[n] ")) {
            assert!(r.last().unwrap().starts_with("[n] "), "{r:#?}");
        }
        assert_eq!(s.rows_for(s.stable_src(), 40, &t), s.stable_lines());
    }
    assert_eq!(plain(&s.render(40, &t)), full);
}

#[test]
fn unchanged_stream_frame_cache_tracks_content_width_and_theme() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut theme = Theme::default();
    let mut sm = StreamingMarkdown::new();
    sm.set_text("A paragraph.\n\n```rust\nlet one = 1;\n");
    let check = |sm: &mut StreamingMarkdown, width, theme: &Theme| {
        let mut fresh = StreamingMarkdown::new();
        fresh.set_text(sm.text());
        let expected = fresh.render(width, theme);
        assert_eq!(sm.render(width, theme), expected);
        assert_eq!(sm.render(width, theme), expected);
        for skip in [0, 1, expected.len() / 2, expected.len(), expected.len() + 1] {
            assert_eq!(sm.render_from(width, theme, skip), expected.iter().skip(skip).cloned().collect::<Vec<_>>());
        }
    };
    check(&mut sm, 40, &theme);
    sm.set_text("A paragraph.\n\n```rust\nlet two = 2;\n"); // same byte length
    check(&mut sm, 40, &theme);
    sm.push("let more = 3;\n");
    check(&mut sm, 24, &theme);
    theme.md.code_line_numbers = true; // direct caller change, no global generation bump
    check(&mut sm, 24, &theme);
    mare_shared::style::theme_changed();
    check(&mut sm, 24, &theme);
    sm.drop_cache();
    check(&mut sm, 24, &theme);
}

#[test]
fn incremental_code_highlighting_matches_fresh_streams() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut theme = Theme::default();
    theme.md.code_line_numbers = true;
    for doc in [
        "intro\n\n```rust\n/* multi\nline */\nlet s = \"héllo\\nworld\";\n\tlet x = 1;\n```\n",
        "> ```python\n> def greet():\n>     return 'hi'\n> ```\n",
        "```diff\n-old\n+new\n```\n",
        "```unknown-language-xyz\nhello\r\nworld\r\n```\n",
    ] {
        let mut streamed = StreamingMarkdown::new();
        for (i, ch) in doc.char_indices() {
            streamed.push(&doc[i..i + ch.len_utf8()]);
            let mut fresh = StreamingMarkdown::new();
            fresh.set_text(streamed.text());
            for width in [23, 70] {
                assert_eq!(streamed.render(width, &theme), fresh.render(width, &theme), "at {i} in {doc:?}");
            }
        }
        streamed.set_text("```rust\nlet x = 1;\nlet z = 3;");
        let _ = streamed.render(40, &theme);
        streamed.set_text("```rust\nlet y = 2;\nlet z = 3;");
        let mut fresh = StreamingMarkdown::new();
        fresh.set_text(streamed.text());
        assert_eq!(streamed.render(40, &theme), fresh.render(40, &theme), "same-length replacement");
    }
}

#[test]
fn incremental_code_styles_match_the_full_renderer_at_every_character() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut dark = Theme::default();
    dark.md.code_line_numbers = true;
    let mut light = dark.clone();
    light.set_style("md.code_block", Style::new().bg(Color::Rgb(240, 240, 240)));
    let doc = "```rust\n/* multi\nline */\nlet s = \"héllo\\nworld\";\r\n\tlet x = 1;\n```\n";
    for theme in [&dark, &light] {
        let mut sm = StreamingMarkdown::new();
        for (i, ch) in doc.char_indices() {
            let text = &doc[i..i + ch.len_utf8()];
            sm.push(text);
            assert_eq!(sm.render(40, theme), render_markdown(sm.text(), 40, theme), "at {i}");
        }
    }
}

#[test]
fn presented_fences_keep_source_and_nested_parser_frames() {
    use mare_shared::ui::Node;
    let source =
        "> intro\n>\n> ```diagram\n> x\n> ```\n\n- item\n\n  ~~~diagram\n  x\n  ~~~\n\n```rust\nfn untouched() {}\n```";
    let t = Theme::default();
    let fences = mare_shared::markdown::fences(source);
    let blocks = fences[..2].iter().map(|b| (b.start, Node::Line(Line::raw("PICTURE")))).collect();
    let lines = plain(&render_presented(source, 40, &t, &blocks, 0));
    assert_eq!(lines.iter().filter(|l| l.contains("PICTURE")).count(), 2);
    assert!(lines.iter().any(|l| l.contains("▎ PICTURE")), "{lines:?}");
    assert!(lines.iter().any(|l| l == "  PICTURE"), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("fn untouched()")));
    assert_eq!(
        plain(&render_presented(source, 40, &t, &std::collections::BTreeMap::new(), 0)),
        plain(&render_markdown(source, 40, &t))
    );
}

#[test]
fn unavailable_artifacts_keep_complete_source_instead_of_image_placeholder() {
    use mare_shared::ui::Node;
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let protocol = crate::image::protocol();
    crate::image::set_protocol(crate::image::Protocol::None);
    let source = "```diagram\nfirst\nsecond\n```";
    let blocks = [(
        0,
        Node::Lines(vec![Node::Image {
            resource: None,
            fallback: None,
            image_id: 1,
            path: None,
            bytes: Some(std::sync::Arc::from(&b"bad image"[..])),
            max_rows: 16,
            max_cols: 80,
        }]),
    )]
    .into();
    let lines = plain(&render_presented(source, 40, &Theme::default(), &blocks, 0));
    crate::image::set_protocol(protocol);
    assert!(lines.iter().any(|line| line.contains("first")));
    assert!(lines.iter().any(|line| line.contains("second")));
    assert!(!lines.iter().any(|line| line.contains("[image:")));
}

#[test]
fn open_fence_1000_line_streaming_matches_full_render_across_digits_resize_and_close() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut theme = Theme::default();
    theme.md.code_line_numbers = true;
    let mut sm = StreamingMarkdown::new();
    let intro = "Intro paragraph with footnote[^1].\n\n[^1]: note stays below.\n\n```rust\n";
    sm.push(intro);
    assert_eq!(sm.render(48, &theme), render_markdown(sm.text(), 48, &theme));
    for i in 1..=1005 {
        let line = format!("let v{i} = {i};\n");
        sm.push(&line);
        // Verify every step around 1..12, 97..103 (99->100 digits), 998..1002 (999->1000), and checkpoints.
        let check = i <= 12 || (97..=103).contains(&i) || (998..=1002).contains(&i) || i % 200 == 0;
        if check {
            let width = match i {
                100 => 32,
                500 => 64,
                _ => 48,
            };
            let full = render_markdown(sm.text(), width, &theme);
            assert_eq!(sm.render(width, &theme), full, "mismatch at line {i} width {width}");
            for skip in [0, 2, full.len() / 2, full.len().saturating_sub(2), full.len() + 1] {
                let want: Vec<Line> = full.iter().skip(skip).cloned().collect();
                assert_eq!(sm.render_from(width, &theme, skip), want, "skip {skip} at line {i}");
            }
        }
    }
    // Split closing fence across deltas, then trailing paragraph.
    sm.push("``");
    assert_eq!(sm.render(48, &theme), render_markdown(sm.text(), 48, &theme));
    sm.push("`\n\nAfter fence.\n");
    assert_eq!(sm.render(48, &theme), render_markdown(sm.text(), 48, &theme));
}

#[test]
fn consecutive_same_language_open_fences_in_one_update_do_not_reuse_stale_offsets_or_panic_on_utf8() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let theme = Theme::default();
    let mut sm = StreamingMarkdown::new();
    sm.push("```rust\nlet first_short = 1;\n");
    assert_eq!(sm.render(60, &theme), render_markdown(sm.text(), 60, &theme));
    // Close first fence and immediately open a longer second rust fence containing multibyte UTF-8 in one update.
    sm.push("let first_second_line = 2;\n```\n\n```rust\nlet emoji = \"🦀日本語\";\nlet tail = \"ééé\";\n");
    assert_eq!(sm.render(60, &theme), render_markdown(sm.text(), 60, &theme));
    // Append more UTF-8 lines where the old completed byte offset would have landed inside a codepoint.
    sm.push("let more = \"αβγ\";\n");
    assert_eq!(sm.render(60, &theme), render_markdown(sm.text(), 60, &theme));
}

#[test]
fn open_fence_info_with_escapes_or_entities_matches_full_render() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let theme = Theme::default();
    for info in ["r\\ust", "r&#117;st"] {
        let mut sm = StreamingMarkdown::new();
        sm.push(&format!("```{info}\nlet x = 1;\n"));
        assert_eq!(sm.render(48, &theme), render_markdown(sm.text(), 48, &theme), "{info} open");
        sm.push("let y = 2;\n```\n");
        assert_eq!(sm.render(48, &theme), render_markdown(sm.text(), 48, &theme), "{info} close");
    }
}

#[test]
fn fenced_code_renders_nerd_font_language_icons_and_clean_fallbacks() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let src = "```Rust\nfn main() {}\n```\n\n```unknownlang\nhello\n```\n";

    // Nerd Font mode: known language gets its Nerd Font icon; unknown language stays plain text.
    assert_eq!(mare_shared::style::width_method(), mare_shared::style::WidthMethod::Unicode);
    assert_eq!(mare_shared::style::str_width(" \u{e7a8} Rust "), 8);
    let mut nerd = Theme { icons: "nerd".into(), ..Theme::default() };
    let nerd_lines = render_markdown(src, 48, &nerd);
    let nerd_plain = plain(&nerd_lines);
    let rust_label_row = nerd_lines.iter().find(|l| l.plain().ends_with("\u{e7a8} Rust ")).expect("rust label row");
    assert_eq!(rust_label_row.width(), 48, "nerd label row must align to card width: {:?}", rust_label_row.plain());
    assert_eq!(
        mare_shared::style::str_width(&rust_label_row.plain()),
        48,
        "Unicode width of nerd label row must equal 48: {:?}",
        rust_label_row.plain()
    );
    let rust_row = nerd_lines.iter().find(|l| l.plain().contains("fn main()")).expect("rust code line");
    assert!(!rust_row.plain().contains("Rust"), "code row must stay clean of label: {:?}", rust_row.plain());
    let unknown_label = nerd_plain.iter().find(|l| l.ends_with(" unknownlang ")).expect("unknown label row");
    assert_eq!(mare_shared::style::str_width(unknown_label), 48);
    let unknown_row = nerd_plain.iter().find(|l| l.contains("hello")).expect("unknown code line");
    assert!(!unknown_row.contains("unknownlang"), "{unknown_row:?}");

    // Streaming open fence in Nerd Font mode includes both language icon and streaming glyph.
    let mut sm = StreamingMarkdown::new();
    sm.push("```python\ndef f():\n");
    let stream_lines = sm.render(48, &nerd);
    assert_eq!(stream_lines, render_markdown(sm.text(), 48, &nerd));
    assert!(
        stream_lines.iter().any(|l| l.plain().ends_with("\u{e73c} python ⋯ ") && l.width() == 48),
        "{:?}",
        plain(&stream_lines)
    );

    // ASCII and Unicode fallback modes omit Nerd Font glyphs cleanly.
    nerd.icons = "ascii".into();
    let ascii_plain = plain(&render_markdown(src, 48, &nerd));
    assert!(ascii_plain.iter().all(|l| l.is_ascii()), "ascii fallback must stay strictly ASCII: {ascii_plain:?}");
    assert!(ascii_plain.iter().any(|l| l.ends_with(" Rust ")), "{ascii_plain:?}");

    let unicode = Theme::default();
    let unicode_plain = plain(&render_markdown(src, 48, &unicode));
    assert!(unicode_plain.iter().any(|l| l.ends_with(" Rust ") && !l.contains('\u{e7a8}')), "{unicode_plain:?}");

    // Ambiwidth=double accounts for PUA display width without shifting/overflowing layout.
    nerd.icons = "nerd".into();
    set_ambiwidth_double(true);
    let wide_lines = render_markdown("```rust\nx\n```\n", 48, &nerd);
    let wide_label = wide_lines.iter().find(|l| l.plain().ends_with("rust ")).unwrap();
    let wide_w = wide_label.width();
    set_ambiwidth_double(false);
    assert_eq!(
        wide_w,
        48,
        "ambiwidth=double width accounting must match card width (got {}): {:?}",
        wide_w,
        wide_label.plain()
    );

    // Narrow width keeps header label row bounded to available width.
    for l in render_markdown("```typescript\nconst a = 1;\n```\n", 8, &nerd) {
        if !l.plain().contains("const a") {
            assert!(l.width() <= 8, "header/edge overflowed narrow width: {:?} ({})", l.plain(), l.width());
        }
    }
}

#[test]
fn backtick_in_info_string_and_quoted_fences_follow_commonmark() {
    // CommonMark §4.5: backtick fence info string cannot contain backticks (inline code span).
    let src = "```foo`bar\n\nNext para\n";
    assert_eq!(stable_split(src), "```foo`bar\n\n".len());

    // Blockquote-quoted closed code fence must not show streaming `⋯` indicator.
    let quoted = "> ```rust\n> let x = 1;\n> ```\n";
    let t = Theme::default();
    let lines = plain(&render_markdown(quoted, 50, &t));
    assert!(!lines.iter().any(|l| l.contains("⋯")), "closed quoted fence marked open: {lines:?}");
}

fn extract_osc8_ids(ansi: &str, expected_url: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for part in ansi.split("\x1b]8;").skip(1) {
        let Some((params, rest)) = part.split_once(';') else { continue };
        let url_end = rest.find("\x1b\\").or_else(|| rest.find('\x07'));
        let Some(url_end) = url_end else { continue };
        if &rest[..url_end] == expected_url {
            let id = params.strip_prefix("id=").expect("OSC 8 open must include id= parameter");
            assert!(!id.is_empty(), "OSC 8 id= parameter must be non-empty in {part:?}");
            ids.push(id.to_string());
        }
    }
    ids
}

#[test]
fn repro_177_osc8_hyperlinks_preserve_identity_across_wraps_and_repeated_urls() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut t = Theme::default();
    t.md.osc8 = true;
    let wrapped =
        render_markdown("[a very long link label that wraps across two lines](https://example.com/doc)", 24, &t);
    let mut wrapped_ids = Vec::new();
    for line in &wrapped {
        let ansi = mare_shared::style::line_to_ansi(line, 24, mare_shared::style::ColorMode::TrueColor);
        wrapped_ids.extend(extract_osc8_ids(&ansi, "https://example.com/doc"));
    }
    assert!(wrapped_ids.len() >= 2, "expected wrapped link fragments, got {wrapped_ids:?}");
    assert!(wrapped_ids.iter().all(|id| id == &wrapped_ids[0]), "wrapped runs must share id: {wrapped_ids:?}");

    let repeated = render_markdown("[first](https://example.com/doc) and [second](https://example.com/doc)", 80, &t);
    let ansi = mare_shared::style::line_to_ansi(&repeated[0], 80, mare_shared::style::ColorMode::TrueColor);
    let rep_ids = extract_osc8_ids(&ansi, "https://example.com/doc");
    assert_eq!(rep_ids.len(), 2, "expected two separate link opens in {ansi:?}");
    assert_ne!(rep_ids[0], rep_ids[1], "separate links to same URL must have distinct OSC 8 ids: {rep_ids:?}");

    // Two separate static Markdown blocks/render calls with identical offset & URL get distinct ids.
    let doc_a = render_markdown("[doc](https://example.com/doc)", 80, &t);
    let doc_b = render_markdown("[doc](https://example.com/doc)", 80, &t);
    let id_a = extract_osc8_ids(
        &mare_shared::style::line_to_ansi(&doc_a[0], 80, mare_shared::style::ColorMode::TrueColor),
        "https://example.com/doc",
    );
    let id_b = extract_osc8_ids(
        &mare_shared::style::line_to_ansi(&doc_b[0], 80, mare_shared::style::ColorMode::TrueColor),
        "https://example.com/doc",
    );
    assert_eq!(id_a.len(), 1);
    assert_eq!(id_b.len(), 1);
    assert_ne!(id_a, id_b, "separate static markdown docs must not share OSC 8 ids");

    // Two separate presentation blocks (`render_presented`) get distinct ids too.
    let empty_blocks = std::collections::BTreeMap::new();
    let pres_a = render_presented("[doc](https://example.com/doc)", 80, &t, &empty_blocks, 0);
    let pres_b = render_presented("[doc](https://example.com/doc)", 80, &t, &empty_blocks, 0);
    let pid_a = extract_osc8_ids(
        &mare_shared::style::line_to_ansi(&pres_a[0], 80, mare_shared::style::ColorMode::TrueColor),
        "https://example.com/doc",
    );
    let pid_b = extract_osc8_ids(
        &mare_shared::style::line_to_ansi(&pres_b[0], 80, mare_shared::style::ColorMode::TrueColor),
        "https://example.com/doc",
    );
    assert_ne!(pid_a, pid_b, "separate presented markdown blocks must not share OSC 8 ids");

    // Block-scoped rendering (`render_node_for_block`) gives distinct ids per block_id while
    // keeping cached redraws of the same block identical.
    let node_md = mare_shared::ui::Node::markdown("[doc](https://example.com/doc)");
    let b1_first = crate::render::render_node_for_block(&node_md, 80, &t, 0, None, 101);
    let b1_cached = crate::render::render_node_for_block(&node_md, 80, &t, 0, None, 101);
    let b2_first = crate::render::render_node_for_block(&node_md, 80, &t, 0, None, 202);
    let b1_id = extract_osc8_ids(
        &mare_shared::style::line_to_ansi(&b1_first[0], 80, mare_shared::style::ColorMode::TrueColor),
        "https://example.com/doc",
    );
    let b1_cached_id = extract_osc8_ids(
        &mare_shared::style::line_to_ansi(&b1_cached[0], 80, mare_shared::style::ColorMode::TrueColor),
        "https://example.com/doc",
    );
    let b2_id = extract_osc8_ids(
        &mare_shared::style::line_to_ansi(&b2_first[0], 80, mare_shared::style::ColorMode::TrueColor),
        "https://example.com/doc",
    );
    assert_eq!(b1_id, b1_cached_id, "cached block redraw must preserve OSC 8 id");
    assert_ne!(b1_id, b2_id, "distinct transcript blocks must get distinct OSC 8 ids");

    // Composite multi-child container (`Node::Lines([Node::Clip(Markdown), Markdown])`):
    // child 0 and child 1 get distinct OSC 8 ids, and a second render hitting `PREVIEW` cache
    // preserves both child 0 and child 1's exact ids.
    let shared_md = mare_shared::ui::Node::markdown("[doc](https://example.com/doc)");
    let composite = mare_shared::ui::Node::Lines(vec![
        mare_shared::ui::Node::Clip { max: 5, tail: false, omitted: 0, child: Box::new(shared_md.clone()) },
        shared_md,
    ]);
    let render_composite = |n: &mare_shared::ui::Node| -> (String, String) {
        let out = crate::render::render_node_for_block(n, 80, &t, 0, None, 303);
        let id0 = extract_osc8_ids(
            &mare_shared::style::line_to_ansi(&out[0], 80, mare_shared::style::ColorMode::TrueColor),
            "https://example.com/doc",
        );
        let id1 = extract_osc8_ids(
            &mare_shared::style::line_to_ansi(out.last().unwrap(), 80, mare_shared::style::ColorMode::TrueColor),
            "https://example.com/doc",
        );
        assert_eq!(id0.len(), 1);
        assert_eq!(id1.len(), 1);
        (id0.into_iter().next().unwrap(), id1.into_iter().next().unwrap())
    };
    let (miss_id0, miss_id1) = render_composite(&composite);
    let (hit_id0, hit_id1) = render_composite(&composite);
    assert_ne!(miss_id0, miss_id1, "child 0 (clipped) and child 1 must get distinct OSC 8 ids");
    assert_eq!((&miss_id0, &miss_id1), (&hit_id0, &hit_id1), "PREVIEW cache hit must keep sibling ids identical");

    // Streaming: include an actual Markdown image (`![img](missing.png)`) so `has_images` is true
    // and the `image::measure_only()` fallback path executes; the link id stays stable across
    // streaming appends and image-layout switches, while distinct messages get distinct ids.
    let mut sm1 = StreamingMarkdown::new();
    sm1.push("See [doc](https://example.com/doc) and ![img](missing.png) ");
    let first_lines = sm1.render(80, &t);
    let layout_lines = {
        let _measure = crate::image::measure_only();
        assert!(crate::image::layout_pass_active());
        sm1.render(80, &t)
    };
    sm1.push("and more trailing text");
    let second_lines = sm1.render(80, &t);
    let extract_single = |lines: &[Line]| -> String {
        let mut ids = Vec::new();
        for l in lines {
            let a = mare_shared::style::line_to_ansi(l, 80, mare_shared::style::ColorMode::TrueColor);
            ids.extend(extract_osc8_ids(&a, "https://example.com/doc"));
        }
        assert_eq!(ids.len(), 1, "expected single OSC 8 open for doc in {lines:?}");
        ids.into_iter().next().unwrap()
    };
    let stream_id = extract_single(&first_lines);
    assert_eq!(stream_id, extract_single(&layout_lines), "image-layout switch must preserve OSC 8 id");
    assert_eq!(stream_id, extract_single(&second_lines), "streaming append must preserve OSC 8 id");

    let mut sm2 = StreamingMarkdown::new();
    sm2.push("See [doc](https://example.com/doc) and ![img](missing.png)");
    let other_msg = sm2.render(80, &t);
    assert_ne!(stream_id, extract_single(&other_msg));
}

#[test]
fn repro_178_markdown_inline_tabs_expand_to_spaces_matching_layout_width() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let body = render_markdown("alpha\tbeta", 80, &t);
    assert!(!body[0].plain().contains('\t'), "literal tab survived into span: {:?}", body[0].plain());
    assert_eq!(body[0].plain(), "alpha   beta");

    let code = render_markdown("`alpha\tbeta`", 80, &t);
    assert!(!code[0].plain().contains('\t'), "literal tab survived in inline code: {:?}", code[0].plain());
    assert_eq!(code[0].plain(), " alpha  beta ");

    let styled = render_markdown("**a**\t*b*", 80, &t);
    assert_eq!(styled[0].plain(), "a   b");

    // Table cell tab expansion + wrapping width match ANSI output.
    let tbl = render_markdown("| c |\n|---|\n| x\ty |\n", 40, &t);
    assert!(tbl.iter().any(|l| l.plain().contains("x   y")), "{tbl:?}");

    // Non-tab control characters do not advance tab stops and stay filtered in line_to_ansi.
    let mut line = Line::raw("a\x07\tb");
    mare_shared::style::expand_line_tabs(&mut line);
    assert_eq!(line.plain(), "a\x07   b");
    let ansi = mare_shared::style::line_to_ansi(&line, 40, mare_shared::style::ColorMode::TrueColor);
    assert!(!ansi.contains('\x07') && ansi.contains("a   b"), "{ansi:?}");
}

#[test]
fn repro_228_code_card_decorations_stay_out_of_copyable_text() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let lines = render_markdown("```rust\nlet x = 1;\nlet y = 2;\n```\n", 60, &t);
    let label_idx = lines.iter().position(|l| l.plain().trim() == "rust").expect("separate language label row");
    let code_rows: Vec<&Line> = lines.iter().filter(|l| l.plain().contains("let ")).collect();
    assert_eq!(code_rows.len(), 2);
    assert!(lines[label_idx + 1].plain().contains("let x = 1;"));
    assert!(
        !code_rows[0].plain().contains("rust"),
        "first code row must not append language label inline into copyable text: {:?}",
        code_rows[0].plain()
    );

    let diff_lines = crate::diff::render_diff("let a = 1;\n", "let a = 2;\n", Some("src/lib.rs"), 60, &t);
    let diff_row =
        diff_lines.iter().find(|l| l.fill_bg.is_some() && l.plain().contains("let a = 2")).expect("diff row");

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }
    let has_ech = |ansi: &str| {
        ansi.split("\x1b[").skip(1).any(|rest| {
            let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            digits_end > 0 && rest.as_bytes().get(digits_end) == Some(&b'X')
        })
    };

    // Supported terminal (`Ghostty` or terminfo `linux`/`xterm-256color`): uses ECH (`CSI n X`)
    // instead of selectable trailing space padding on both code cards and diff blocks.
    let supported =
        crate::termcaps::supports_bce_ech(&env(&[("GHOSTTY_RESOURCES_DIR", "/x"), ("TERM", "xterm-ghostty")]));
    assert!(supported);
    let code_ech = mare_shared::style::line_to_ansi_with_bce(
        code_rows[1],
        60,
        mare_shared::style::ColorMode::TrueColor,
        supported,
    );
    assert!(!code_ech.contains("          "), "fill_bg row must not emit trailing literal space padding: {code_ech:?}");
    assert!(code_ech.contains("\x1b[48X"), "expected ECH background erase for remaining 48 columns: {code_ech:?}");
    let diff_ech =
        mare_shared::style::line_to_ansi_with_bce(diff_row, 60, mare_shared::style::ColorMode::TrueColor, supported);
    assert!(!diff_ech.contains("          "), "diff fill_bg row must not emit trailing spaces: {diff_ech:?}");
    assert!(has_ech(&diff_ech), "expected ECH on diff row: {diff_ech:?}");

    // Unsupported (`TMUX`, `Apple_Terminal`, `dumb`) and unknown (`unknown-term` / unset `TERM`)
    // conservatively report `false` and fall back to literal space padding on both code cards and diffs.
    for case in [
        &[("GHOSTTY_RESOURCES_DIR", "/x"), ("TMUX", "/tmp/x")][..],
        &[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-256color")][..],
        &[("TERM", "dumb")][..],
        &[("TERM", "unknown-custom-term")][..],
        &[][..],
    ] {
        let cap = crate::termcaps::supports_bce_ech(&env(case));
        assert!(!cap, "expected false for {case:?}");
        let code_fb =
            mare_shared::style::line_to_ansi_with_bce(code_rows[1], 60, mare_shared::style::ColorMode::TrueColor, cap);
        assert!(!code_fb.contains("\x1b[48X") && code_fb.contains(&" ".repeat(48)), "{code_fb:?}");
        let diff_fb =
            mare_shared::style::line_to_ansi_with_bce(diff_row, 60, mare_shared::style::ColorMode::TrueColor, cap);
        assert!(!has_ech(&diff_fb), "unexpected ECH on diff fallback: {diff_fb:?}");
        assert!(diff_fb.contains(&" ".repeat(20)), "expected space fill fallback on diff row: {diff_fb:?}");
    }
}

#[test]
fn repro_253_remote_image_empty_alt_shows_destination() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut t = Theme::default();
    let lines = render_markdown("![](https://example.com/diagram.png)", 80, &t);
    assert_eq!(lines[0].plain(), "[image: https://example.com/diagram.png]");

    let ws_alt = render_markdown("![   ](https://example.com/diagram.png)", 80, &t);
    assert!(ws_alt[0].plain().contains("https://example.com/diagram.png"), "{ws_alt:?}");

    let non_empty = render_markdown("![diagram](https://example.com/diagram.png)", 80, &t);
    assert_eq!(non_empty[0].plain(), "[image: diagram]");

    // Local relative image paths keep their existing placeholder display even with empty alt text.
    let local_missing = render_markdown("![](assets/missing.png)", 80, &t);
    assert_eq!(local_missing[0].plain(), "[image: ]");

    // Non-http remote scheme shows the destination as plain text without turning it into an OSC 8 link.
    let non_http = render_markdown("![](ftp://files.example.com/diagram.png)", 80, &t);
    assert_eq!(non_http[0].plain(), "[image: ftp://files.example.com/diagram.png]");
    t.md.osc8 = true;
    let non_http_osc8 = render_markdown("![](ftp://files.example.com/diagram.png)", 80, &t);
    assert!(non_http_osc8[0].spans.iter().all(|s| s.style.link == 0), "non-http(s) URL must not get OSC 8 link");

    let safe_osc8 = render_markdown("![](https://example.com/diagram.png)", 80, &t);
    assert_eq!(safe_osc8[0].plain(), "[image: https://example.com/diagram.png]");
    assert!(safe_osc8[0].spans.iter().any(|s| s.text == "https://example.com/diagram.png" && s.style.link != 0));
}

#[test]
fn streaming_long_unfinished_paragraph_and_continuation_blocks_match_full_render() {
    let theme = Theme::default();

    // 1. Single long unfinished paragraph (no `\n\n` breaks): ~16 KiB streamed in 64-byte tokens.
    let mut para = String::with_capacity(18_000);
    for i in 0..450 {
        use std::fmt::Write;
        let _ = write!(para, "word{i:03} beta gamma **bold{i}** `code{i}` ");
    }
    let mut sm_para = super::StreamingMarkdown::new();
    let t0 = std::time::Instant::now();
    let mut last_rendered = Vec::new();
    for chunk in para.as_bytes().chunks(64) {
        sm_para.push(std::str::from_utf8(chunk).unwrap());
        last_rendered = sm_para.render(80, &theme);
    }
    let dt_para = t0.elapsed();
    assert_eq!(
        last_rendered,
        render_markdown(&para, 80, &theme),
        "unfinished long paragraph must match render_markdown"
    );

    // 2. Long continuation block (200-item tight/loose list without blank-line splits before item 1):
    let mut list_src = String::new();
    for i in 0..200 {
        use std::fmt::Write;
        let _ = writeln!(list_src, "- list item {i:03} with some extra prose and `inline_{i}` token");
    }
    let mut sm_list = super::StreamingMarkdown::new();
    let t1 = std::time::Instant::now();
    for line in list_src.split_inclusive('\n') {
        sm_list.push(line);
        last_rendered = sm_list.render(80, &theme);
    }
    let dt_list = t1.elapsed();
    assert_eq!(
        last_rendered,
        render_markdown(&list_src, 80, &theme),
        "long continuation list must match render_markdown"
    );
    eprintln!("[#720 perf] unfinished_para_16kb={dt_para:?}, continuation_list_200={dt_list:?}");

    // 3. Adversarial transitions must invalidate OpenParagraph / OpenList cleanly:
    // (a) Setext underline arriving after >2KB of plain prose converts entire paragraph to Heading.
    let mut setext = "prose token ".repeat(180);
    let mut sm_setext = super::StreamingMarkdown::new();
    for chunk in setext.as_bytes().chunks(64) {
        sm_setext.push(std::str::from_utf8(chunk).unwrap());
        let _ = sm_setext.render(80, &theme);
    }
    setext.push_str("\n===\n");
    sm_setext.push("\n===\n");
    assert_eq!(
        sm_setext.render(80, &theme),
        render_markdown(&setext, 80, &theme),
        "late setext underline must match full render"
    );

    // (b) Blank line arriving after tight bullet items converts tight list to loose list.
    let mut loose = (0..30).map(|i| format!("- tight item {i}\n")).collect::<String>();
    let mut sm_loose = super::StreamingMarkdown::new();
    for line in loose.split_inclusive('\n') {
        sm_loose.push(line);
        let _ = sm_loose.render(80, &theme);
    }
    loose.push_str("\n- loose item after blank line\n");
    sm_loose.push("\n- loose item after blank line\n");
    assert_eq!(
        sm_loose.render(80, &theme),
        render_markdown(&loose, 80, &theme),
        "tight->loose list transition must match full render"
    );
}

#[test]
fn streaming_markdown_handles_set_text_prefix_list_switches_and_safe_cut_context() {
    let theme = Theme::default();

    // 1. `set_text` preserving a cached prefix (`split > 0`) + replacing the tail with a
    // single-line >=256-byte bullet item (no `\n` after `split`) and single-line >=256-byte para.
    let mut sm_set = super::StreamingMarkdown::new();
    let initial = "intro\n\nsecond\n- old tail\n";
    sm_set.set_text(initial);
    let _ = sm_set.render(80, &theme);

    let long_bullet = format!("intro\n\nsecond\n- {}", "bulletword ".repeat(30));
    sm_set.set_text(&long_bullet);
    assert_eq!(
        sm_set.render(80, &theme),
        render_markdown(&long_bullet, 80, &theme),
        "set_text with single-line >=256B bullet after cached prefix must not panic and must match"
    );
    let extended_bullet = format!("{long_bullet}\n- second item after long single line\n");
    sm_set.push("\n- second item after long single line\n");
    assert_eq!(
        sm_set.render(80, &theme),
        render_markdown(&extended_bullet, 80, &theme),
        "appending after single-line >=256B bullet must match full render"
    );

    let long_para = format!("intro\n\nsecond\n{}", "paraword ".repeat(35));
    sm_set.set_text(&long_para);
    assert_eq!(
        sm_set.render(80, &theme),
        render_markdown(&long_para, 80, &theme),
        "set_text with single-line >=256B paragraph after cached prefix must match"
    );

    // 2. OpenList transitions across bullet markers (`-` -> `*`), ordered (`1.`), and `_` thematic break.
    for (label, mid) in [
        ("dash-star-dash", "* switched marker item\n"),
        ("dash-ordered-dash", "1. ordered item\n"),
        ("dash-underscore-rule-dash", "___\n"),
    ] {
        let mut src = (0..25).map(|i| format!("- base item {i:02} padding text here\n")).collect::<String>();
        let mut sm = super::StreamingMarkdown::new();
        for line in src.split_inclusive('\n') {
            sm.push(line);
            let _ = sm.render(80, &theme);
        }
        for tail_line in [mid, "- resumed dash item\n"] {
            src.push_str(tail_line);
            sm.push(tail_line);
            assert_eq!(
                sm.render(80, &theme),
                render_markdown(&src, 80, &theme),
                "OpenList transition {label} must preserve blank lines and match full render"
            );
        }
    }

    // 3. OpenParagraph safe-cut invariants:
    // (a) Non-ASCII emphasis (`_hello a_世 ... _end`) must not falsely freeze before `_end`.
    let non_ascii_para = format!("_hello a_世 {} _end", "token ".repeat(220));
    let mut sm_na = super::StreamingMarkdown::new();
    for chunk in non_ascii_para.as_bytes().chunks(64) {
        sm_na.push(std::str::from_utf8(chunk).unwrap());
        let _ = sm_na.render(80, &theme);
    }
    assert_eq!(
        sm_na.render(80, &theme),
        render_markdown(&non_ascii_para, 80, &theme),
        "non-ASCII flanking around `_` must match full render"
    );

    // (b) Block-like tokens (`# `, `- `, `1. `, `| `, `` ` code` ``) around the 1KB cut window
    // must never be pushed to column 0 of a committed paragraph tail.
    let mut hazard_para = "prose ".repeat(145);
    hazard_para.push_str("# not-heading - not-list * not-bullet 1. not-ordered | not-table ` code` ");
    hazard_para.push_str(&"more ".repeat(120));
    let mut sm_haz = super::StreamingMarkdown::new();
    for chunk in hazard_para.as_bytes().chunks(64) {
        sm_haz.push(std::str::from_utf8(chunk).unwrap());
        let _ = sm_haz.render(80, &theme);
    }
    assert_eq!(
        sm_haz.render(80, &theme),
        render_markdown(&hazard_para, 80, &theme),
        "block-like tokens mid-paragraph must match full render across incremental cuts"
    );
}

#[test]
fn narrow_header_only_table_falls_back_to_source_instead_of_dropping_rows() {
    let theme = Theme::default();
    let header_only = "| ColumnAlpha | ColumnBeta | ColumnGamma |\n| --- | --- | --- |\n";
    let lines = render_markdown(header_only, 20, &theme);
    let plain: String = lines.iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(plain.contains("ColumnAlpha"), "header-only narrow table dropped output: {plain:?}");
    assert!(plain.contains("ColumnBeta"), "header-only narrow table dropped output: {plain:?}");
    assert!(plain.contains("ColumnGamma"), "header-only narrow table dropped output: {plain:?}");

    let with_body = "| ColumnAlpha | ColumnBeta | ColumnGamma |\n| --- | --- | --- |\n| one | two | three |\n";
    let kv_lines = render_markdown(with_body, 20, &theme);
    let kv_plain: String = kv_lines.iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(
        kv_plain.contains("ColumnAlpha: one"),
        "narrow table with body row should still use KV layout: {kv_plain:?}"
    );
}

#[test]
fn streaming_markdown_holds_incomplete_table_and_inline_code_fragments() {
    let theme = Theme::default();

    // 1. Streaming a table must not flash raw `| Col |` or `|---|` syntax before the delimiter
    //    row completes, then must render cleanly as a formatted table once complete.
    let mut sm = StreamingMarkdown::new();
    sm.push("Intro\n\n| Subagent | Output |\n|---");
    let mid: String = sm.render(60, &theme).iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(mid.contains("Intro"), "{mid:?}");
    assert!(!mid.contains("|---|") && !mid.contains("| Subagent |"), "raw table flashed mid-stream: {mid:?}");

    sm.push("|---|\n| explore | ok |\n");
    let done: String = sm.render(60, &theme).iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(done.contains("Subagent") && done.contains("explore") && done.contains("━━"), "{done:?}");
    assert!(!done.contains("|---|"), "{done:?}");

    // 2. Streaming incomplete inline code must not flash a stray backtick while unclosed, and
    //    both closed spans and finished streams still render everything.
    let mut bt = StreamingMarkdown::new();
    bt.push("Call `my_fn");
    let partial: String = bt.render(60, &theme).iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(!partial.contains('`'), "raw stray backtick flashed mid-stream: {partial:?}");
    bt.push("` now");
    let closed: String = bt.render(60, &theme).iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(closed.contains("my_fn") && closed.contains("now") && !closed.contains('`'), "{closed:?}");

    // 3. When stream finishes with an unmatched backtick, finished render shows full text.
    let mut fin = StreamingMarkdown::new();
    fin.push("Literal `backtick");
    let live_fin: String = fin.render(60, &theme).iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(!live_fin.contains('`'), "{live_fin:?}");
    fin.set_finished(true);
    let final_fin: String = fin.render(60, &theme).iter().map(Line::plain).collect::<Vec<_>>().join("\n");
    assert!(final_fin.contains("`backtick"), "finished block must release unmatched backtick: {final_fin:?}");
}

/// The code text of card rows: the one-cell padding each side and the number gutter dropped.
fn code_row_text(row: &Line, gutter: usize) -> String {
    let plain: Vec<char> = row.plain().chars().collect();
    plain[1 + gutter..plain.len() - 1].iter().collect()
}

/// `md.wrap_code` (fullscreen, where nothing soft-wraps a cut row) hard-wraps a code line wider
/// than the card into rows that fit: nothing is cut with `…`, whitespace and wide glyphs are
/// kept whole, and a wrapped line keeps its number only on its first row. Without it the row
/// stays whole for the terminal to wrap (inline scrollback). The same holds while the fence
/// streams. Ported from dim crates/dim-cli/src/ui/render/markdown.rs:896-901
/// (`code_rows_wrap_hard_under_their_indent`).
#[test]
fn wrap_code_hard_wraps_wide_code_rows_to_the_width() {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let line = format!("printf '%s'  {}  界界界 END_MARK_77", "--flag=value ".repeat(8));
    let closed = format!("```sh\n{line}\n```\n");
    let mut theme = Theme::default();
    let whole = render_markdown(&closed, 40, &theme);
    assert!(whole.iter().any(|l| l.plain().contains(&line) && l.width() > 40), "{:?}", plain(&whole));
    theme.md.wrap_code = true;
    for numbers in [false, true] {
        theme.md.code_line_numbers = numbers;
        let mut streaming = StreamingMarkdown::new();
        streaming.push(&format!("```sh\n{line}\n"));
        for rows in [render_markdown(&closed, 40, &theme), streaming.render(40, &theme)] {
            for row in &rows {
                assert!(row.width() <= 40, "{:?} ({})", row.plain(), row.width());
                let ansi = mare_shared::style::line_to_ansi(row, 40, mare_shared::style::ColorMode::TrueColor);
                assert!(!ansi.contains('…'), "{ansi:?}");
            }
            // top edge, language row, code rows, bottom edge
            let code = &rows[2..rows.len() - 1];
            assert!(code.len() > 1, "{:?}", plain(&rows));
            let gutter = if numbers { 2 } else { 0 };
            let text: String = code.iter().map(|r| code_row_text(r, gutter)).collect();
            assert_eq!(text, line, "{:?}", plain(&rows));
            if numbers {
                assert!(code[0].plain().starts_with(" 1 "), "{:?}", code[0].plain());
                assert!(code[1..].iter().all(|r| r.plain().starts_with("   ")), "{:?}", plain(code));
            }
        }
    }
}
