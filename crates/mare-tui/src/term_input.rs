//! Raw terminal input helpers: keys typed while the startup background query (OSC 11) owned
//! stdin, and the terminal's replies to that query. Pure functions (tested here).

use crate::tty::{KeyCode, KeyEvent, Modifiers};

/// Keys typed while the startup probe ran are in the same buffer as the terminal's replies:
/// drop every reply — OSC (`ESC ] … BEL|ST`), DCS (`ESC P … ST`, XTGETTCAP), the CSI replies
/// `ESC [ ? … c` (DA1), `ESC [ ? … $ y` (DECRPM), `ESC [ ? … u` (kitty keyboard flags) and the
/// cursor-position report `ESC [ row ; col R` — and keep the rest for replay.
pub fn strip_replies(buf: &[u8]) -> Vec<u8> {
    let st_end = |i: usize| -> usize {
        buf[i..]
            .iter()
            .position(|&b| b == 0x07)
            .map(|p| i + p + 1)
            .into_iter()
            .chain(buf[i..].windows(2).position(|w| w == b"\x1b\\").map(|p| i + p + 2))
            .min()
            .unwrap_or(buf.len())
    };
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if buf[i..].starts_with(b"\x1b]") || buf[i..].starts_with(b"\x1bP") {
            i = st_end(i);
        } else if buf[i..].starts_with(b"\x1b[") {
            // a CSI: parameters up to the final byte
            let fin = buf[i + 2..].iter().position(|b| (0x40..=0x7E).contains(b)).map(|p| i + 2 + p);
            match fin {
                Some(f) => {
                    let params = &buf[i + 2..f];
                    let reply = (params.first() == Some(&b'?') && matches!(buf[f], b'c' | b'y' | b'u'))
                        || (buf[f] == b't' && params.starts_with(b"6;"))
                        || (buf[f] == b'R'
                            && params.contains(&b';')
                            && params.iter().all(|b| b.is_ascii_digit() || *b == b';'));
                    if !reply {
                        out.extend_from_slice(&buf[i..=f]);
                    }
                    i = f + 1;
                }
                None => {
                    out.extend_from_slice(&buf[i..]);
                    i = buf.len();
                }
            }
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    out
}

/// What the startup probe learned (SPEC §6.4.1 capability detection, Bubble Tea `termcap.go`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    /// DECRPM for mode 2026 (synchronized output): Some(supported)
    pub sync: Option<bool>,
    /// DECRPM for mode 2027 (grapheme-cluster widths)
    pub grapheme: Option<bool>,
    /// mode 2027 is on now (DECRPM 1 = set, 3 = permanently set): the terminal measures
    /// grapheme clusters (the width rule, `termcaps::width_method`)
    pub grapheme_set: Option<bool>,
    /// XTGETTCAP `RGB` / `Tc` answered as valid
    pub truecolor: Option<bool>,
    /// kitty keyboard protocol flags (answer to `CSI ? u`)
    pub kitty: Option<u32>,
    /// cursor row (1-based) from the cursor-position report
    pub cursor_row: Option<usize>,
    /// XTVERSION reply (`CSI > q` → `DCS > | name ST`): the terminal's name and version
    pub xtversion: Option<String>,
    /// DA1 attributes (`CSI ? 62 ; 4 ; … c`): 4 = sixel (SPEC §6.5.1, Yazi `emulator.rs`)
    pub da1: Vec<u32>,
    /// cell size in pixels (`CSI 16 t` → `CSI 6 ; h ; w t`), width × height
    pub cell_px: Option<(u32, u32)>,
}

/// Terminals known to answer DECRQM / XTGETTCAP cleanly (others may echo unknown queries).
pub fn query_whitelisted(var: &dyn Fn(&str) -> Option<String>) -> bool {
    let term = var("TERM").unwrap_or_default();
    let prog = var("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
    var("KITTY_WINDOW_ID").is_some()
        || var("WT_SESSION").is_some()
        || ["kitty", "ghostty", "foot", "alacritty", "contour", "rio", "wezterm"].iter().any(|t| term.contains(t))
        || ["ghostty", "wezterm", "iterm.app", "vscode", "rio", "tabby", "contour"].contains(&prog.as_str())
}

/// The probe sequence. Everything is fenced by DA1 (`ESC [ c`), which every terminal answers.
pub fn probe_query(osc11: bool, whitelisted: bool) -> Vec<u8> {
    let mut q = Vec::new();
    if osc11 {
        q.extend_from_slice(b"\x1b]11;?\x1b\\");
    }
    if whitelisted {
        // DECRQM 2026 / 2027; XTGETTCAP RGB (hex 524742) and Tc (hex 5463)
        q.extend_from_slice(b"\x1b[?2026$p\x1b[?2027$p\x1bP+q524742\x1b\\\x1bP+q5463\x1b\\");
    }
    // XTVERSION and the cell's pixel size (image protocol and layout, SPEC §6.5.1), kitty keyboard
    // flags query, cursor position report, DA1 fence (its attributes say whether sixel works)
    q.extend_from_slice(b"\x1b[>q\x1b[16t\x1b[?u\x1b[6n\x1b[c");
    q
}

/// The DA1 reply (`ESC [ ? … c`) fences the probe: every terminal answers it, after the rest.
pub fn probe_complete(buf: &[u8]) -> bool {
    buf.windows(3)
        .rposition(|w| w == b"\x1b[?")
        .is_some_and(|i| buf[i..].iter().skip(3).find(|b| (0x40..=0x7E).contains(*b)) == Some(&b'c'))
}

/// Parse the probe replies (any order, mixed with typed keys).
pub fn parse_probe(buf: &[u8]) -> Probe {
    let s = String::from_utf8_lossy(buf);
    let mut p = Probe::default();
    // CSI replies
    let mut rest: &str = &s;
    while let Some(i) = rest.find("\x1b[") {
        rest = &rest[i + 2..];
        let Some(f) = rest.find(|c: char| ('\x40'..='\x7e').contains(&c)) else { break };
        let (params, fin) = (&rest[..f], rest.as_bytes()[f]);
        match fin {
            b'y' if params.starts_with('?') && params.ends_with('$') => {
                let mut it = params[1..params.len() - 1].split(';');
                let (mode, ps) = (it.next().unwrap_or(""), it.next().and_then(|v| v.parse::<u8>().ok()));
                let ok = ps.map(|v| (1..=3).contains(&v));
                match mode {
                    "2026" => p.sync = ok,
                    "2027" => {
                        p.grapheme = ok;
                        p.grapheme_set = ps.map(|v| v == 1 || v == 3);
                    }
                    _ => {}
                }
            }
            b'u' if params.starts_with('?') => p.kitty = params[1..].parse().ok(),
            b'c' if params.starts_with('?') => {
                p.da1 = params[1..].split(';').filter_map(|v| v.parse().ok()).collect();
            }
            b't' if params.starts_with("6;") => {
                let mut it = params[2..].split(';').filter_map(|v| v.parse::<u32>().ok());
                if let (Some(h), Some(w)) = (it.next(), it.next()) {
                    p.cell_px = Some((w, h));
                }
            }
            b'R' => {
                if let Some((r, _)) = params.split_once(';') {
                    p.cursor_row = r.parse().ok();
                }
            }
            _ => {}
        }
        rest = &rest[f + 1..];
    }
    // XTVERSION: DCS > | text ST
    if let Some(i) = s.find("\x1bP>|") {
        let rest = &s[i + 4..];
        if let Some(j) = rest.find("\x1b\\") {
            p.xtversion = Some(rest[..j].chars().filter(|c| !c.is_control()).collect());
        }
    }
    // XTGETTCAP: DCS 1 + r <hex name> = <hex value> ST (valid) / DCS 0 + r … ST (invalid)
    for name in ["524742", "5463"] {
        if s.contains(&format!("\x1bP1+r{name}")) {
            p.truecolor = Some(true);
        } else if p.truecolor.is_none() && s.contains(&format!("\x1bP0+r{name}")) {
            p.truecolor = Some(false);
        }
    }
    p
}

/// Raw terminal input bytes → key events, for keys typed while the startup background query
/// owned stdin: text, Enter/Tab/Backspace, Ctrl+letter, Alt+key (ESC prefix), and the common
/// CSI / SS3 sequences (arrows, Home/End, Insert/Delete, PgUp/PgDn, with modifiers).
pub fn decode_keys(bytes: &[u8]) -> Vec<KeyEvent> {
    let s = String::from_utf8_lossy(bytes);
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let plain = |c: char| -> Option<KeyEvent> {
        Some(match c {
            '\r' | '\n' => KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
            '\t' => KeyEvent::new(KeyCode::Tab, Modifiers::NONE),
            '\x7f' | '\x08' => KeyEvent::new(KeyCode::Backspace, Modifiers::NONE),
            c @ '\x01'..='\x1a' => KeyEvent::new(KeyCode::Char((b'a' + (c as u8) - 1) as char), Modifiers::CONTROL),
            c if c.is_control() => return None,
            c => KeyEvent::new(KeyCode::Char(c), Modifiers::NONE),
        })
    };
    // xterm modifier parameter: 1 + (shift 1 | alt 2 | ctrl 4)
    let mods = |m: u32| {
        let m = m.saturating_sub(1);
        let mut k = Modifiers::NONE;
        if m & 1 != 0 {
            k |= Modifiers::SHIFT;
        }
        if m & 2 != 0 {
            k |= Modifiers::ALT;
        }
        if m & 4 != 0 {
            k |= Modifiers::CONTROL;
        }
        k
    };
    while i < cs.len() {
        let c = cs[i];
        if c != '\x1b' {
            if let Some(k) = plain(c) {
                out.push(k);
            }
            i += 1;
            continue;
        }
        match cs.get(i + 1) {
            // CSI: ESC [ params final  /  SS3: ESC O final
            Some('[') | Some('O') => {
                let mut j = i + 2;
                while j < cs.len() && (cs[j].is_ascii_digit() || cs[j] == ';') {
                    j += 1;
                }
                let Some(&fin) = cs.get(j) else { break };
                let params: Vec<u32> =
                    cs[i + 2..j].iter().collect::<String>().split(';').filter_map(|p| p.parse().ok()).collect();
                let m = mods(params.get(1).copied().unwrap_or(1));
                let code = match fin {
                    'A' => Some(KeyCode::Up),
                    'B' => Some(KeyCode::Down),
                    'C' => Some(KeyCode::Right),
                    'D' => Some(KeyCode::Left),
                    'H' => Some(KeyCode::Home),
                    'F' => Some(KeyCode::End),
                    'Z' => Some(KeyCode::BackTab),
                    '~' => match params.first().copied().unwrap_or(0) {
                        1 | 7 => Some(KeyCode::Home),
                        2 => Some(KeyCode::Insert),
                        3 => Some(KeyCode::Delete),
                        4 | 8 => Some(KeyCode::End),
                        5 => Some(KeyCode::PageUp),
                        6 => Some(KeyCode::PageDown),
                        _ => None,
                    },
                    _ => None, // other sequences (focus, mouse, …) are dropped
                };
                if let Some(code) = code {
                    out.push(KeyEvent::new(code, m));
                }
                i = j + 1;
            }
            // Alt+key
            Some(&n) if n != '\x1b' => {
                if let Some(mut k) = plain(n) {
                    k.modifiers |= Modifiers::ALT;
                    out.push(k);
                }
                i += 2;
            }
            _ => {
                out.push(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
                i += 1;
            }
        }
    }
    out
}

/// A lone ESC waits briefly before it counts as the Esc key (pi `stdin-buffer.ts`, MIT:
/// 10 ms escape timeout, longer once a sequence has started). termina decodes each read on
/// its own, so an escape sequence split across two reads arrives as Esc followed by plain
/// characters (`[`, `A`): this joins them back into the key they were.
#[derive(Default)]
pub struct EscJoin {
    /// when the pending Esc arrived, and the characters that followed it so far
    pending: Option<(std::time::Instant, String)>,
}

impl EscJoin {
    /// How long a lone ESC waits for the rest of a sequence.
    pub const ESC_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(10);
    /// How long a started sequence (`ESC [`…) waits for its final byte.
    pub const SEQ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);

    /// Feed one key event; returns the events that are now settled, in order.
    pub fn push(&mut self, ev: KeyEvent, now: std::time::Instant) -> Vec<KeyEvent> {
        use crate::tty::KeyEventKind;
        let lone_esc = ev.code == KeyCode::Escape && ev.modifiers.is_empty() && ev.kind == KeyEventKind::Press;
        let Some((at, mut chars)) = self.pending.take() else {
            if lone_esc {
                self.pending = Some((now, String::new()));
                return Vec::new();
            }
            return vec![ev];
        };
        let joinable = match ev.code {
            KeyCode::Char(c) => {
                ev.kind == KeyEventKind::Press
                    && (ev.modifiers - Modifiers::SHIFT).is_empty()
                    && c.is_ascii()
                    && now <= at + Self::SEQ_TIMEOUT
            }
            _ => false,
        };
        if !joinable {
            let mut out = Self::settle_all(chars);
            out.extend(self.push(ev, now));
            return out;
        }
        if let KeyCode::Char(c) = ev.code {
            chars.push(c);
        }
        match Self::complete(&chars) {
            Some(true) => decode_keys(format!("\x1b{chars}").as_bytes()),
            Some(false) => Self::settle_all(chars),
            None => {
                self.pending = Some((at, chars));
                Vec::new()
            }
        }
    }

    /// Whether `ESC chars` is a complete sequence (Some(true)), can't be one (Some(false)),
    /// or may still be one (None).
    fn complete(chars: &str) -> Option<bool> {
        let mut it = chars.chars();
        match it.next()? {
            '[' | 'O' => {
                for c in it {
                    if c.is_ascii_digit() || c == ';' {
                        continue;
                    }
                    return Some(('\x40'..='\x7e').contains(&c));
                }
                None
            }
            // ESC + a printable key = Alt+key (legacy encoding)
            c if !c.is_control() => Some(true),
            _ => Some(false),
        }
    }

    /// Give up joining: the Esc key, then the characters as typed.
    fn settle_all(chars: String) -> Vec<KeyEvent> {
        let mut out = vec![KeyEvent::new(KeyCode::Escape, Modifiers::NONE)];
        out.extend(chars.chars().map(|c| KeyEvent::new(KeyCode::Char(c), Modifiers::NONE)));
        out
    }

    /// When the pending Esc must be settled even if nothing else arrives.
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.pending
            .as_ref()
            .map(|(at, chars)| *at + if chars.is_empty() { Self::ESC_TIMEOUT } else { Self::SEQ_TIMEOUT })
    }

    /// Settle the pending Esc now (its deadline passed, or a non-key event arrived).
    pub fn flush(&mut self) -> Vec<KeyEvent> {
        self.pending.take().map(|(_, chars)| Self::settle_all(chars)).unwrap_or_default()
    }
}

/// `ESC ] 11 ; rgb:RRRR/GGGG/BBBB` (1–4 hex digits per channel) → background RGB (0–255).
pub fn parse_osc11(reply: &str) -> Option<[u8; 3]> {
    let rgb = reply.split("rgb:").nth(1)?;
    let mut parts = rgb.split('/').map(|p| {
        let hex: String = p.chars().take_while(char::is_ascii_hexdigit).collect();
        let max = (1u32 << (4 * hex.len().clamp(1, 4))) - 1;
        u32::from_str_radix(&hex, 16).ok().map(|v| (v as f32 / max as f32 * 255.0).round() as u8)
    });
    Some([parts.next()??, parts.next()??, parts.next()??])
}

/// Dark background? (relative luminance < 0.5)
pub fn is_dark([r, g, b]: [u8; 3]) -> bool {
    (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0 < 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::{KeyCode, Modifiers};

    #[test]
    fn decode_typed_keys() {
        // "hi", Left, Ctrl+Right, Alt+b, Delete, Ctrl+a, Enter
        let ks = decode_keys(b"hi\x1b[D\x1b[1;5C\x1bb\x1b[3~\x01\r");
        let got: Vec<(KeyCode, Modifiers)> = ks.iter().map(|k| (k.code, k.modifiers)).collect();
        assert_eq!(
            got,
            vec![
                (KeyCode::Char('h'), Modifiers::NONE),
                (KeyCode::Char('i'), Modifiers::NONE),
                (KeyCode::Left, Modifiers::NONE),
                (KeyCode::Right, Modifiers::CONTROL),
                (KeyCode::Char('b'), Modifiers::ALT),
                (KeyCode::Delete, Modifiers::NONE),
                (KeyCode::Char('a'), Modifiers::CONTROL),
                (KeyCode::Enter, Modifiers::NONE),
            ]
        );
    }

    #[test]
    fn probe_replies_are_parsed_and_stripped_from_typed_keys() {
        let buf = b"h\x1b[?2026;2$y\x1b[?2027;0$y\x1bP1+r524742=382F382F38\x1b\\i\x1b[?1u\x1b[12;1R\x1b[D\x1bP>|foot(1.16.2)\x1b\\\x1b[6;20;10t\x1b[?62;4;22c";
        let p = parse_probe(buf);
        assert_eq!(
            p,
            Probe {
                sync: Some(true),
                grapheme: Some(false),
                grapheme_set: Some(false),
                truecolor: Some(true),
                kitty: Some(1),
                cursor_row: Some(12),
                xtversion: Some("foot(1.16.2)".into()),
                da1: vec![62, 4, 22],
                cell_px: Some((10, 20)),
            }
        );
        // typed `h`, `i` and the Left arrow survive; every reply is gone
        assert_eq!(strip_replies(buf), b"hi\x1b[D");
        assert_eq!(parse_probe(b"\x1b[3;7R\x1b[?62c").kitty, None, "no kitty answer: legacy keys");
        // mode 2027: 1 / 3 = on (clusters measured), 2 = known but off
        let on = parse_probe(b"\x1b[?2027;1$y\x1b[?62c");
        assert_eq!((on.grapheme, on.grapheme_set), (Some(true), Some(true)));
        let off = parse_probe(b"\x1b[?2027;2$y\x1b[?62c");
        assert_eq!((off.grapheme, off.grapheme_set), (Some(true), Some(false)));
    }

    #[test]
    fn the_probe_is_complete_once_the_da1_fence_arrived() {
        assert!(!probe_complete(b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?1u"));
        assert!(!probe_complete(b"\x1b[?2026;2$y"), "a DECRPM is not the fence");
        assert!(probe_complete(b"\x1b[?2026;2$y\x1b[12;1R\x1b[?62;22c"));
    }

    #[test]
    fn typed_bytes_survive_the_query() {
        let buf = b"go\x1b]11;rgb:0000/0000/0000\x1b\\\r\x1b[?62;22c";
        assert_eq!(strip_replies(buf), b"go\r");
    }

    #[test]
    fn split_escape_sequences_are_joined() {
        use std::time::{Duration, Instant};
        let k = |c| KeyEvent::new(c, Modifiers::NONE);
        let t0 = Instant::now();
        let mut j = EscJoin::default();
        // ESC | [ | A across three reads: one Up key
        assert!(j.push(k(KeyCode::Escape), t0).is_empty());
        assert_eq!(j.deadline(), Some(t0 + EscJoin::ESC_TIMEOUT));
        assert!(j.push(k(KeyCode::Char('[')), t0 + Duration::from_millis(2)).is_empty());
        assert_eq!(j.push(k(KeyCode::Char('A')), t0 + Duration::from_millis(3)), vec![k(KeyCode::Up)]);
        assert_eq!(j.deadline(), None);
        // modified arrows: ESC [ 1 ; 5 C
        j.push(k(KeyCode::Escape), t0);
        let mut out = Vec::new();
        for c in "[1;5C".chars() {
            out.extend(j.push(k(KeyCode::Char(c)), t0 + Duration::from_millis(1)));
        }
        assert_eq!(out, vec![KeyEvent::new(KeyCode::Right, Modifiers::CONTROL)]);
        // ESC then a letter within the window: Alt+letter (legacy encoding)
        j.push(k(KeyCode::Escape), t0);
        assert_eq!(j.push(k(KeyCode::Char('b')), t0), vec![KeyEvent::new(KeyCode::Char('b'), Modifiers::ALT)]);
        // a lone Esc settles at its deadline
        j.push(k(KeyCode::Escape), t0);
        assert_eq!(j.flush(), vec![k(KeyCode::Escape)]);
        // Esc followed by a letter typed later: two keys
        j.push(k(KeyCode::Escape), t0);
        assert_eq!(
            j.push(k(KeyCode::Char('x')), t0 + Duration::from_millis(80)),
            vec![k(KeyCode::Escape), k(KeyCode::Char('x'))]
        );
        // Esc followed by another key kind: Esc first, then that key
        j.push(k(KeyCode::Escape), t0);
        assert_eq!(j.push(k(KeyCode::Enter), t0), vec![k(KeyCode::Escape), k(KeyCode::Enter)]);
        // Esc Esc: the first settles, the second waits
        j.push(k(KeyCode::Escape), t0);
        assert_eq!(j.push(k(KeyCode::Escape), t0), vec![k(KeyCode::Escape)]);
        assert_eq!(j.flush(), vec![k(KeyCode::Escape)]);
        // other keys pass straight through
        assert_eq!(j.push(k(KeyCode::Char('q')), t0), vec![k(KeyCode::Char('q'))]);
    }

    #[test]
    fn osc11_luminance() {
        assert_eq!(parse_osc11("\x1b]11;rgb:1c1c/1c1c/1c1c\x1b\\\x1b[?62;c"), Some([28, 28, 28]));
        assert!(is_dark([28, 28, 28]));
        assert_eq!(parse_osc11("\x1b]11;rgb:ffff/ffff/f0f0\x07"), Some([255, 255, 240]));
        assert!(!is_dark([255, 255, 240]));
        assert_eq!(parse_osc11("\x1b]11;rgb:fa/fa/fa\x07"), Some([250, 250, 250]));
        assert_eq!(parse_osc11("\x1b[?1;2c"), None, "DA1 only: terminal has no OSC 11");
    }
}
