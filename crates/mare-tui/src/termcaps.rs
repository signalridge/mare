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
    // an empty variable (e.g. `TMUX=` left behind) means unset
    let var = |k: &str| var(k).filter(|v| !v.is_empty());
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
    // multiplexers sit in between: their own width tables and escape filtering
    if var("TMUX").is_some() {
        c.kitty_keyboard = false;
        c.graphemes = false;
        c.bce = false;
        c.ech = false;
        c.quirk = Some("tmux: own width table and escape filtering (truecolor needs terminal-features RGB)");
    } else if var("STY").is_some() {
        c.truecolor = false;
        c.emoji_wide = false;
        c.kitty_keyboard = false;
        c.graphemes = false;
        c.bce = false;
        c.ech = false;
        c.quirk = Some("screen: no truecolor, outdated width tables");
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
    mare_shared::ansi::has_tmux_session(var) || mare_shared::ansi::is_tmux_term(var)
}

fn is_screen(var: &dyn Fn(&str) -> Option<String>) -> bool {
    mare_shared::ansi::has_screen_session(var) || mare_shared::ansi::is_screen_term(var)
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
/// selectable trailing space padding (mirroring Neovim `tui.c:564,570,1321-1327`).
///
/// Defaults conservatively to `false` when the terminal or capabilities are unknown.
pub fn supports_bce_ech(var: &dyn Fn(&str) -> Option<String>) -> bool {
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
        if let Some((bce, ech)) = terminfo_bce_ech(&term, &var_non_empty) {
            return bce && ech;
        }
    }
    detected.is_some_and(|c| c.bce && c.ech)
}

fn terminfo_bce_ech(term: &str, var: &dyn Fn(&str) -> Option<String>) -> Option<(bool, bool)> {
    if term.is_empty() || term.contains('/') || term.contains('\\') || term == "." || term == ".." {
        return None;
    }
    let first_byte = *term.as_bytes().first()?;
    let first_char = term.chars().next()?;
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Some(ti) = var("TERMINFO") {
        dirs.push(std::path::PathBuf::from(ti));
    } else {
        if let Some(ti_dirs) = var("TERMINFO_DIRS") {
            for entry in ti_dirs.split(':') {
                let path = if entry.is_empty() { "/usr/share/terminfo" } else { entry };
                dirs.push(std::path::PathBuf::from(path));
            }
        }
        if let Some(home) = var("HOME") {
            dirs.push(std::path::PathBuf::from(home).join(".terminfo"));
        }
        for sys in ["/etc/terminfo", "/lib/terminfo", "/usr/share/terminfo"] {
            dirs.push(std::path::PathBuf::from(sys));
        }
    }
    let char_sub = first_char.to_string();
    let hex_sub = format!("{first_byte:02x}");
    for dir in dirs {
        for sub in [&char_sub, &hex_sub] {
            let path = dir.join(sub).join(term);
            if let Ok(bytes) = std::fs::read(&path) {
                return parse_terminfo_bce_ech(&bytes);
            }
        }
    }
    None
}

/// Parse compiled ncurses terminfo binary (`term(5)`) for `back_color_erase` (bool 28) and
/// `erase_chars` (`CSI ... X`, string 37).
fn parse_terminfo_bce_ech(data: &[u8]) -> Option<(bool, bool)> {
    const MAGIC_16: u16 = 0x011a; // octal 0432
    const MAGIC_32: u16 = 0x021e; // octal 01036
    const BOOL_BACK_COLOR_ERASE: usize = 28;
    const STR_ERASE_CHARS: usize = 37;

    let le_u16 = |off: usize| -> Option<u16> {
        let b: [u8; 2] = data.get(off..off.checked_add(2)?)?.try_into().ok()?;
        Some(u16::from_le_bytes(b))
    };
    let le_i16 = |off: usize| -> Option<i16> {
        let b: [u8; 2] = data.get(off..off.checked_add(2)?)?.try_into().ok()?;
        Some(i16::from_le_bytes(b))
    };

    let magic = le_u16(0)?;
    let num_bytes = match magic {
        MAGIC_16 => 2usize,
        MAGIC_32 => 4usize,
        _ => return None,
    };
    let names_sz = le_u16(2)? as usize;
    let bool_cnt = le_u16(4)? as usize;
    let num_cnt = le_u16(6)? as usize;
    let str_cnt = le_u16(8)? as usize;
    let str_tbl_sz = le_u16(10)? as usize;

    let bool_start = 12usize.checked_add(names_sz)?;
    let bools = data.get(bool_start..bool_start.checked_add(bool_cnt)?)?;
    // `1` is present/true; `0` is false and `255` (`-1`) is cancelled/absent.
    let bce = bools.get(BOOL_BACK_COLOR_ERASE).copied() == Some(1);

    let mut pos = bool_start + bool_cnt;
    if !pos.is_multiple_of(2) {
        pos += 1;
    }
    pos = pos.checked_add(num_cnt.checked_mul(num_bytes)?)?;
    let str_offs_start = pos;
    let str_tbl_start = str_offs_start.checked_add(str_cnt.checked_mul(2)?)?;
    let str_tbl = data.get(str_tbl_start..str_tbl_start.checked_add(str_tbl_sz)?)?;

    let ech = if STR_ERASE_CHARS < str_cnt {
        let off = le_i16(str_offs_start + STR_ERASE_CHARS * 2)?;
        if off >= 0 {
            let tail = str_tbl.get(off as usize..)?;
            let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
            let seq = &tail[..end];
            seq.starts_with(b"\x1b[") && seq.ends_with(b"X")
        } else {
            false
        }
    } else {
        false
    };
    Some((bce, ech))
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
            let sub = tmp.path().join(&term[..1]);
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(term), fake_terminfo_bytes(magic, bce, ech)).unwrap();
        };
        write_ti("linux", 0x011a, true, Some(b"\x1b[%p1%dX"));
        write_ti("xterm-256color", 0x021e, true, Some(b"\x1b[%p1%dX"));
        write_ti("xterm-color", 0x011a, false, None);
        write_ti("tmux-256color", 0x021e, false, None);
        write_ti("bce-only", 0x011a, true, None);
        write_ti("ech-only", 0x011a, false, Some(b"\x1b[%p1%dX"));
        let ti = tmp.path().to_str().unwrap();

        // Supported: both bce and ech verified
        assert!(supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "linux")])));
        assert!(supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "xterm-256color")])));
        assert!(supports_bce_ech(&env(&[
            ("TERMINFO", ti),
            ("GHOSTTY_RESOURCES_DIR", "/r"),
            ("TERM", "xterm-ghostty")
        ])));

        // Missing either bce or ech -> false
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "bce-only")])));
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "ech-only")])));

        // Unsupported / multiplexers -> false (even if outer terminal supports both)
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "xterm-color")])));
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "tmux-256color")])));
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "dumb")])));
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "xterm-256color"), ("TMUX", "/tmp/x")])));
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "xterm-256color"), ("STY", "123.pts-0")])));
        assert!(!supports_bce_ech(&env(&[
            ("TERMINFO", ti),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Apple_Terminal"),
        ])));
        assert!(!supports_bce_ech(&env(&[
            ("TERMINFO", ti),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "iTerm.app")
        ])));
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "xterm-256color"), ("KITTY_WINDOW_ID", "1")])));

        // Unknown / unset TERM -> conservatively false
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti), ("TERM", "unknown-custom-term")])));
        assert!(!supports_bce_ech(&env(&[("TERMINFO", ti)])));
    }
}
