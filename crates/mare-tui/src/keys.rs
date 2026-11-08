//! Key event <-> canonical string conversion ("ctrl+t", "shift+enter", ...).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn code_name(code: KeyCode) -> Option<String> {
    Some(match code {
        KeyCode::Esc => "esc".into(),
        KeyCode::Enter => "enter".into(),
        KeyCode::Tab => "tab".into(),
        KeyCode::BackTab => "tab".into(),
        KeyCode::Backspace => "backspace".into(),
        KeyCode::Delete => "delete".into(),
        KeyCode::Insert => "insert".into(),
        KeyCode::Up => "up".into(),
        KeyCode::Down => "down".into(),
        KeyCode::Left => "left".into(),
        KeyCode::Right => "right".into(),
        KeyCode::Home => "home".into(),
        KeyCode::End => "end".into(),
        KeyCode::PageUp => "pageup".into(),
        KeyCode::PageDown => "pagedown".into(),
        KeyCode::F(n) => format!("f{n}"),
        KeyCode::Char(' ') => "space".into(),
        KeyCode::Char(c) => c.to_lowercase().to_string(),
        _ => return None,
    })
}

/// Canonical string for a key event: modifiers in order ctrl, alt, shift, super, then key.
pub fn key_to_string(ev: &KeyEvent) -> String {
    let mut mods = ev.modifiers;
    if ev.code == KeyCode::BackTab {
        mods |= KeyModifiers::SHIFT;
    }
    // Uppercase chars imply shift; normalize "A" -> "shift+a".
    if let KeyCode::Char(c) = ev.code
        && c.is_uppercase()
    {
        mods |= KeyModifiers::SHIFT;
    }
    let mut out = String::new();
    if mods.contains(KeyModifiers::CONTROL) {
        out.push_str("ctrl+");
    }
    if mods.contains(KeyModifiers::ALT) {
        out.push_str("alt+");
    }
    if mods.contains(KeyModifiers::SHIFT) {
        // shift on a non-letter printable char is already reflected in the char itself
        let printable_symbol = matches!(ev.code, KeyCode::Char(c) if !c.is_alphabetic() && c != ' ');
        if !printable_symbol {
            out.push_str("shift+");
        }
    }
    if mods.contains(KeyModifiers::SUPER) {
        out.push_str("super+");
    }
    out.push_str(&code_name(ev.code).unwrap_or_else(|| "unknown".into()));
    out
}

/// Parse a binding string into key code + modifiers. Case-insensitive.
/// Accepts `ctrl+x`, `c-x`, `C-x`, `M-x` (alt), `S-x`, aliases (escape, return, cr, del, ...).
pub fn parse_key(s: &str) -> Option<(KeyCode, KeyModifiers)> {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return None;
    }
    let mut mods = KeyModifiers::NONE;
    // Split on '+' or '-' but keep a trailing literal '+'/'-' key.
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if (c == '+' || c == '-') && !cur.is_empty() && i + 1 < chars.len() {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    let key = parts.pop()?;
    for m in parts {
        match m.as_str() {
            "ctrl" | "control" | "c" | "ctl" => mods |= KeyModifiers::CONTROL,
            "alt" | "meta" | "m" | "opt" | "option" | "a" => mods |= KeyModifiers::ALT,
            "shift" | "s" => mods |= KeyModifiers::SHIFT,
            "super" | "cmd" | "command" | "win" | "d" => mods |= KeyModifiers::SUPER,
            _ => return None,
        }
    }
    let code = match key.as_str() {
        "esc" | "escape" => KeyCode::Esc,
        "enter" | "return" | "cr" | "ret" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backtab" => {
            mods |= KeyModifiers::SHIFT;
            KeyCode::Tab
        }
        "backspace" | "bs" | "bksp" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" | "pgdown" => KeyCode::PageDown,
        "space" | "spc" => KeyCode::Char(' '),
        k if k.len() > 1 && k.starts_with('f') && k[1..].parse::<u8>().is_ok() => KeyCode::F(k[1..].parse().ok()?),
        k => {
            let mut it = k.chars();
            let c = it.next()?;
            if it.next().is_some() {
                return None;
            }
            KeyCode::Char(c)
        }
    };
    Some((code, mods))
}

/// Does `ev` match the binding string?
pub fn matches(ev: &KeyEvent, binding: &str) -> bool {
    let Some((code, mods)) = parse_key(binding) else {
        return false;
    };
    let Some((ecode, emods)) = parse_key(&key_to_string(ev)) else {
        return false;
    };
    code == ecode && mods == emods
}

/// "<C-t>" / "C-t" / "Ctrl+T" → canonical "ctrl+t".
pub fn normalize_key(k: &str) -> String {
    let inner = k.trim().trim_start_matches('<').trim_end_matches('>');
    match parse_key(inner) {
        Some((code, mods)) => key_to_string(&KeyEvent::new(code, mods)),
        None => inner.to_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    #[test]
    fn to_string() {
        assert_eq!(key_to_string(&k(KeyCode::Char('t'), KeyModifiers::CONTROL)), "ctrl+t");
        assert_eq!(key_to_string(&k(KeyCode::Enter, KeyModifiers::SHIFT)), "shift+enter");
        assert_eq!(key_to_string(&k(KeyCode::BackTab, KeyModifiers::SHIFT)), "shift+tab");
        assert_eq!(key_to_string(&k(KeyCode::Char('P'), KeyModifiers::CONTROL | KeyModifiers::SHIFT)), "ctrl+shift+p");
        assert_eq!(key_to_string(&k(KeyCode::Char(' '), KeyModifiers::NONE)), "space");
        assert_eq!(key_to_string(&k(KeyCode::F(1), KeyModifiers::NONE)), "f1");
        assert_eq!(key_to_string(&k(KeyCode::Esc, KeyModifiers::NONE)), "esc");
    }

    #[test]
    fn parse_roundtrip() {
        assert_eq!(parse_key("Ctrl+T"), Some((KeyCode::Char('t'), KeyModifiers::CONTROL)));
        assert_eq!(parse_key("C-x"), Some((KeyCode::Char('x'), KeyModifiers::CONTROL)));
        assert_eq!(parse_key("M-b"), Some((KeyCode::Char('b'), KeyModifiers::ALT)));
        assert_eq!(parse_key("escape"), Some((KeyCode::Esc, KeyModifiers::NONE)));
        assert_eq!(parse_key("return"), Some((KeyCode::Enter, KeyModifiers::NONE)));
        assert_eq!(parse_key("ctrl++"), Some((KeyCode::Char('+'), KeyModifiers::CONTROL)));
        assert_eq!(parse_key("f12"), Some((KeyCode::F(12), KeyModifiers::NONE)));
        assert_eq!(parse_key("hyper+x"), None);
    }

    #[test]
    fn matching() {
        assert!(matches(&k(KeyCode::Char('t'), KeyModifiers::CONTROL), "ctrl+t"));
        assert!(matches(&k(KeyCode::BackTab, KeyModifiers::SHIFT), "shift+tab"));
        assert!(matches(&k(KeyCode::Char('P'), KeyModifiers::CONTROL | KeyModifiers::SHIFT), "ctrl+shift+p"));
        assert!(!matches(&k(KeyCode::Char('t'), KeyModifiers::NONE), "ctrl+t"));
        assert!(matches(&k(KeyCode::Esc, KeyModifiers::NONE), "Escape"));
    }
}
