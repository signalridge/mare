//! Static terminal capability table: what each known terminal supports,
//! looked up from environment variables before the startup probe confirms it (MIT). `terminal_caps` in init.lua
//! and the `ui/caps` event still override what this table says.

use crate::style::WidthMethod;

/// What a terminal is known to support.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermCaps {
    /// display name
    pub name: &'static str,
    pub truecolor: bool,
    /// emoji drawn two cells wide (Terminal.app before macOS Tahoe draws many one cell wide)
    pub emoji_wide: bool,
    pub kitty_keyboard: bool,
    pub bracketed_paste: bool,
    /// draws a grapheme cluster (ZWJ sequence, VS16 emoji, flag) as one unit: the width rule is
    /// [`WidthMethod::Unicode`]; otherwise it adds up code points ([`WidthMethod::Wcwidth`])
    pub graphemes: bool,
    /// background color erase (`bce` terminfo boolean)
    pub bce: bool,
    /// erase characters `CSI Ps X` (`ech` terminfo string)
    pub ech: bool,
    /// the terminal's known rendering quirk, if any
    pub quirk: Option<&'static str>,
}

const fn caps(
    name: &'static str,
    truecolor: bool,
    emoji_wide: bool,
    kitty: bool,
    quirk: Option<&'static str>,
) -> TermCaps {
    TermCaps {
        name,
        truecolor,
        emoji_wide,
        kitty_keyboard: kitty,
        bracketed_paste: true,
        graphemes: true,
        bce: true,
        ech: true,
        quirk,
    }
}

const fn without_bce(mut c: TermCaps) -> TermCaps {
    c.bce = false;
    c
}

const fn without_ech(mut c: TermCaps) -> TermCaps {
    c.ech = false;
    c
}

/// A terminal that measures code point by code point (OpenTUI `terminal.zig` sets `wcwidth`
/// for Terminal.app, tmux and screen; Alacritty, Konsole and VTE don't join clusters either).
const fn per_code_point(mut c: TermCaps) -> TermCaps {
    c.graphemes = false;
    c
}

/// Terminal.app versions from macOS Tahoe (26) on draw truecolor and wide emoji; earlier ones
/// clamp RGB to 256 colours and draw many emoji one cell wide. The version is
/// `TERM_PROGRAM_VERSION`; Tahoe's Terminal starts at 460.
const TAHOE_TERMINAL: u32 = 460;

/// The table entry for the terminal this process runs in (outer terminal first; a multiplexer
/// adds its own limits on top), or `None` when the terminal isn't known.
pub fn detect(var: &dyn Fn(&str) -> Option<String>) -> Option<TermCaps> {
    let orig_var = var;
    // an empty variable (e.g. `TMUX=` left behind) means unset
    let var = |k: &str| orig_var(k).filter(|v| !v.is_empty());
    let prog = var("TERM_PROGRAM").unwrap_or_default();
    let term = var("TERM").unwrap_or_default();
    let mut c = match prog.as_str() {
        "Apple_Terminal" => {
            let v: u32 =
                var("TERM_PROGRAM_VERSION").and_then(|v| v.split('.').next().and_then(|m| m.parse().ok())).unwrap_or(0);
            if v >= TAHOE_TERMINAL {
                without_ech(per_code_point(caps("Terminal.app", true, true, false, None)))
            } else {
                without_ech(per_code_point(caps(
                    "Terminal.app (before macOS Tahoe)",
                    false,
                    false,
                    false,
                    Some("no truecolor (RGB clamped to 256 colours); many emoji drawn one cell wide"),
                )))
            }
        }
        "iTerm.app" => without_ech(caps("iTerm2", true, true, true, None)),
        "ghostty" => caps("Ghostty", true, true, true, None),
        "WezTerm" => caps("WezTerm", true, true, true, None),
        "WarpTerminal" => without_ech(without_bce(caps(
            "Warp",
            true,
            true,
            false,
            Some("its block UI intercepts paste, mouse and the alternate screen"),
        ))),
        "vscode" => caps("VS Code terminal", true, true, true, Some("emoji width depends on the editor font")),
        _ => {
            if var("KITTY_WINDOW_ID").is_some() || term == "xterm-kitty" {
                without_bce(caps("kitty", true, true, true, None))
            } else if var("GHOSTTY_RESOURCES_DIR").is_some() {
                caps("Ghostty", true, true, true, None)
            } else if var("WEZTERM_EXECUTABLE").is_some() || var("WEZTERM_PANE").is_some() {
                caps("WezTerm", true, true, true, None)
            } else if var("ALACRITTY_SOCKET").is_some() || var("ALACRITTY_WINDOW_ID").is_some() || term == "alacritty" {
                per_code_point(caps("Alacritty", true, true, true, None))
            } else if var("WT_SESSION").is_some() {
                caps("Windows Terminal", true, true, false, Some("ConPTY can drop rapid escape sequences"))
            } else if var("KONSOLE_VERSION").is_some() {
                per_code_point(caps(
                    "Konsole",
                    true,
                    true,
                    false,
                    Some("reflow on resize can briefly corrupt the display"),
                ))
            } else if var("VTE_VERSION").is_some() {
                per_code_point(caps("GNOME Terminal (VTE)", true, true, false, None))
            } else {
                return None;
            }
        }
    };
    // multiplexers sit in between: their own width tables and escape filtering (when nested,
    // combine restrictions and report the active multiplexer's quirk).
    let in_tmux = is_tmux(orig_var);
    let in_screen = is_screen(orig_var);
    if in_tmux {
        c.kitty_keyboard = false;
        c.graphemes = false;
        c.bce = false;
        c.ech = false;
        c.quirk = Some("tmux: own width table and escape filtering (truecolor needs terminal-features RGB)");
    }
    if in_screen {
        c.truecolor = false;
        c.emoji_wide = false;
        c.kitty_keyboard = false;
        c.graphemes = false;
        c.bce = false;
        c.ech = false;
        if !in_tmux || mare_shared::ansi::detect_multiplexer_name(orig_var) == Some("screen") {
            c.quirk = Some("screen: no truecolor, outdated width tables");
        }
    }
    Some(c)
}

/// The width rule for this terminal ( 宽度和换行, after OpenTUI `terminal.zig`
/// 700-870): `MARE_WIDTH_METHOD=unicode|wcwidth` forces one; a terminal that reports mode 2027
/// (grapheme clustering) as set measures clusters; otherwise the capability table decides, and
/// an unknown terminal gets the conservative per-code-point rule (a cluster measured too wide
/// only leaves blank cells, one measured too narrow wraps the row). Multiplexers keep their
/// own width table whatever the outer terminal answers.
pub fn width_method(var: &dyn Fn(&str) -> Option<String>, mode_2027_set: Option<bool>) -> WidthMethod {
    if let Some(m) = var("MARE_WIDTH_METHOD").as_deref().and_then(WidthMethod::parse) {
        return m;
    }
    let mux = is_tmux(var) || is_screen(var);
    if mode_2027_set == Some(true) && !mux {
        return WidthMethod::Unicode;
    }
    match detect(var) {
        Some(c) if c.graphemes && !mux => WidthMethod::Unicode,
        _ => WidthMethod::Wcwidth,
    }
}

/// True when running inside a tmux session (`TMUX` or `TMUX_PANE` non-empty, or `TERM` starts with `tmux`).
pub fn is_tmux(var: &dyn Fn(&str) -> Option<String>) -> bool {
    mare_shared::ansi::is_tmux_env(var)
}

fn is_screen(var: &dyn Fn(&str) -> Option<String>) -> bool {
    mare_shared::ansi::is_screen_env(var)
}

/// Cells kept free at the end of every row ( 字符宽度: "tmux 和 screen 有自己的宽度表，
/// 行尾留余量"): a multiplexer measures characters with its own (often older) width table, so a
/// row the renderer thinks fills the line exactly can wrap there and shift the live area. One
/// cell absorbs a single disagreement (an emoji or an ambiguous-width glyph counted 1 by mare and
/// 2 by tmux). Zero elsewhere.
pub fn line_end_margin(var: &dyn Fn(&str) -> Option<String>) -> usize {
    usize::from(is_tmux(var) || is_screen(var))
}

/// Whether the terminal supports both Background Color Erase (`bce` / `back_color_erase`) and
/// Erase Characters (`ech` / `erase_chars` = `CSI Ps X`) so background-filled rows avoid emitting
/// selectable trailing space padding.
///
/// Defaults conservatively to `false` when the terminal or capabilities are unknown.
pub fn supports_bce_ech(var: &dyn Fn(&str) -> Option<String>) -> bool {
    supports_bce_ech_with_db(var, |term| terminfo::Database::from_name(term).ok())
}

fn supports_bce_ech_with_db(
    var: &dyn Fn(&str) -> Option<String>,
    lookup_db: impl Fn(&str) -> Option<terminfo::Database>,
) -> bool {
    let var_non_empty = |k: &str| var(k).filter(|v| !v.is_empty());
    if is_tmux(var) || is_screen(var) {
        return false;
    }
    let detected = detect(var);
    if detected.as_ref().is_some_and(|c| !(c.bce && c.ech)) {
        return false;
    }
    if let Some(term) = var_non_empty("TERM") {
        if term == "dumb" {
            return false;
        }
        if let Some(db) = lookup_db(&term) {
            return db_supports_bce_ech(&db);
        }
    }
    detected.is_some_and(|c| c.bce && c.ech)
}

fn db_supports_bce_ech(db: &terminfo::Database) -> bool {
    let bce = db.get::<terminfo::capability::BackColorErase>().is_some_and(bool::from);
    let ech = db
        .get::<terminfo::capability::EraseChars>()
        .and_then(|c| c.expand().count(1).to_vec().ok())
        .is_some_and(|seq| seq == b"\x1b[1X");
    bce && ech
}

/// Whether the terminal supports fullscreen alternate-screen TUI mode cleanly in `auto` mode.
/// Excludes `TERM=dumb` and Warp (whose block UI intercepts mouse and the alternate screen).
pub fn supports_alt_screen(var: &dyn Fn(&str) -> Option<String>) -> bool {
    let orig_var = var;
    let var = |k: &str| orig_var(k).filter(|v| !v.is_empty());
    if var("TERM").as_deref() == Some("dumb") {
        return false;
    }
    if var("TERM_PROGRAM").as_deref() == Some("WarpTerminal") {
        return false;
    }
    true
}

/// Resolve `terminal.alternate_screen` (`"auto" | "always" | "never"`) against the environment.
pub fn resolve_alt_screen(mode: &str, var: &dyn Fn(&str) -> Option<String>) -> bool {
    match mode {
        "always" => true,
        "never" => false,
        _ => supports_alt_screen(var),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_method_follows_env_then_mode_2027_then_the_table() {
        let ghostty = [("TERM_PROGRAM", "ghostty")];
        assert_eq!(width_method(&env(&ghostty), None), WidthMethod::Unicode);
        assert_eq!(width_method(&env(&[("TERM_PROGRAM", "Apple_Terminal")]), None), WidthMethod::Wcwidth);
        assert_eq!(width_method(&env(&[("TERM", "xterm")]), None), WidthMethod::Wcwidth, "unknown: conservative");
        assert_eq!(width_method(&env(&[("TERM", "xterm")]), Some(true)), WidthMethod::Unicode, "2027 is set");
        let tmux = [("TERM_PROGRAM", "ghostty"), ("TMUX", "/tmp/x")];
        assert_eq!(width_method(&env(&tmux), Some(true)), WidthMethod::Wcwidth, "tmux measures itself");
        let forced = [("TERM_PROGRAM", "Apple_Terminal"), ("MARE_WIDTH_METHOD", "unicode")];
        assert_eq!(width_method(&env(&forced), Some(false)), WidthMethod::Unicode);
        let forced = [("TERM_PROGRAM", "ghostty"), ("MARE_WIDTH_METHOD", "wcwidth")];
        assert_eq!(width_method(&env(&forced), Some(true)), WidthMethod::Wcwidth);
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn terminal_app_before_tahoe_has_no_truecolor_and_narrow_emoji() {
        let old = detect(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM_PROGRAM_VERSION", "455.1")])).unwrap();
        assert!(!old.truecolor && !old.emoji_wide && old.quirk.is_some(), "{old:?}");
        let new = detect(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM_PROGRAM_VERSION", "466")])).unwrap();
        assert!(new.truecolor && new.emoji_wide, "{new:?}");
    }

    #[test]
    fn multiplexers_narrow_what_the_outer_terminal_offers() {
        let k = detect(&env(&[("TERM_PROGRAM", "ghostty"), ("TMUX", "/tmp/x")])).unwrap();
        assert!(!k.kitty_keyboard && k.quirk.unwrap().starts_with("tmux"));
        let k_pane = detect(&env(&[("TERM_PROGRAM", "ghostty"), ("TMUX_PANE", "%0")])).unwrap();
        assert!(!k_pane.kitty_keyboard && k_pane.quirk.unwrap().starts_with("tmux"));
        let k_term = detect(&env(&[("TERM_PROGRAM", "ghostty"), ("TERM", "tmux-256color")])).unwrap();
        assert!(!k_term.kitty_keyboard && k_term.quirk.unwrap().starts_with("tmux"));
        let s_term = detect(&env(&[("TERM_PROGRAM", "ghostty"), ("TERM", "screen-256color")])).unwrap();
        assert!(!s_term.truecolor && s_term.quirk.unwrap().starts_with("screen"));
        let sty_over_term =
            detect(&env(&[("TERM_PROGRAM", "ghostty"), ("STY", "123.pts-0"), ("TERM", "tmux-256color")])).unwrap();
        assert!(!sty_over_term.truecolor && sty_over_term.quirk.unwrap().starts_with("screen"));
        // Nested TMUX + STY combines screen's truecolor/emoji restriction with tmux's active quirk.
        let tmux_and_sty =
            detect(&env(&[("TERM_PROGRAM", "ghostty"), ("TMUX", "/tmp/x"), ("STY", "123.pts-0")])).unwrap();
        assert!(
            !tmux_and_sty.truecolor && !tmux_and_sty.kitty_keyboard && tmux_and_sty.quirk.unwrap().starts_with("tmux")
        );
        assert_eq!(detect(&env(&[("TERM", "xterm")])), None);
    }

    #[test]
    fn multiplexers_get_a_line_end_margin() {
        assert_eq!(line_end_margin(&env(&[("TERM_PROGRAM", "ghostty")])), 0);
        assert_eq!(line_end_margin(&env(&[("TMUX", "/tmp/tmux-1/default,1,0")])), 1);
        assert_eq!(line_end_margin(&env(&[("TERM", "screen-256color")])), 1);
        assert_eq!(line_end_margin(&env(&[("STY", "123.pts-0")])), 1);
        assert_eq!(line_end_margin(&env(&[("TMUX", "")])), 0, "an empty variable means unset");
    }

    fn fake_terminfo_bytes(magic: u16, bce: bool, ech: Option<&[u8]>) -> Vec<u8> {
        let name = b"test\0";
        let bool_cnt = 29usize;
        let num_cnt = 1usize;
        let str_cnt = 38usize;
        let num_bytes = if magic == 0x021e { 4 } else { 2 };
        let str_tbl: Vec<u8> = match ech {
            Some(seq) => seq.iter().copied().chain([0]).collect(),
            None => Vec::new(),
        };
        let mut out = Vec::new();
        for w in [magic, name.len() as u16, bool_cnt as u16, num_cnt as u16, str_cnt as u16, str_tbl.len() as u16] {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out.extend_from_slice(name);
        let mut bools = vec![0u8; bool_cnt];
        if bce {
            bools[28] = 1;
        }
        out.extend_from_slice(&bools);
        if !out.len().is_multiple_of(2) {
            out.push(0);
        }
        out.extend(std::iter::repeat_n(0u8, num_cnt * num_bytes));
        for idx in 0..str_cnt {
            let off: i16 = if idx == 37 && ech.is_some() { 0 } else { -1 };
            out.extend_from_slice(&off.to_le_bytes());
        }
        out.extend_from_slice(&str_tbl);
        out
    }

    #[test]
    fn supports_bce_ech_checks_both_capabilities_and_defaults_conservatively() {
        let tmp = tempfile::tempdir().unwrap();
        let write_ti = |term: &str, magic: u16, bce: bool, ech: Option<&[u8]>| {
            let path = tmp.path().join(term);
            std::fs::write(&path, fake_terminfo_bytes(magic, bce, ech)).unwrap();
            path
        };
        let linux_path = write_ti("linux", 0x011a, true, Some(b"\x1b[%p1%dX"));
        let dbs: std::collections::HashMap<&str, terminfo::Database> = [
            ("linux", terminfo::Database::from_path(&linux_path).unwrap()),
            (
                "xterm-256color",
                terminfo::Database::from_buffer(fake_terminfo_bytes(0x021e, true, Some(b"\x1b[%p1%dX"))).unwrap(),
            ),
            ("xterm-color", terminfo::Database::from_buffer(fake_terminfo_bytes(0x011a, false, None)).unwrap()),
            ("tmux-256color", terminfo::Database::from_buffer(fake_terminfo_bytes(0x021e, false, None)).unwrap()),
            ("bce-only", terminfo::Database::from_buffer(fake_terminfo_bytes(0x011a, true, None)).unwrap()),
            (
                "ech-only",
                terminfo::Database::from_buffer(fake_terminfo_bytes(0x011a, false, Some(b"\x1b[%p1%dX"))).unwrap(),
            ),
        ]
        .into_iter()
        .collect();
        let lookup = |term: &str| dbs.get(term).cloned();

        // Supported: both bce and ech verified
        assert!(supports_bce_ech_with_db(&env(&[("TERM", "linux")]), lookup));
        assert!(supports_bce_ech_with_db(&env(&[("TERM", "xterm-256color")]), lookup));
        assert!(supports_bce_ech_with_db(&env(&[("GHOSTTY_RESOURCES_DIR", "/r"), ("TERM", "xterm-ghostty")]), lookup));

        // Missing either bce or ech -> false
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "bce-only")]), lookup));
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "ech-only")]), lookup));

        // Unsupported / multiplexers -> false (even if outer terminal supports both)
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "xterm-color")]), lookup));
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "tmux-256color")]), lookup));
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "dumb")]), lookup));
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "xterm-256color"), ("TMUX", "/tmp/x")]), lookup));
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "xterm-256color"), ("STY", "123.pts-0")]), lookup));
        assert!(!supports_bce_ech_with_db(
            &env(&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "Apple_Terminal")]),
            lookup
        ));
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "iTerm.app")]), lookup));
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "xterm-256color"), ("KITTY_WINDOW_ID", "1")]), lookup));

        // Unknown / unset TERM -> conservatively false
        assert!(!supports_bce_ech_with_db(&env(&[("TERM", "unknown-custom-term")]), lookup));
        assert!(!supports_bce_ech_with_db(&env(&[]), lookup));
        assert!(!supports_bce_ech(&env(&[("TERM", "unknown-custom-term")])));
        assert!(!supports_bce_ech(&env(&[])));
    }

    #[test]
    fn resolve_alt_screen_respects_policy_and_excludes_warp_and_dumb_in_auto() {
        let normal = env(&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "ghostty")]);
        let warp = env(&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "WarpTerminal")]);
        let dumb = env(&[("TERM", "dumb")]);
        assert!(resolve_alt_screen("auto", &normal));
        assert!(!resolve_alt_screen("auto", &warp));
        assert!(!resolve_alt_screen("auto", &dumb));
        assert!(resolve_alt_screen("always", &warp));
        assert!(resolve_alt_screen("always", &dumb));
        assert!(!resolve_alt_screen("never", &normal));
    }
}
