use super::width::wcwidth_sum;
use super::*;

#[test]
fn no_color_keeps_only_bold_underline_and_reverse() {
    let st = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Ansi(4)).bold().underline().italic().dim().reverse();
    let sgr = style_sgr(st, ColorMode::NoColor);
    assert_eq!(sgr, "\x1b[0m\x1b[1m\x1b[4m\x1b[7m");
    let l = Line::styled("hi", st).with_fill(Color::Rgb(9, 9, 9));
    let a = line_to_ansi(&l, 6, ColorMode::NoColor);
    assert!(!a.contains("38;") && !a.contains("48;") && a.ends_with("    \x1b[0m"), "{a:?}");
    assert!(no_color_env(&|k| (k == "NO_COLOR").then(|| "1".into())));
    assert!(!no_color_env(&|k| (k == "NO_COLOR").then(String::new)), "empty means unset");
}

#[test]
fn url_tokens() {
    for u in [
        "https://example.com/a/b?c=d#e",
        "(https://github.com/signalridge/mare).",
        "example.com/path",
        "www.example.com",
        "localhost:3000/api",
        "192.168.1.1:8080/health",
        "myapp://open",
    ] {
        assert!(is_url_like(u), "{u}");
    }
    for t in ["src/main.rs", "foo/bar", "example.com", "http://", "a.b:99999/x", "hello"] {
        assert!(!is_url_like(t), "{t}");
    }
}

#[test]
fn a_url_is_never_broken_mid_url() {
    let url = "https://example.com/a/very/long/path/that/does/not/fit/in/twenty/cells";
    // a line that is only a URL stays one row (wider than the width)
    let rows = wrap_line(&Line::raw(url), 20);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].plain(), url);
    // prose around it still wraps; the URL keeps a row of its own
    let rows = wrap_line(&Line::raw(format!("see {url} for details")), 20);
    let plain: Vec<String> = rows.iter().map(Line::plain).collect();
    assert_eq!(plain, vec!["see".to_string(), url.to_string(), "for details".to_string()]);
    // a long word that isn't a URL is still hard-broken
    assert_eq!(wrap_line(&Line::raw("x".repeat(30)), 20).len(), 2);
}

#[test]
fn display_path_tilde_and_middle_elision() {
    assert_eq!(display_path("/home/u/src/repo", "/home/u", 40), "~/src/repo");
    assert_eq!(display_path("/home/u", "/home/u/", 40), "~");
    assert_eq!(display_path("/home/user2/x", "/home/u", 40), "/home/user2/x", "not a prefix by component");
    let p = "/home/u/scratchpad/claude-501/uxlab/repo";
    assert_eq!(display_path(p, "/home/u", 14), "…/uxlab/repo");
    assert_eq!(display_path(p, "/home/u", 12), "…/uxlab/repo");
    assert_eq!(display_path(p, "/home/u", 11), "…/repo");
    assert_eq!(display_path(p, "/home/u", 0), "~/scratchpad/claude-501/uxlab/repo", "0 = no limit");
    // one component too wide: keep its end
    assert_eq!(display_path("/a/very-long-directory-name", "", 8), "…ry-name");
    // CJK counts two cells per character
    assert_eq!(display_path("/home/u/项目/代码库", "/home/u", 9), "…/代码库");
    assert!(str_width(&display_path("/home/u/项目/代码库", "/home/u", 5)) <= 5);
    // Windows paths
    assert_eq!(display_path(r"C:\Users\u\src\proj", r"C:\Users\u", 40), r"~\src\proj");
    assert_eq!(display_path(r"D:\work\deep\proj", "", 10), r"…\proj");
}

#[test]
fn grapheme_widths_follow_terminal_rules() {
    use unicode_segmentation::UnicodeSegmentation;
    let w = |s: &str| s.graphemes(true).map(grapheme_width).sum::<usize>();
    assert_eq!(w("abc"), 3);
    assert_eq!(w("中文"), 4);
    assert_eq!(w("👍"), 2, "emoji");
    assert_eq!(w("👍🏽"), 2, "emoji + skin tone is one 2-cell cluster");
    assert_eq!(w("👨‍👩‍👧"), 2, "ZWJ family");
    assert_eq!(w("❤️"), 2, "VS16 makes it emoji presentation");
    assert_eq!(w("🇯🇵"), 2, "a flag");
    assert_eq!(w("🇯"), 2, "a lone regional indicator during streaming stays 2");
    assert_eq!(w("e\u{301}"), 1, "combining acute: zero width");
    assert_eq!(w("\u{200B}"), 0, "zero-width space");
    assert_eq!(w("คำ"), 2, "Thai AM vowel takes a cell");
    assert_eq!(w("क्षि"), 3, "Devanagari: the consonant after virama and the spacing vowel sign add cells");
}

#[test]
fn widths() {
    assert_eq!(str_width("abc"), 3);
    assert_eq!(str_width("中文"), 4);
    assert_eq!(str_width("👍"), 2);
}

#[test]
fn wrap_cjk() {
    let l = Line::raw("中文中文中文");
    let w = wrap_line(&l, 5);
    assert!(w.iter().all(|l| l.width() <= 5));
    assert_eq!(w.iter().map(|l| l.plain()).collect::<String>(), "中文中文中文");
}

#[test]
fn wrap_words() {
    let l = Line::raw("hello world foo");
    let w = wrap_line(&l, 11);
    assert_eq!(w[0].plain(), "hello world");
    assert_eq!(w[1].plain(), "foo");
}

#[test]
fn truncate() {
    assert_eq!(truncate_str("hello world", 6, "…"), "hello…");
    assert_eq!(truncate_str("中文中文", 5, "…"), "中文…");
}

#[test]
fn osc8_links() {
    let l = Line::new(vec![Span::raw("see "), Span::styled("docs", Style::new().link("https://x.dev"))]);
    let a = line_to_ansi(&l, 80, ColorMode::TrueColor);
    assert!(a.contains("\x1b]8;;https://x.dev\x1b\\"), "{a:?}");
    assert!(a.contains("docs\x1b]8;;\x1b\\"), "{a:?}");
}

#[test]
fn width_overrides_apply_and_reset() {
    assert_eq!(str_width("⚡"), 2);
    set_width_overrides(vec![(0x26A1, 0x26A1, 1)]);
    assert_eq!(str_width("⚡x"), 2);
    set_width_overrides(vec![]);
    assert_eq!(str_width("⚡"), 2);
}

#[test]
fn wcwidth_counts_every_code_point() {
    // (the global switch is left alone: other tests in this process measure clusters)
    assert_eq!(wcwidth_sum("👨‍👩‍👧"), 6, "a ZWJ family is three 2-cell emoji");
    assert_eq!(wcwidth_sum("❤️"), 1, "VS16 adds nothing to a 1-cell symbol");
    assert_eq!(wcwidth_sum("👍🏽"), 4, "the skin tone modifier is its own 2 cells");
    assert_eq!(wcwidth_sum("e\u{301}"), 1);
    assert_eq!(wcwidth_sum("中"), 2);
    assert_eq!(WidthMethod::parse(" WCWidth "), Some(WidthMethod::Wcwidth));
    assert_eq!(WidthMethod::parse("grapheme"), Some(WidthMethod::Unicode));
    assert_eq!(WidthMethod::parse("auto"), None);
}

#[test]
fn sanitize_ansi() {
    assert_eq!(sanitize("\x1b[31mred\x1b[0m\r\n"), "red\n");
}

#[test]
fn image_prefix_offsets_accumulate_without_touching_payload() {
    let payload = "\r\x1b_Ga=T,i=17,p=1;PNGDATA\x1b\x5c";
    let image = Line { spans: vec![], fill_bg: None, raw: Some(payload.into()) };
    assert_eq!(image.clone().prefixed(vec![]).raw.as_deref(), Some(payload));
    let nested = image.prefixed(vec![Span::raw("中")]).prefixed(vec![Span::raw("  ")]);
    assert_eq!(nested.raw.as_deref(), Some("\r\x1b[2C\x1b[2C\x1b_Ga=T,i=17,p=1;PNGDATA\x1b\x5c"));
}

fn env_lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| pairs.iter().find(|(ek, _)| *ek == k).map(|(_, v)| (*v).to_string())
}

#[test]
fn color_mode_resolve_hierarchy_and_ansi16_encoding() {
    // Explicit option overrides everything including NO_COLOR and probe.
    assert_eq!(
        ColorMode::resolve(Some("16"), &env_lookup(&[("NO_COLOR", "1"), ("COLORTERM", "truecolor")]), Some(true)),
        ColorMode::Ansi16
    );
    // "auto" defers to NO_COLOR > MARE_COLOR > COLORTERM > probe > terminal defaults.
    assert_eq!(
        ColorMode::resolve(Some("auto"), &env_lookup(&[("NO_COLOR", "1"), ("MARE_COLOR", "256")]), Some(true)),
        ColorMode::NoColor
    );
    assert_eq!(
        ColorMode::resolve(None, &env_lookup(&[("MARE_COLOR", "16"), ("COLORTERM", "truecolor")]), Some(true)),
        ColorMode::Ansi16
    );
    assert_eq!(ColorMode::resolve(None, &env_lookup(&[("COLORTERM", "truecolor")]), Some(false)), ColorMode::TrueColor);
    assert_eq!(ColorMode::resolve(None, &env_lookup(&[("TERM", "xterm-256color")]), Some(true)), ColorMode::TrueColor);
    assert_eq!(ColorMode::resolve(None, &env_lookup(&[("TERM", "xterm-256color")]), Some(false)), ColorMode::Ansi256);
    assert_eq!(ColorMode::resolve(None, &env_lookup(&[("TERM", "vt100")]), None), ColorMode::Ansi16);
    assert_eq!(ColorMode::resolve(None, &env_lookup(&[("TERM_PROGRAM", "Apple_Terminal")]), None), ColorMode::Ansi256);

    // Ansi16 emits only standard 16-color SGR codes (no 38;2; / 38;5; / 48;2; / 48;5;).
    let st = Style::new().fg(Color::Rgb(220, 40, 40)).bg(Color::Ansi(236));
    let sgr = style_sgr(st, ColorMode::Ansi16);
    assert!(!sgr.contains("38;") && !sgr.contains("48;"), "Ansi16 must not emit extended SGR: {sgr:?}");
}

#[test]
fn color_mode_resolve_preserves_windows_terminal_and_term_program_truecolor() {
    // Windows Terminal sets WT_SESSION even when TERM/COLORTERM/TERM_PROGRAM are empty.
    assert_eq!(ColorMode::resolve(None, &env_lookup(&[("WT_SESSION", "wt-1")]), None), ColorMode::TrueColor);
    assert_eq!(
        ColorMode::resolve(None, &env_lookup(&[("WT_SESSION", "wt-1"), ("TERM", "")]), None),
        ColorMode::TrueColor
    );

    // Modern terminals over SSH/tmux with TERM=xterm-256color (no COLORTERM) keep TrueColor.
    for term_prog in ["iTerm.app", "WezTerm", "ghostty", "vscode"] {
        assert_eq!(
            ColorMode::resolve(None, &env_lookup(&[("TERM_PROGRAM", term_prog), ("TERM", "xterm-256color")]), None),
            ColorMode::TrueColor,
            "TERM_PROGRAM={term_prog} with TERM=xterm-256color must resolve to TrueColor"
        );
    }
    for env_key in
        ["KITTY_WINDOW_ID", "GHOSTTY_RESOURCES_DIR", "WEZTERM_PANE", "WEZTERM_EXECUTABLE", "ITERM_SESSION_ID"]
    {
        assert_eq!(
            ColorMode::resolve(None, &env_lookup(&[(env_key, "1"), ("TERM", "xterm-256color")]), None),
            ColorMode::TrueColor,
            "{env_key} with TERM=xterm-256color must resolve to TrueColor"
        );
    }
    for truecolor_term in ["xterm-kitty", "alacritty"] {
        assert_eq!(
            ColorMode::resolve(None, &env_lookup(&[("TERM", truecolor_term)]), None),
            ColorMode::TrueColor,
            "TERM={truecolor_term} must resolve to TrueColor"
        );
    }
    assert_eq!(
        ColorMode::resolve(None, &env_lookup(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-256color")]), None),
        ColorMode::Ansi256
    );
    assert_eq!(ColorMode::resolve(None, &env_lookup(&[("TERM", "xterm-256color")]), None), ColorMode::Ansi256);
    for ansi16_term in ["", "dumb", "linux", "vt100", "ansi", "xterm"] {
        assert_eq!(
            ColorMode::resolve(None, &env_lookup(&[("TERM", ansi16_term)]), None),
            ColorMode::Ansi16,
            "TERM={ansi16_term:?} must resolve to Ansi16"
        );
    }
    assert_eq!(
        ColorMode::resolve(None, &env_lookup(&[("WT_SESSION", "wt-1"), ("NO_COLOR", "1")]), None),
        ColorMode::NoColor
    );
    assert_eq!(ColorMode::resolve(Some("16"), &env_lookup(&[("WT_SESSION", "wt-1")]), Some(true)), ColorMode::Ansi16);
}

#[test]
fn resolve_icons_follows_canonical_hierarchy() {
    assert_eq!(resolve_icons(Some("ascii"), &env_lookup(&[("MARE_NERD_FONT", "1")]), Some(true)), "ascii");
    assert_eq!(resolve_icons(Some("auto"), &env_lookup(&[("NERD_FONT", "1")]), Some(false)), "nerd");
    assert_eq!(resolve_icons(None, &env_lookup(&[("TERM", "linux"), ("LANG", "C")]), Some(true)), "ascii");
    assert_eq!(resolve_icons(None, &env_lookup(&[]), Some(false)), "ascii");
    assert_eq!(resolve_icons(None, &env_lookup(&[]), Some(true)), "unicode");
    assert_eq!(
        resolve_icons(None, &env_lookup(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM_PROGRAM_VERSION", "440")]), None),
        "ascii"
    );
    assert_eq!(
        resolve_icons(None, &env_lookup(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM_PROGRAM_VERSION", "465")]), None),
        "unicode"
    );
}
