//! Raw terminal input helpers: keys typed while the startup background query (OSC 11) owned
//! stdin, and the terminal's replies to that query. Pure functions (tested here).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Keys typed while the query ran are in the same buffer as the replies: drop the OSC 11 reply
/// (`ESC ] … BEL|ST`) and the DA1 reply (`ESC [ ? … c`), keep the rest for replay.
pub fn strip_replies(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if buf[i..].starts_with(b"\x1b]") {
            let end = buf[i..]
                .iter()
                .position(|&b| b == 0x07)
                .map(|p| i + p + 1)
                .or_else(|| buf[i..].windows(2).position(|w| w == b"\x1b\\").map(|p| i + p + 2));
            i = end.unwrap_or(buf.len());
        } else if buf[i..].starts_with(b"\x1b[?") {
            i = buf[i..].iter().position(|&b| b == b'c').map(|p| i + p + 1).unwrap_or(buf.len());
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    out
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
            '\r' | '\n' => KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            '\t' => KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            '\x7f' | '\x08' => KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            c @ '\x01'..='\x1a' => KeyEvent::new(KeyCode::Char((b'a' + (c as u8) - 1) as char), KeyModifiers::CONTROL),
            c if c.is_control() => return None,
            c => KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        })
    };
    // xterm modifier parameter: 1 + (shift 1 | alt 2 | ctrl 4)
    let mods = |m: u32| {
        let m = m.saturating_sub(1);
        let mut k = KeyModifiers::NONE;
        if m & 1 != 0 {
            k |= KeyModifiers::SHIFT;
        }
        if m & 2 != 0 {
            k |= KeyModifiers::ALT;
        }
        if m & 4 != 0 {
            k |= KeyModifiers::CONTROL;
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
                    k.modifiers |= KeyModifiers::ALT;
                    out.push(k);
                }
                i += 2;
            }
            _ => {
                out.push(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                i += 1;
            }
        }
    }
    out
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
    use crossterm::event::{KeyCode, KeyModifiers};

    #[test]
    fn decode_typed_keys() {
        // "hi", Left, Ctrl+Right, Alt+b, Delete, Ctrl+a, Enter
        let ks = decode_keys(b"hi\x1b[D\x1b[1;5C\x1bb\x1b[3~\x01\r");
        let got: Vec<(KeyCode, KeyModifiers)> = ks.iter().map(|k| (k.code, k.modifiers)).collect();
        assert_eq!(
            got,
            vec![
                (KeyCode::Char('h'), KeyModifiers::NONE),
                (KeyCode::Char('i'), KeyModifiers::NONE),
                (KeyCode::Left, KeyModifiers::NONE),
                (KeyCode::Right, KeyModifiers::CONTROL),
                (KeyCode::Char('b'), KeyModifiers::ALT),
                (KeyCode::Delete, KeyModifiers::NONE),
                (KeyCode::Char('a'), KeyModifiers::CONTROL),
                (KeyCode::Enter, KeyModifiers::NONE),
            ]
        );
    }

    #[test]
    fn typed_bytes_survive_the_query() {
        let buf = b"go\x1b]11;rgb:0000/0000/0000\x1b\\\r\x1b[?62;22c";
        assert_eq!(strip_replies(buf), b"go\r");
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
