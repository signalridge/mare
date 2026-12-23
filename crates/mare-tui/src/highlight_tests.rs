use super::*;

#[test]
fn same_background_theme_changes_invalidate_code_and_streaming_colors() {
    let mut a = Theme::default();
    let mut b = a.clone();
    a.set_style("MareDiffAddText", Style::new().fg(Color::Rgb(1, 2, 3)));
    b.set_style("MareDiffAddText", Style::new().fg(Color::Rgb(4, 5, 6)));
    assert_ne!(highlight("+added", "diff", &a), highlight("+added", "diff", &b));
    assert_ne!(identity(&a), identity(&b));
    assert_eq!(convert_color(syntect::highlighting::Color { r: 42, g: 0, b: 0, a: 0 }), Color::Ansi(42));
    assert_eq!(convert_color(syntect::highlighting::Color { r: 0, g: 0, b: 0, a: 1 }), Color::Reset);
    let document = |fg: &str| {
        format!(
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>settings</key><array><dict><key>settings</key><dict><key>foreground</key><string>{fg}</string></dict></dict><dict><key>scope</key><string>keyword, storage, markup.inserted</string><key>settings</key><dict><key>foreground</key><string>{fg}</string></dict></dict></array></dict></plist>"#
        )
    };
    a.syntax = Some(document("#112233"));
    b.syntax = Some(document("#aabbcc"));
    let code = "fn main() {}\n";
    assert_ne!(highlight(code, "rust", &a), highlight(code, "rust", &b));
    assert_eq!(highlight("+a", "diff", &a)[0].spans[0].style.fg, Some(Color::Rgb(0x11, 0x22, 0x33)));
    let background_doc = document("#112233").replace("markup.inserted", "diff.inserted").replace(
        "</string></dict></dict></array>",
        "</string><key>background</key><string>#445566</string></dict></dict></array>",
    );
    let mut with_background = a.clone();
    with_background.syntax = Some(background_doc);
    let diff = highlight("+a", "diff", &with_background);
    assert_eq!(diff[0].spans[0].style.bg, Some(Color::Rgb(0x44, 0x55, 0x66)));
    let edit = crate::diff::render_diff("", "added", None, 80, &with_background);
    assert!(edit.iter().any(|line| line.fill_bg == Some(Color::Rgb(0x44, 0x55, 0x66))));
    let mut stream = StreamingHighlight::default();
    let first = stream.highlight(code, "rust", &a);
    let second = stream.highlight(code, "rust", &b);
    assert_ne!(first, second, "same source must be replayed after a theme switch");
    assert_eq!(stream.highlight(code, "rust", &a), first, "cancel restores syntax colors");
}

/// Regenerate assets/ from the curated grammar sources in assets/syntaxes (sublimehq/Packages
/// at the commit syntect's defaults use) + one theme.
#[test]
#[ignore = "asset generator, not a test: regenerates assets/ when run with --ignored"]
fn gen_syntax_assets() {
    use syntect::highlighting::ThemeSet;
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/syntaxes");
    let mut b = syntect::parsing::SyntaxSetBuilder::new();
    b.add_plain_text_syntax();
    let mut files: Vec<_> = std::fs::read_dir(&src).unwrap().flatten().map(|e| e.path()).collect();
    files.sort();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        match syntect::parsing::SyntaxDefinition::load_from_str(&text, true, None) {
            Ok(def) => b.add(def),
            Err(e) => eprintln!("skip {}: {e}", f.display()),
        }
    }
    let ss = b.build();
    for s in ss.syntaxes() {
        eprintln!("kept: {}", s.name);
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    syntect::dumps::dump_to_uncompressed_file(&ss, dir.join("syntaxes.packdump")).unwrap();
    let mut ts = ThemeSet::load_defaults();
    let th = ts.themes.remove("base16-ocean.dark").unwrap();
    syntect::dumps::dump_to_file(&th, dir.join("theme.themedump")).unwrap();
}

#[test]
#[ignore = "asset generator, not a test: regenerates the light theme asset when run with --ignored"]
fn gen_light_theme_asset() {
    let mut ts = syntect::highlighting::ThemeSet::load_defaults();
    let th = ts.themes.remove("InspiredGitHub").unwrap();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    syntect::dumps::dump_to_file(&th, dir.join("theme-light.themedump")).unwrap();
}

/// the light flavor highlights with light-theme (dark) colors.
#[test]
fn light_flavor_uses_dark_syntax_colors() {
    let mut light = Theme::default();
    light.set_style("md.code_block", Style::new().bg(Color::Rgb(0xe5, 0xe7, 0xeb)));
    assert!(is_light(&light) && !is_light(&Theme::default()));
    let lum = |lines: &[Line]| {
        let (mut sum, mut n) = (0.0, 0.0);
        for sp in lines.iter().flat_map(|l| &l.spans) {
            if let Some(Color::Rgb(r, g, b)) = sp.style.fg {
                sum += 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
                n += 1.0;
            }
        }
        sum / n
    };
    let code = "fn main() {\n    let s = \"hi\"; // note\n}\n";
    let dark = lum(&highlight(code, "rust", &Theme::default()));
    let on_light = lum(&highlight(code, "rust", &light));
    assert!(on_light < 110.0 && dark > on_light + 40.0, "dark {dark} light {on_light}");
}

#[test]
fn known_and_unknown() {
    let t = Theme::default();
    let l = highlight("fn main() {\n\tlet x = 1;\n}\n", "rust", &t);
    assert_eq!(l.len(), 3);
    assert!(l[0].spans.len() > 1);
    assert_eq!(l[1].plain(), "    let x = 1;");
    let p = highlight("a\nb", "nonexistent-lang", &t);
    assert_eq!(p.len(), 2);
    assert_ne!(highlight("+a\n-b", "diff", &t)[0].spans[0].style, highlight("+a\n-b", "diff", &t)[1].spans[0].style);
    for lang in ["ts", "tsx", "lua", "zsh", "toml", "yaml", "go", "cpp", "json", "py"] {
        assert!(find_syntax(lang).is_some(), "{lang}");
    }
}

#[test]
fn ansi_and_base16_256_tmthemes_preserve_ansi_indices_and_reset() {
    let t = Theme {
        syntax: Some(
            r##"<?xml version="1.0"?>
<plist version="1.0"><dict><key>settings</key><array>
<dict><key>settings</key><dict><key>foreground</key><string>#00000001</string><key>background</key><string>#00000001</string></dict></dict>
<dict><key>scope</key><string>keyword, storage</string><key>settings</key><dict><key>foreground</key><string>#05000000</string></dict></dict>
<dict><key>scope</key><string>constant.numeric</string><key>settings</key><dict><key>foreground</key><string>#10000000</string></dict></dict>
<dict><key>scope</key><string>string</string><key>settings</key><dict><key>foreground</key><string>#02000000</string></dict></dict>
</array></dict></plist>"##
                .into(),
        ),
        ..Default::default()
    };
    let lines = highlight("fn main() { let x = 42; \"ok\"; }\n", "rust", &t);
    let fgs: Vec<Option<Color>> = lines[0].spans.iter().map(|s| s.style.fg).collect();
    assert!(fgs.contains(&Some(Color::Ansi(5))), "expected keyword Ansi(5): {fgs:?}");
    assert!(fgs.contains(&Some(Color::Ansi(16))), "expected numeric Ansi(16): {fgs:?}");
    assert!(fgs.contains(&Some(Color::Ansi(2))), "expected string Ansi(2): {fgs:?}");
    assert!(
        lines[0].spans.iter().all(|s| s.style.bg.is_none()),
        "terminal-default bg (#00000001) should stay unset: {:?}",
        lines[0].spans
    );
}

#[test]
fn default_syntax_themes_share_arc_across_lookups() {
    let dark = Theme::default();
    let mut light = Theme::default();
    light.set_style("md.code_block", Style::new().bg(Color::Rgb(240, 240, 240)));
    let d1 = selected_theme(&dark, false);
    let d2 = selected_theme(&dark, false);
    let l1 = selected_theme(&light, true);
    let l2 = selected_theme(&light, true);
    assert!(Arc::ptr_eq(&d1, &d2), "default dark SynTheme must be shared");
    assert!(Arc::ptr_eq(&l1, &l2), "default light SynTheme must be shared");
    assert!(!Arc::ptr_eq(&d1, &l1));
}

#[test]
fn oversize_inputs_bypass_syntect_and_do_not_pollute_cache() {
    let t = Theme::default();
    let long_line = format!("let x = \"{}\";", "a".repeat(MAX_HIGHLIGHT_LINE_BYTES + 10));
    let lines = highlight(&long_line, "rust", &t);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].spans.len(), 1);
    assert_eq!(lines[0].spans[0].style, t.fg("text"));

    // Oversize input must not evict an existing cached entry from the LRU cache.
    let small = "fn keep_me() -> usize { 1 }\n";
    let cached = highlight(small, "rust", &t);
    assert!(cached[0].spans.len() > 1);
    let big = "fn big() {}\n".repeat(MAX_HIGHLIGHT_LINES + 5);
    let big_lines = highlight(&big, "rust", &t);
    assert_eq!(big_lines.len(), MAX_HIGHLIGHT_LINES + 5);
    assert_eq!(big_lines[0].spans[0].style, t.fg("text"));

    // StreamingHighlight downgrades cleanly when exceeding line length cap.
    let mut sh = StreamingHighlight::default();
    let (done, tail) = sh.update(&long_line, "rust", &t, false);
    assert!(done.is_empty());
    assert_eq!(tail.unwrap().spans[0].style, t.fg("text"));
}

#[test]
fn all_selectable_syntaxes_compile_every_pattern() {
    for (label, ss) in [("curated", syntax_set()), ("full", full_syntax_set())] {
        let defs = ss.clone().into_builder();
        let mut failures = Vec::new();
        for (idx, syn) in ss.syntaxes().iter().enumerate() {
            if !syntax_patterns_valid(ss, defs.syntaxes(), idx) {
                failures.push(format!("{label}: {} ({})", syn.name, syn.scope));
            }
        }
        assert!(failures.is_empty(), "syntaxes with uncompilable patterns: {failures:#?}");
    }
}

#[test]
fn markdown_fenced_code_block_highlights_on_full_and_streaming_paths() {
    let t = Theme::default();
    // Minimal fixtures covering backtick fences, extended closing fences, tilde fences,
    // and block-quoted fences (all hit Markdown's `fenced_code_block_end` backref rule).
    let doc = concat!(
        "# Title\n",
        "```rust\n",
        "fn main() {\n",
        "    let x = 1;\n",
        "}\n",
        "````\n",
        "~~~\n",
        "plain\n",
        "~~~~\n",
        "> ```\n",
        "> quoted\n",
        "> ```\n",
    );
    let expected: Vec<&str> = doc.lines().collect();
    let lines = highlight(doc, "md", &t);
    let actual: Vec<String> = lines.iter().map(Line::plain).collect();
    assert_eq!(actual, expected, "rendered markdown text must be complete");
    assert!(lines.iter().any(|l| l.spans.len() > 1), "markdown must still be syntax-highlighted");

    // Streaming path: complete lines + unfinished tail line, followed by a normal code block.
    let mut sh = StreamingHighlight::default();
    let partial = "```rust\nfn main() {\n    let x";
    let (done1, tail1) = sh.update(partial, "md", &t, false);
    assert_eq!(done1.iter().map(Line::plain).collect::<Vec<_>>(), vec!["```rust", "fn main() {"]);
    assert_eq!(tail1.as_ref().map(Line::plain).as_deref(), Some("    let x"));

    let complete = format!("{partial} = 1;\n}}\n```\n");
    let (done2, tail2) = sh.update(&complete, "md", &t, false);
    assert!(tail2.is_none());
    assert_eq!(
        done2.iter().map(Line::plain).collect::<Vec<_>>(),
        vec!["```rust", "fn main() {", "    let x = 1;", "}", "```"]
    );

    let next = sh.highlight("fn next() -> u32 { 42 }\n", "rust", &t);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].plain(), "fn next() -> u32 { 42 }");
    assert!(next[0].spans.len() > 1, "subsequent normal code block must still be highlighted");
}

#[test]
fn broken_syntax_degrades_to_plain_text_without_panicking_or_retrying() {
    // Mirrors the real Markdown fenced-code-block bug: passes YAML load because `has_captures`
    // skips syntect's load-time check, then panics with TargetNotRepeatable when `\3` is unset.
    let yaml = r#"%YAML 1.2
---
name: BrokenRegexTest
file_extensions: [brokenregextest]
scope: source.brokenregextest
contexts:
  main:
    - match: '((`)``+|(~)~~+)'
      push: body
  body:
    - match: '\1(?:(?:\2)*|(?:\3)*)'
      pop: true
"#;
    let mut b = syntect::parsing::SyntaxSetBuilder::new();
    b.add_plain_text_syntax();
    b.add(SyntaxDefinition::load_from_str(yaml, true, None).unwrap());
    let leaked: &'static SyntaxSet = Box::leak(Box::new(b.build()));

    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_SYNTAX_SET.with(|slot| *slot.borrow_mut() = None);
        }
    }
    TEST_SYNTAX_SET.with(|slot| *slot.borrow_mut() = Some(leaked));
    let _guard = Guard;

    let t = Theme::default();
    let broken_key = leaked.find_syntax_by_token("brokenregextest").unwrap() as *const SyntaxReference as usize;
    let code = "```\nline one\n```\n";
    let lines = highlight(code, "brokenregextest", &t);
    assert_eq!(lines.iter().map(Line::plain).collect::<Vec<_>>(), vec!["```", "line one", "```"]);
    assert!(lines.iter().all(|l| l.spans.len() == 1 && l.spans[0].style == t.fg("text")));
    assert_eq!(
        VALIDATED_SYNTAXES.lock().unwrap().as_ref().and_then(|m| m.get(&broken_key)),
        Some(&false),
        "failed syntax must be marked plain-text-only for the process"
    );

    // Incremental streaming path: stays Plain across frames without retrying syntect.
    let mut sh = StreamingHighlight::default();
    let (d1, tail1) = sh.update("```\nsec", "brokenregextest", &t, false);
    assert_eq!(d1.iter().map(Line::plain).collect::<Vec<_>>(), vec!["```"]);
    assert_eq!(tail1.as_ref().map(Line::plain).as_deref(), Some("sec"));
    assert!(matches!(sh.active.as_ref().unwrap().kind, CheckpointKind::Plain(_)));

    let (d2, tail2) = sh.update("```\nsecond\n```", "brokenregextest", &t, false);
    assert_eq!(d2.iter().map(Line::plain).collect::<Vec<_>>(), vec!["```", "second"]);
    assert_eq!(tail2.as_ref().map(Line::plain).as_deref(), Some("```"));
    assert!(matches!(sh.active.as_ref().unwrap().kind, CheckpointKind::Plain(_)));

    // Next normal block is still syntax-highlighted.
    let next = sh.highlight("let ok = 1;\n", "rust", &t);
    assert_eq!(next[0].plain(), "let ok = 1;");
    assert!(next[0].spans.len() > 1, "normal syntax must stay highlighted after broken syntax fallback");
}

#[test]
fn streaming_recovers_per_line_after_syntect_parse_error() {
    // `// language=sql` in Go hits a missing embedded context in the curated pack, producing a
    // per-line ParsingError; streaming must match full highlight and keep highlighting later lines.
    let t = Theme::default();
    let code = "package main\n// language=sql\n// query\nfunc main() { return }\n";
    let full = highlight(code, "go", &t);
    let mut sh = StreamingHighlight::default();
    let _ = sh.update("package main\n// language=sql\n// query\nfunc main()", "go", &t, false);
    let (done, tail) = sh.update(code, "go", &t, false);
    assert!(tail.is_none());
    assert_eq!(done, full.as_slice(), "streaming and full highlight must match across per-line parse error");
    assert!(done[3].spans.len() > 1, "lines after a per-line syntect Err must still be highlighted");
}

#[test]
fn repro_432_full_syntax_validation_does_not_clone_syntax_set() {
    FULL_SYNTAX_SET_CLONE_VALIDATIONS.store(0, std::sync::atomic::Ordering::Relaxed);
    let hs = highlight("module Main where\nmain = putStrLn \"hi\"\n", "haskell", &Theme::default());
    assert!(hs.iter().any(|l| l.spans.len() > 1), "haskell should highlight");
    let ml = highlight("let x = 1 + 2\n", "ocaml", &Theme::default());
    assert!(ml.iter().any(|l| l.spans.len() > 1), "ocaml should highlight");
    assert_eq!(
        FULL_SYNTAX_SET_CLONE_VALIDATIONS.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "bundled full syntax set validation must not clone the whole SyntaxSet"
    );
}
