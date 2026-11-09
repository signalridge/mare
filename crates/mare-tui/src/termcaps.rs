//! Static terminal capability table (SPEC §5.1 "终端能力表"): what each known terminal supports,
//! looked up from environment variables before the startup probe confirms it. Ported from jcode
//! `docs/TERMINAL_CAPABILITIES.md` (MIT, see THIRD_PARTY_NOTICES.md). `terminal_caps` in init.lua
//! and the `ui/caps` event still override what this table says.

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
    TermCaps { name, truecolor, emoji_wide, kitty_keyboard: kitty, bracketed_paste: true, quirk }
}

/// Terminal.app versions from macOS Tahoe (26) on draw truecolor and wide emoji; earlier ones
/// clamp RGB to 256 colours and draw many emoji one cell wide (jcode table). The version is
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
                caps("Terminal.app", true, true, false, None)
            } else {
                caps(
                    "Terminal.app (before macOS Tahoe)",
                    false,
                    false,
                    false,
                    Some("no truecolor (RGB clamped to 256 colours); many emoji drawn one cell wide"),
                )
            }
        }
        "iTerm.app" => caps("iTerm2", true, true, true, None),
        "ghostty" => caps("Ghostty", true, true, true, None),
        "WezTerm" => caps("WezTerm", true, true, true, None),
        "WarpTerminal" => {
            caps("Warp", true, true, false, Some("its block UI intercepts paste, mouse and the alternate screen"))
        }
        "vscode" => caps("VS Code terminal", true, true, true, Some("emoji width depends on the editor font")),
        _ => {
            if var("KITTY_WINDOW_ID").is_some() || term == "xterm-kitty" {
                caps("kitty", true, true, true, None)
            } else if var("GHOSTTY_RESOURCES_DIR").is_some() {
                caps("Ghostty", true, true, true, None)
            } else if var("WEZTERM_EXECUTABLE").is_some() || var("WEZTERM_PANE").is_some() {
                caps("WezTerm", true, true, true, None)
            } else if var("ALACRITTY_SOCKET").is_some() || var("ALACRITTY_WINDOW_ID").is_some() || term == "alacritty" {
                caps("Alacritty", true, true, true, None)
            } else if var("WT_SESSION").is_some() {
                caps("Windows Terminal", true, true, false, Some("ConPTY can drop rapid escape sequences"))
            } else if var("KONSOLE_VERSION").is_some() {
                caps("Konsole", true, true, false, Some("reflow on resize can briefly corrupt the display"))
            } else if var("VTE_VERSION").is_some() {
                caps("GNOME Terminal (VTE)", true, true, false, None)
            } else {
                return None;
            }
        }
    };
    // multiplexers sit in between: their own width tables and escape filtering
    if var("TMUX").is_some() {
        c.kitty_keyboard = false;
        c.quirk = Some("tmux: own width table and escape filtering (truecolor needs terminal-features RGB)");
    } else if var("STY").is_some() {
        c.truecolor = false;
        c.emoji_wide = false;
        c.kitty_keyboard = false;
        c.quirk = Some("screen: no truecolor, outdated width tables");
    }
    Some(c)
}

/// Cells kept free at the end of every row (SPEC §8.1 字符宽度: "tmux 和 screen 有自己的宽度表，
/// 行尾留余量"): a multiplexer measures characters with its own (often older) width table, so a
/// row the renderer thinks fills the line exactly can wrap there and shift the live area. One
/// cell absorbs a single disagreement (an emoji or an ambiguous-width glyph counted 1 by mare and
/// 2 by tmux). Zero elsewhere.
pub fn line_end_margin(var: &dyn Fn(&str) -> Option<String>) -> usize {
    let var = |k: &str| var(k).filter(|v| !v.is_empty());
    let term = var("TERM").unwrap_or_default();
    let tmux = var("TMUX").is_some() || term.starts_with("tmux");
    let screen = var("STY").is_some() || term.starts_with("screen");
    usize::from(tmux || screen)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
