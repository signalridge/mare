//! Raw terminal input helpers: keys typed while the startup background query (OSC 11) owned
//! stdin, and the terminal's replies to that query. Pure functions (tested here).

use crate::tty::{KeyCode, KeyEvent, KeyEventKind, Modifiers};

/// How long a lone ESC waits for the rest of a sequence.
pub const ESC_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);
/// How long a started sequence (`ESC [` / `ESC ]` / `ESC P` / `ESC _`…) waits for its end.
pub const SEQ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
/// Maximum bytes buffered for one split sequence before dropping a malformed/unterminated reply.
pub const MAX_SEQ_LEN: usize = 1024;

/// Maximum unfinished escape tail carried across the startup probe handoff.
pub const MAX_PROBE_HANDOFF_BYTES: usize = MAX_SEQ_LEN;

/// Split raw startup probe bytes into `(typed_bytes, unfinished_tail)`: strips complete terminal
/// replies (`OSC`, `DCS`, `APC`, `DA1`, `DECRPM`, kitty flags, cell size, DEC 2031, `CPR`),
/// keeps typed user input in `typed_bytes`, and preserves a bounded unfinished trailing escape
/// sequence in `unfinished_tail` so the live decoder can continue it across the probe handoff.
pub fn strip_replies_with_tail(buf: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let st_end = |i: usize, allow_bel: bool| -> Option<usize> {
        let bel = allow_bel.then(|| buf[i..].iter().position(|&b| b == 0x07).map(|p| i + p + 1)).flatten();
        let cancel = buf[i..].iter().position(|&b| b == 0x18 || b == 0x1a).map(|p| i + p + 1);
        let st = buf[i..].windows(2).position(|w| w == b"\x1b\\").map(|p| i + p + 2);
        [bel, cancel, st].into_iter().flatten().min()
    };
    let is_csi_reply = |params: &[u8], fin_byte: u8| -> bool {
        (params.first() == Some(&b'?')
            && (matches!(fin_byte, b'c' | b'y' | b'u') || (fin_byte == b'n' && params.starts_with(b"?997;"))))
            || (fin_byte == b't' && params.starts_with(b"6;"))
            || (fin_byte == b'R' && params.contains(&b';') && params.iter().all(|b| b.is_ascii_digit() || *b == b';'))
    };
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if buf[i..].starts_with(b"\x1b]") || buf[i..].starts_with(b"\x1bP") || buf[i..].starts_with(b"\x1b_") {
            let allow_bel = buf[i..].starts_with(b"\x1b]");
            if let Some(end) = st_end(i, allow_bel) {
                i = end;
            } else {
                let tail = &buf[i..];
                let carried = if tail.len() <= MAX_PROBE_HANDOFF_BYTES {
                    tail.to_vec()
                } else {
                    // Carry a bounded prefix so the live decoder immediately enters its
                    // overflow-discard control state, preserving a trailing ESC only when present.
                    let mut prefix = tail[..MAX_PROBE_HANDOFF_BYTES].to_vec();
                    if tail.ends_with(b"\x1b") {
                        prefix[MAX_PROBE_HANDOFF_BYTES - 1] = b'\x1b';
                    } else if prefix[MAX_PROBE_HANDOFF_BYTES - 1] == b'\x1b' {
                        prefix[MAX_PROBE_HANDOFF_BYTES - 1] = b' ';
                    }
                    prefix
                };
                return (out, carried);
            }
        } else if buf[i..].starts_with(b"\x1b\x1b[") {
            let fin = buf[i + 3..].iter().position(|b| (0x40..=0x7E).contains(b)).map(|p| i + 3 + p);
            match fin {
                Some(f) => {
                    if is_csi_reply(&buf[i + 3..f], buf[f]) {
                        out.push(b'\x1b');
                    } else {
                        out.extend_from_slice(&buf[i..=f]);
                    }
                    i = f + 1;
                }
                None => {
                    let tail = &buf[i..];
                    let carried = if tail.len() <= MAX_PROBE_HANDOFF_BYTES { tail.to_vec() } else { Vec::new() };
                    return (out, carried);
                }
            }
        } else if buf[i..].starts_with(b"\x1b[") {
            // a CSI: parameters up to the final byte
            let fin = buf[i + 2..].iter().position(|b| (0x40..=0x7E).contains(b)).map(|p| i + 2 + p);
            match fin {
                Some(f) => {
                    if !is_csi_reply(&buf[i + 2..f], buf[f]) {
                        out.extend_from_slice(&buf[i..=f]);
                    }
                    i = f + 1;
                }
                None => {
                    let tail = &buf[i..];
                    let carried = if tail.len() <= MAX_PROBE_HANDOFF_BYTES { tail.to_vec() } else { Vec::new() };
                    return (out, carried);
                }
            }
        } else if (i + 3 == buf.len() && &buf[i..] == b"\x1b\x1bO")
            || (i + 2 == buf.len() && (&buf[i..] == b"\x1bO" || &buf[i..] == b"\x1b\x1b"))
            || (i + 1 == buf.len() && buf[i] == b'\x1b')
        {
            return (out, buf[i..].to_vec());
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    (out, Vec::new())
}

/// Keys typed while the startup probe ran are in the same buffer as the terminal's replies:
/// drop every reply — OSC (`ESC ] … BEL|ST`), DCS (`ESC P … ST`, XTGETTCAP), the CSI replies
/// `ESC [ ? … c` (DA1), `ESC [ ? … $ y` (DECRPM), `ESC [ ? … u` (kitty keyboard flags) and the
/// cursor-position report `ESC [ row ; col R` — and keep the rest for replay.
pub fn strip_replies(buf: &[u8]) -> Vec<u8> {
    strip_replies_with_tail(buf).0
}

/// What the startup probe learned.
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
    /// DA1 attributes (`CSI ? 62; 4; … c`): 4 = sixel
    pub da1: Vec<u32>,
    /// cell size in pixels (`CSI 16 t` → `CSI 6 ; h ; w t`), width × height
    pub cell_px: Option<(u32, u32)>,
    /// DEC 2031 color-scheme report (`CSI ? 997 ; 1 n` = dark, `2` = light)
    pub theme_dark: Option<bool>,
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

/// OSC 11 dynamic background color query (ST-terminated).
pub const OSC11_QUERY: &[u8] = b"\x1b]11;?\x1b\\";

/// DEC 2031 color-scheme status query (`CSI ? 996 n` -> `CSI ? 997 ; 1|2 n`).
pub const COLOR_SCHEME_QUERY: &[u8] = b"\x1b[?996n";

/// Whether a multiplexer session answers `CSI ?996n` with its own light/dark mode
/// (`CSI ?997;Pn n`) while forwarding OSC 11 to the host terminal (currently Zellij),
/// so its color-scheme report outranks the host background's luminance.
pub fn multiplexer_owns_color_scheme(var: &dyn Fn(&str) -> Option<String>) -> bool {
    mare_shared::ansi::has_zellij_session(var)
}

/// The probe sequence. Everything is fenced by DA1 (`ESC [ c`), which every terminal answers.
pub fn probe_query(osc11: bool, whitelisted: bool, scheme_owner: bool) -> Vec<u8> {
    let mut q = Vec::new();
    if osc11 {
        q.extend_from_slice(OSC11_QUERY);
    }
    if scheme_owner {
        q.extend_from_slice(COLOR_SCHEME_QUERY);
    }
    if whitelisted {
        // DECRQM 2026 / 2027; XTGETTCAP RGB (hex 524742) and Tc (hex 5463)
        q.extend_from_slice(b"\x1b[?2026$p\x1b[?2027$p\x1bP+q524742\x1b\\\x1bP+q5463\x1b\\");
    }
    // XTVERSION and the cell's pixel size, kitty keyboard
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
            b'n' if params.starts_with("?997;") => match &params[5..] {
                "1" => p.theme_dark = Some(true),
                "2" => p.theme_dark = Some(false),
                _ => {}
            },
            b'c' if params.starts_with('?') => {
                p.da1 = params[1..].split(';').filter_map(|v| v.parse().ok()).collect();
            }
            b't' if params.starts_with("6;") => {
                let mut it = params[2..].split(';').filter_map(|v| v.parse::<u32>().ok());
                if let (Some(h), Some(w)) = (it.next(), it.next())
                    && w > 0
                    && h > 0
                {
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

/// Capability update extracted from an in-band `termina::Event` escape reply (late replies
/// arriving after the startup probe budget or replies to an in-band re-probe).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EscapeProbe {
    pub rgb: Option<[u8; 3]>,
    pub probe: Probe,
    pub saw_da1: bool,
}

/// Extract terminal capability / background / cursor-position data from a `tty::Event` escape reply.
pub fn parse_escape_event(ev: &crate::tty::Event) -> Option<EscapeProbe> {
    let crate::tty::Event::Termina(raw) = ev else {
        return None;
    };
    parse_termina_escape(raw)
}

/// Extract terminal capability / background / cursor-position data from a parsed `termina::Event`.
pub fn parse_termina_escape(ev: &termina::Event) -> Option<EscapeProbe> {
    use termina::escape::{csi, osc};
    let mut out = EscapeProbe::default();
    let mut any = false;
    match ev {
        termina::Event::Csi(csi::Csi::Keyboard(csi::Keyboard::ReportFlags(flags))) => {
            out.probe.kitty = Some(flags.bits() as u32);
            any = true;
        }
        termina::Event::Csi(csi::Csi::Cursor(csi::Cursor::ActivePositionReport { line, .. })) => {
            out.probe.cursor_row = Some(line.get() as usize);
            any = true;
        }
        termina::Event::Csi(csi::Csi::Mode(csi::Mode::ReportDecPrivateMode { mode, setting })) => {
            let code = match *mode {
                csi::DecPrivateMode::Code(c) => c as u16,
                csi::DecPrivateMode::Unspecified(n) => n,
            };
            let ok = matches!(
                setting,
                csi::DecModeSetting::Set | csi::DecModeSetting::Reset | csi::DecModeSetting::PermanentlySet
            );
            let set = matches!(setting, csi::DecModeSetting::Set | csi::DecModeSetting::PermanentlySet);
            match code {
                2026 => {
                    out.probe.sync = Some(ok);
                    any = true;
                }
                2027 => {
                    out.probe.grapheme = Some(ok);
                    out.probe.grapheme_set = Some(set);
                    any = true;
                }
                _ => {}
            }
        }
        termina::Event::Csi(csi::Csi::Mode(csi::Mode::ReportTheme(theme))) => {
            let dark = matches!(theme, csi::ThemeMode::Dark);
            out.rgb = Some(if dark { [0, 0, 0] } else { [255, 255, 255] });
            out.probe.theme_dark = Some(dark);
            any = true;
        }
        termina::Event::Csi(csi::Csi::Window(win)) => {
            if let csi::Window::ReportCellSizePixelsResponse { width: Some(w), height: Some(h) } = win.as_ref()
                && *w > 0
                && *h > 0
            {
                out.probe.cell_px = Some((*w as u32, *h as u32));
                any = true;
            }
        }
        termina::Event::Csi(csi::Csi::Device(csi::Device::DeviceAttributes(()))) => {
            out.saw_da1 = true;
            any = true;
        }
        termina::Event::Osc(osc::Osc::ChangeDynamicColors(osc::DynamicColorNumber::TextBackgroundColor, colors)) => {
            if let Some(osc::ColorOrQuery::Color(c)) = colors.first() {
                out.rgb = Some([c.red, c.green, c.blue]);
                any = true;
            }
        }
        _ => {}
    }
    any.then_some(out)
}

/// Decode raw terminal bytes buffered during the startup probe using the shared [`LiveDecoder`]
/// (single input decoder for live input and startup replay: preserves bracketed paste
/// `Event::Paste`, `FocusIn`/`FocusOut`, mouse, Kitty CSI-u `base_layout_key`, and xterm
/// `modifyOtherKeys` while filtering terminal protocol responses).
pub fn decode_events(bytes: &[u8]) -> Vec<crate::tty::Event> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let mut decoder = crate::live_input::LiveDecoder::default();
    let mut decoded = Vec::new();
    decoder.feed_at(bytes, false, std::time::Instant::now(), &mut decoded);
    decoder.flush_esc(&mut decoded);
    decoded.into_iter().filter(|ev| !ev.is_escape()).collect()
}

fn csi_modifiers(m: u32) -> Modifiers {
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
    if m & 8 != 0 {
        k |= Modifiers::SUPER;
    }
    k
}

fn csi_u_code(cp: u32) -> Option<KeyCode> {
    Some(match cp {
        27 => KeyCode::Escape,
        13 => KeyCode::Enter,
        9 => KeyCode::Tab,
        127 | 8 => KeyCode::Backspace,
        c if c >= 0x20 && c != 0x7f && !(0xE000..=0xF8FF).contains(&c) => KeyCode::Char(char::from_u32(c)?),
        _ => return None,
    })
}

/// Decode the parameter body of an xterm `modifyOtherKeys` sequence (`27 ; <mods> ; <codepoint>`).
fn decode_xterm_modify_other_keys_body(body: &str) -> Option<KeyEvent> {
    if body.bytes().any(|b| !b.is_ascii_digit() && b != b';' && b != b':') {
        return None;
    }
    let mut parts = body.split(';');
    let first = parts.next()?.split(':').next()?.parse::<u32>().ok()?;
    if first != 27 {
        return None;
    }
    let mod_val = parts.next()?.split(':').next()?.parse::<u32>().ok()?;
    let cp = parts.next()?.split(':').next()?.parse::<u32>().ok()?;
    let code = csi_u_code(cp)?;
    Some(KeyEvent::new(code, csi_modifiers(mod_val)))
}

/// Map the final byte of an unmodified CSI/SS3 arrow sequence (`A`..=`D`) to its [`KeyCode`].
pub(crate) fn legacy_arrow_code(b: u8) -> Option<KeyCode> {
    match b {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        _ => None,
    }
}

/// Decode an xterm `modifyOtherKeys` sequence (`CSI 27 ; <mods> ; <codepoint> ~`), used by
/// terminals like WezTerm and tmux extended-keys for Shift+Tab, Ctrl+Enter, Shift+Enter, etc.
pub(crate) fn decode_xterm_modify_other_keys(seq: &[u8]) -> Option<KeyEvent> {
    if seq.len() < 7 || !seq.starts_with(b"\x1b[") || !seq.ends_with(b"~") {
        return None;
    }
    let body = std::str::from_utf8(&seq[2..seq.len() - 1]).ok()?;
    decode_xterm_modify_other_keys_body(body)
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
            c @ '\x1c'..='\x1f' => KeyEvent::new(KeyCode::Char((b'4' + (c as u8) - 0x1c) as char), Modifiers::CONTROL),
            c if c.is_control() => return None,
            c => KeyEvent::new(KeyCode::Char(c), Modifiers::NONE),
        })
    };
    // xterm / kitty modifier parameter: 1 + (shift 1 | alt 2 | ctrl 4 | super 8)
    let mods = csi_modifiers;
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
            // CSI: ESC [ (0x30..=0x3F)* (0x20..=0x2F)* (0x40..=0x7E)
            Some('[') => {
                let mut j = i + 2;
                while j < cs.len() && ('\x30'..='\x3f').contains(&cs[j]) {
                    j += 1;
                }
                while j < cs.len() && ('\x20'..='\x2f').contains(&cs[j]) {
                    j += 1;
                }
                let Some(&fin) = cs.get(j) else { break };
                if !('\x40'..='\x7e').contains(&fin) {
                    i = j;
                    continue;
                }
                let raw: String = cs[i + 2..j].iter().collect();
                // Private/intermediate sequences (mouse SGR `<`, kitty reply `?`, etc.) are discarded.
                if raw.bytes().any(|b| !b.is_ascii_digit() && b != b';' && b != b':') {
                    i = j + 1;
                    continue;
                }
                if fin == 'u' {
                    let mut fields = raw.split(';');
                    let code_field = fields.next().unwrap_or("");
                    let mod_field = fields.next();
                    let mut cp_parts = code_field.split(':');
                    let cp = cp_parts.next().and_then(|s| s.parse::<u32>().ok());
                    let shifted = cp_parts.next().filter(|s| !s.is_empty()).and_then(|s| s.parse::<u32>().ok());
                    let base = cp_parts.next().filter(|s| !s.is_empty()).and_then(|s| s.parse::<u32>().ok());

                    let (m_val, ev_type) = match mod_field {
                        Some(mf) => {
                            let mut mp = mf.split(':');
                            let mv =
                                mp.next().filter(|s| !s.is_empty()).and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
                            let et = mp.next().filter(|s| !s.is_empty()).and_then(|s| s.parse::<u32>().ok());
                            (mv, et)
                        }
                        None => (1, None),
                    };
                    let m = mods(m_val);
                    let use_shifted = m.contains(Modifiers::SHIFT)
                        && !m.intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER);
                    let effective_cp = if use_shifted { shifted.or(cp) } else { cp };
                    if let Some(code) = effective_cp.and_then(csi_u_code) {
                        let base_key = base.and_then(char::from_u32).filter(|b| !b.is_control());
                        let mut ev = KeyEvent::new(code, m).with_base_layout_key(base_key);
                        ev.kind = match ev_type {
                            Some(2) => KeyEventKind::Repeat,
                            Some(3) => KeyEventKind::Release,
                            _ => KeyEventKind::Press,
                        };
                        out.push(ev);
                    }
                    i = j + 1;
                    continue;
                }
                if fin == '~' && raw.starts_with("27;") {
                    if let Some(key) = decode_xterm_modify_other_keys_body(&raw) {
                        out.push(key);
                    }
                    i = j + 1;
                    continue;
                }
                let params: Vec<u32> = raw
                    .split(';')
                    .filter_map(|p| p.split(':').next().filter(|s| !s.is_empty()).and_then(|s| s.parse().ok()))
                    .collect();
                let m = mods(params.get(1).copied().unwrap_or(1));
                let f1_to_4_prefix = params.is_empty() || params.first() == Some(&1);
                let code = match fin {
                    'A' => Some(KeyCode::Up),
                    'B' => Some(KeyCode::Down),
                    'C' => Some(KeyCode::Right),
                    'D' => Some(KeyCode::Left),
                    'H' => Some(KeyCode::Home),
                    'F' => Some(KeyCode::End),
                    'Z' => Some(KeyCode::BackTab),
                    'P' if f1_to_4_prefix => Some(KeyCode::Function(1)),
                    'Q' if f1_to_4_prefix => Some(KeyCode::Function(2)),
                    'R' if f1_to_4_prefix => Some(KeyCode::Function(3)),
                    'S' if f1_to_4_prefix => Some(KeyCode::Function(4)),
                    '~' => match params.first().copied().unwrap_or(0) {
                        1 | 7 => Some(KeyCode::Home),
                        2 => Some(KeyCode::Insert),
                        3 => Some(KeyCode::Delete),
                        4 | 8 => Some(KeyCode::End),
                        5 => Some(KeyCode::PageUp),
                        6 => Some(KeyCode::PageDown),
                        11 => Some(KeyCode::Function(1)),
                        12 => Some(KeyCode::Function(2)),
                        13 => Some(KeyCode::Function(3)),
                        14 => Some(KeyCode::Function(4)),
                        15 => Some(KeyCode::Function(5)),
                        17 => Some(KeyCode::Function(6)),
                        18 => Some(KeyCode::Function(7)),
                        19 => Some(KeyCode::Function(8)),
                        20 => Some(KeyCode::Function(9)),
                        21 => Some(KeyCode::Function(10)),
                        23 => Some(KeyCode::Function(11)),
                        24 => Some(KeyCode::Function(12)),
                        _ => None,
                    },
                    _ => None, // other sequences (focus, mouse, …) are dropped
                };
                if let Some(code) = code {
                    out.push(KeyEvent::new(code, m));
                }
                i = j + 1;
            }
            // SS3: ESC O [params] final (arrows, Home/End, F1-F4)
            Some('O') => {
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
                    'P' => Some(KeyCode::Function(1)),
                    'Q' => Some(KeyCode::Function(2)),
                    'R' => Some(KeyCode::Function(3)),
                    'S' => Some(KeyCode::Function(4)),
                    _ => None,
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
            // Legacy Escape-prefixed arrows (`ESC ESC [ A..D` or `ESC ESC O A..D`) -> Alt+Arrow.
            Some(&'\x1b') => {
                if let Some(&intro @ ('[' | 'O')) = cs.get(i + 2)
                    && let Some(&fin) = cs.get(i + 3)
                    && fin.is_ascii()
                    && let Some(code) = legacy_arrow_code(fin as u8)
                {
                    let _ = intro;
                    out.push(KeyEvent::new(code, Modifiers::ALT));
                    i += 4;
                } else {
                    out.push(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
                    i += 1;
                }
            }
            _ => {
                out.push(KeyEvent::new(KeyCode::Escape, Modifiers::NONE));
                i += 1;
            }
        }
    }
    out
}

#[cfg(any(test, feature = "test-support"))]
/// Output of [`EscJoin::push_with_replies`]: settled key events plus any reassembled
/// in-band terminal replies (`OSC`, `DCS`, `APC`, or `CSI` probe/CPR replies) that must
/// route to the terminal reply parser instead of key handling.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EscJoinOutput {
    pub keys: Vec<KeyEvent>,
    pub reply_bytes: Vec<Vec<u8>>,
}

#[cfg(any(test, feature = "test-support"))]
/// A lone ESC waits briefly before it counts as the Esc key (MIT:
/// 10 ms escape timeout, longer once a sequence has started). termina decodes each read on
/// its own, so an escape sequence split across two reads arrives as Esc followed by plain
/// characters (`[`, `A`): this joins them back into the key they were, and buffers split
/// in-band replies (`OSC`/`DCS`/`APC`/`CSI`) so their bytes never leak as typed keys or `Ctrl+G`.
#[derive(Default)]
pub struct EscJoin {
    /// when the pending Esc (or latest sequence byte) arrived, and the characters after ESC so far
    pending: Option<(std::time::Instant, String)>,
    /// true once an active string reply (`OSC`/`DCS`/`APC`) exceeds `MAX_SEQ_LEN`; remaining
    /// body bytes are discarded until ST/BEL or timeout instead of leaking as editor keys.
    overflowed: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl EscJoin {
    pub const ESC_TIMEOUT: std::time::Duration = crate::term_input::ESC_TIMEOUT;
    pub const SEQ_TIMEOUT: std::time::Duration = crate::term_input::SEQ_TIMEOUT;
    pub const MAX_SEQ_LEN: usize = crate::term_input::MAX_SEQ_LEN;

    /// Feed one key event; returns the key events that are now settled, in order.
    pub fn push(&mut self, ev: KeyEvent, now: std::time::Instant) -> Vec<KeyEvent> {
        self.push_with_replies(ev, now).keys
    }

    /// Feed one key event; returns settled key events and any reassembled in-band terminal replies.
    pub fn push_with_replies(&mut self, ev: KeyEvent, now: std::time::Instant) -> EscJoinOutput {
        use crate::tty::KeyEventKind;
        let lone_esc = ev.code == KeyCode::Escape && ev.modifiers.is_empty() && ev.kind == KeyEventKind::Press;
        let Some((at, mut chars)) = self.pending.take() else {
            if lone_esc {
                self.pending = Some((now, String::new()));
                return EscJoinOutput::default();
            }
            return EscJoinOutput { keys: vec![ev], reply_bytes: Vec::new() };
        };
        let timeout = if chars.is_empty() { Self::ESC_TIMEOUT } else { Self::SEQ_TIMEOUT };
        let within_timeout = now <= at + timeout;

        // Buffered string reply (OSC `]`, DCS `P`, APC `_`) waiting for ST (`ESC \`) or BEL (`\x07`).
        if let Some(intro @ (']' | 'P' | '_')) = chars.chars().next() {
            if !within_timeout {
                self.overflowed = false;
                let mut out = EscJoinOutput { keys: Self::flush_chars(chars), reply_bytes: Vec::new() };
                let next = self.push_with_replies(ev, now);
                out.keys.extend(next.keys);
                out.reply_bytes.extend(next.reply_bytes);
                return out;
            }
            let press = ev.kind == KeyEventKind::Press;
            let is_bel = intro == ']'
                && press
                && ev.modifiers == Modifiers::CONTROL
                && matches!(ev.code, KeyCode::Char('g' | 'G'));
            let is_alt_st = press && ev.modifiers == Modifiers::ALT && ev.code == KeyCode::Char('\\');
            if chars.ends_with('\x1b') {
                if press && (ev.modifiers - Modifiers::SHIFT).is_empty() && ev.code == KeyCode::Char('\\') {
                    if self.overflowed {
                        self.overflowed = false;
                        return EscJoinOutput::default();
                    }
                    chars.push('\\');
                    return Self::finish_sequence(chars);
                }
                // Trailing ESC was not followed by `\`: drop truncated reply and treat ESC as fresh.
                self.overflowed = false;
                self.pending = Some((now, String::new()));
                return self.push_with_replies(ev, now);
            }
            if is_bel {
                if self.overflowed {
                    self.overflowed = false;
                    return EscJoinOutput::default();
                }
                chars.push('\x07');
                return Self::finish_sequence(chars);
            }
            if is_alt_st {
                if self.overflowed {
                    self.overflowed = false;
                    return EscJoinOutput::default();
                }
                chars.push_str("\x1b\\");
                return Self::finish_sequence(chars);
            }
            if lone_esc {
                if self.overflowed || chars.len() >= Self::MAX_SEQ_LEN {
                    self.overflowed = true;
                    chars.truncate(Self::MAX_SEQ_LEN.saturating_sub(1));
                }
                chars.push('\x1b');
                self.pending = Some((now, chars));
                return EscJoinOutput::default();
            }
            if let KeyCode::Char(c) = ev.code
                && press
                && (ev.modifiers - Modifiers::SHIFT).is_empty()
                && c.is_ascii()
                && !c.is_control()
            {
                if !self.overflowed && chars.len() + 1 < Self::MAX_SEQ_LEN {
                    chars.push(c);
                } else {
                    self.overflowed = true;
                }
                // Overlong reply keeps consuming until ST/BEL or timeout rather than leaking as editor text.
                self.pending = Some((now, chars));
                return EscJoinOutput::default();
            }
            self.overflowed = false;
            let mut out = EscJoinOutput { keys: Self::flush_chars(chars), reply_bytes: Vec::new() };
            let next = self.push_with_replies(ev, now);
            out.keys.extend(next.keys);
            out.reply_bytes.extend(next.reply_bytes);
            return out;
        }

        let joinable = match ev.code {
            KeyCode::Char(c) => {
                ev.kind == KeyEventKind::Press
                    && (ev.modifiers - Modifiers::SHIFT).is_empty()
                    && c.is_ascii()
                    && within_timeout
            }
            _ => false,
        };
        if !joinable {
            let mut out = EscJoinOutput { keys: Self::settle_all(chars), reply_bytes: Vec::new() };
            let next = self.push_with_replies(ev, now);
            out.keys.extend(next.keys);
            out.reply_bytes.extend(next.reply_bytes);
            return out;
        }
        if let KeyCode::Char(c) = ev.code {
            chars.push(c);
        }
        match Self::complete(&chars) {
            Some(true) => Self::finish_sequence(chars),
            Some(false) => EscJoinOutput { keys: Self::settle_all(chars), reply_bytes: Vec::new() },
            None => {
                if chars.len() < Self::MAX_SEQ_LEN {
                    self.pending = Some((now, chars));
                }
                EscJoinOutput::default()
            }
        }
    }

    fn finish_sequence(chars: String) -> EscJoinOutput {
        let raw = format!("\x1b{chars}");
        let stripped = strip_replies(raw.as_bytes());
        if stripped.is_empty() {
            return EscJoinOutput { keys: Vec::new(), reply_bytes: vec![raw.into_bytes()] };
        }
        EscJoinOutput { keys: decode_keys(&stripped), reply_bytes: Vec::new() }
    }

    /// Whether `ESC chars` is a complete sequence (Some(true)), can't be one (Some(false)),
    /// or may still be one (None).
    fn complete(chars: &str) -> Option<bool> {
        let mut it = chars.chars();
        match it.next()? {
            '[' => {
                let mut seen_intermediate = false;
                for c in it {
                    if !seen_intermediate && ('\x30'..='\x3f').contains(&c) {
                        continue;
                    }
                    if ('\x20'..='\x2f').contains(&c) {
                        seen_intermediate = true;
                        continue;
                    }
                    return Some(('\x40'..='\x7e').contains(&c));
                }
                None
            }
            'O' => {
                for c in it {
                    if c.is_ascii_digit() || c == ';' {
                        continue;
                    }
                    return Some(('\x40'..='\x7e').contains(&c));
                }
                None
            }
            // Known terminal string-reply introducers (`OSC`, `DCS`, `APC`): wait for ST or BEL.
            ']' | 'P' | '_' => None,
            // ESC + a printable key = Alt+key (legacy encoding)
            c if !c.is_control() => Some(true),
            _ => Some(false),
        }
    }

    /// Flush a pending sequence on timeout or non-joinable event: a lone string-reply introducer
    /// (`ESC ]`/`ESC P`/`ESC _`) with no body still settles as `Alt+<char>`, whereas a partial
    /// reply body that never terminated is dropped instead of leaking into the editor.
    fn flush_chars(chars: String) -> Vec<KeyEvent> {
        if matches!(chars.as_str(), "]" | "P" | "_") {
            return decode_keys(format!("\x1b{chars}").as_bytes());
        }
        if matches!(chars.chars().next(), Some(']' | 'P' | '_')) {
            return Vec::new();
        }
        Self::settle_all(chars)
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
        self.overflowed = false;
        self.pending.take().map(|(_, chars)| Self::flush_chars(chars)).unwrap_or_default()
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
        // "hi", Left, Ctrl+Right, Alt+b, Delete, Ctrl+a, Ctrl+7 (0x1f), Enter
        let ks = decode_keys(b"hi\x1b[D\x1b[1;5C\x1bb\x1b[3~\x01\x1f\r");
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
                (KeyCode::Char('7'), Modifiers::CONTROL),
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
                theme_dark: None,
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
    fn decode_events_preserves_bracketed_paste_and_focus_without_splitting_lines() {
        let events = decode_events(b"a\x1b[200~line1\rline2\x1b[201~\x1b[O\x1b[I");
        assert!(
            matches!(
                events.as_slice(),
                [
                    crate::tty::Event::Key(k),
                    crate::tty::Event::Paste(p),
                    crate::tty::Event::FocusOut,
                    crate::tty::Event::FocusIn
                ] if k.code == KeyCode::Char('a') && p == "line1\rline2"
            ),
            "unexpected decoded events: {events:?}"
        );
    }

    #[test]
    fn parse_escape_event_extracts_late_probe_replies() {
        let mut parser = termina::Parser::default();
        parser
            .parse(b"\x1b[?1u\x1b[7;1R\x1b[?2026;1$y\x1b[?2027;1$y\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;4c", false);
        let mut got = EscapeProbe::default();
        while let Some(raw) = parser.pop() {
            let ev = crate::tty::Event::from(raw);
            if let Some(ep) = parse_escape_event(&ev) {
                if ep.rgb.is_some() {
                    got.rgb = ep.rgb;
                }
                if ep.probe.kitty.is_some() {
                    got.probe.kitty = ep.probe.kitty;
                }
                if ep.probe.cursor_row.is_some() {
                    got.probe.cursor_row = ep.probe.cursor_row;
                }
                if ep.probe.sync.is_some() {
                    got.probe.sync = ep.probe.sync;
                }
                if ep.probe.grapheme.is_some() {
                    got.probe.grapheme = ep.probe.grapheme;
                }
                if ep.probe.grapheme_set.is_some() {
                    got.probe.grapheme_set = ep.probe.grapheme_set;
                }
                got.saw_da1 |= ep.saw_da1;
            }
        }
        assert_eq!(got.probe.kitty, Some(1));
        assert_eq!(got.probe.cursor_row, Some(7));
        assert_eq!(got.probe.sync, Some(true));
        assert_eq!((got.probe.grapheme, got.probe.grapheme_set), (Some(true), Some(true)));
        assert_eq!(got.rgb, Some([255, 255, 255]));
        assert!(got.saw_da1);

        let cell_ev = crate::tty::Event::from(termina::Event::Csi(termina::escape::csi::Csi::Window(Box::new(
            termina::escape::csi::Window::ReportCellSizePixelsResponse { width: Some(10), height: Some(20) },
        ))));
        assert_eq!(parse_escape_event(&cell_ev).and_then(|e| e.probe.cell_px), Some((10, 20)));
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

    #[test]
    fn decodes_csi_u_fkeys_and_discards_unrecognized_csi() {
        // SGR mouse report must be dropped, not injected as text.
        assert!(decode_keys(b"\x1b[<0;12;3M").is_empty());
        // Kitty CSI-u with Cyrillic 'с' (1089) + base_layout_key 'c' (99) + Ctrl (5).
        let ks = decode_keys(b"\x1b[1089::99;5u");
        assert_eq!(ks.len(), 1);
        assert_eq!(ks[0].code, KeyCode::Char('с'));
        assert_eq!(ks[0].modifiers, Modifiers::CONTROL);
        assert_eq!(ks[0].base_layout_key, Some('c'));
        assert!(crate::keys::is_ctrl_c(&ks[0]));

        // F1-F12 across SS3 and CSI ~ forms.
        let fkeys: Vec<KeyCode> = decode_keys(b"\x1bOP\x1b[15~\x1b[24;5~").into_iter().map(|e| e.code).collect();
        assert_eq!(fkeys, vec![KeyCode::Function(1), KeyCode::Function(5), KeyCode::Function(12)]);
    }

    #[test]
    fn lone_esc_respects_esc_timeout_before_seq_timeout() {
        use std::time::{Duration, Instant};
        let k = |c| KeyEvent::new(c, Modifiers::NONE);
        let t0 = Instant::now();
        let mut j = EscJoin::default();
        assert!(j.push(k(KeyCode::Escape), t0).is_empty());
        // Between ESC_TIMEOUT (50 ms) and SEQ_TIMEOUT (100 ms): settles as Esc + 'x', not Alt+x.
        let between = EscJoin::ESC_TIMEOUT + Duration::from_millis(10);
        assert!(between < EscJoin::SEQ_TIMEOUT);
        assert_eq!(j.push(k(KeyCode::Char('x')), t0 + between), vec![k(KeyCode::Escape), k(KeyCode::Char('x'))]);
    }

    #[test]
    fn esc_join_preserves_delayed_csi_fragments_within_esc_timeout() {
        use std::time::{Duration, Instant};
        let k = |c| KeyEvent::new(c, Modifiers::NONE);
        let t0 = Instant::now();
        let mut j = EscJoin::default();
        assert!(j.push(k(KeyCode::Escape), t0).is_empty());
        assert!(j.push(k(KeyCode::Char('[')), t0 + Duration::from_millis(20)).is_empty());
        assert!(j.push(k(KeyCode::Char('5')), t0 + Duration::from_millis(40)).is_empty());
        assert_eq!(j.push(k(KeyCode::Char('~')), t0 + Duration::from_millis(60)), vec![k(KeyCode::PageUp)]);
    }

    #[test]
    fn strip_replies_with_tail_carries_incomplete_sequences_within_budget() {
        assert_eq!(strip_replies_with_tail(b"hi\x1b[?62;22c\x1bP>|Wez"), (b"hi".to_vec(), b"\x1bP>|Wez".to_vec()));
        assert_eq!(
            strip_replies_with_tail(b"\x1b[?62;22c\x1b]11;rgb:1c1c/"),
            (Vec::new(), b"\x1b]11;rgb:1c1c/".to_vec())
        );
        assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b[6;20;"), (Vec::new(), b"\x1b[6;20;".to_vec()));
        assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b"), (Vec::new(), b"\x1b".to_vec()));
        assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b\x1b"), (Vec::new(), b"\x1b\x1b".to_vec()));
        assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b\x1bO"), (Vec::new(), b"\x1b\x1bO".to_vec()));
        assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b\x1b["), (Vec::new(), b"\x1b\x1b[".to_vec()));
        assert_eq!(strip_replies_with_tail(b"\x1b\x1b[?62;22c"), (b"\x1b".to_vec(), Vec::new()));
        assert_eq!(strip_replies_with_tail(b"\x1b\x1b[?2026;2$y"), (b"\x1b".to_vec(), Vec::new()));
        assert_eq!(strip_replies_with_tail(b"\x1b\x1b[1;5R"), (b"\x1b".to_vec(), Vec::new()));
        assert_eq!(strip_replies_with_tail(b"\x1b\x1b[A"), (b"\x1b\x1b[A".to_vec(), Vec::new()));
        assert_eq!(strip_replies_with_tail(b"\x1bP>|partial\x18typed\x1b[?62;22c"), (b"typed".to_vec(), Vec::new()));
        assert_eq!(strip_replies_with_tail(b"\x1b]11;part\x1aok\x1b[?62;22c"), (b"ok".to_vec(), Vec::new()));
        let mut overlong = b"\x1bP>|".to_vec();
        overlong.resize(MAX_PROBE_HANDOFF_BYTES + 10, b'x');
        let (typed, tail) = strip_replies_with_tail(&overlong);
        assert!(typed.is_empty());
        assert_eq!(tail.len(), MAX_PROBE_HANDOFF_BYTES);
        assert!(tail.starts_with(b"\x1bP>|"));

        overlong.push(b'\x1b');
        let (typed_esc, tail_esc) = strip_replies_with_tail(&overlong);
        assert!(typed_esc.is_empty());
        assert_eq!(tail_esc.len(), MAX_PROBE_HANDOFF_BYTES);
        assert!(tail_esc.ends_with(b"\x1b"));

        let mut overlong_csi = b"\x1b[".to_vec();
        overlong_csi.resize(MAX_PROBE_HANDOFF_BYTES + 10, b'1');
        assert_eq!(strip_replies_with_tail(&overlong_csi), (Vec::new(), Vec::new()));
    }

    #[test]
    fn decode_keys_maps_legacy_esc_prefixed_arrows_to_alt_arrows() {
        assert_eq!(
            decode_keys(b"\x1b\x1b[D\x1b\x1b[C\x1b\x1bOA\x1b\x1bOB"),
            vec![
                KeyEvent::new(KeyCode::Left, Modifiers::ALT),
                KeyEvent::new(KeyCode::Right, Modifiers::ALT),
                KeyEvent::new(KeyCode::Up, Modifiers::ALT),
                KeyEvent::new(KeyCode::Down, Modifiers::ALT),
            ]
        );
    }

    #[test]
    fn esc_join_reassembles_split_osc_dcs_apc_and_cpr_replies_without_leaking_keys() {
        use std::time::{Duration, Instant};
        let k = |c| KeyEvent::new(c, Modifiers::NONE);
        let t0 = Instant::now();
        let mut j = EscJoin::default();
        let run_seq = |j: &mut EscJoin, seq: Vec<(KeyEvent, u64)>| -> (Vec<KeyEvent>, Vec<Vec<u8>>) {
            let mut keys = Vec::new();
            let mut replies = Vec::new();
            for (ev, dt_ms) in seq {
                let out = j.push_with_replies(ev, t0 + Duration::from_millis(dt_ms));
                keys.extend(out.keys);
                replies.extend(out.reply_bytes);
            }
            (keys, replies)
        };

        // 1) Split OSC 11 ending with BEL (termina decodes BEL as Ctrl+G): must become a reply,
        //    never Alt+], never typed text, and never Ctrl+G.
        let mut seq = vec![(k(KeyCode::Escape), 0)];
        for (idx, c) in "]11;rgb:1c1c/1c1c/1c1c".chars().enumerate() {
            seq.push((k(KeyCode::Char(c)), (idx as u64) + 1));
        }
        seq.push((KeyEvent::new(KeyCode::Char('g'), Modifiers::CONTROL), 25));
        let (keys, replies) = run_seq(&mut j, seq);
        assert!(keys.is_empty(), "split OSC 11 leaked keys: {keys:?}");
        assert_eq!(replies, vec![b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07".to_vec()]);
        assert_eq!(parse_osc11(&String::from_utf8_lossy(&replies[0])), Some([28, 28, 28]));

        // 2) Split OSC 11 ending with ST (`ESC` + `\`) and DCS ending with `Alt+\`.
        let mut seq = vec![(k(KeyCode::Escape), 100)];
        for c in "]11;rgb:ffff/ffff/ffff".chars() {
            seq.push((k(KeyCode::Char(c)), 101));
        }
        seq.push((k(KeyCode::Escape), 102));
        seq.push((k(KeyCode::Char('\\')), 103));
        let (keys, replies) = run_seq(&mut j, seq);
        assert!(keys.is_empty(), "split OSC 11 (ST) leaked keys: {keys:?}");
        assert_eq!(replies, vec![b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\".to_vec()]);

        let mut seq = vec![(k(KeyCode::Escape), 200)];
        for c in "P>|foot(1.16.2)".chars() {
            seq.push((k(KeyCode::Char(c)), 201));
        }
        seq.push((KeyEvent::new(KeyCode::Char('\\'), Modifiers::ALT), 202));
        let (keys, replies) = run_seq(&mut j, seq);
        assert!(keys.is_empty(), "split DCS leaked keys: {keys:?}");
        assert_eq!(replies, vec![b"\x1bP>|foot(1.16.2)\x1b\\".to_vec()]);
        assert_eq!(parse_probe(&replies[0]).xtversion.as_deref(), Some("foot(1.16.2)"));

        // 3) Split APC (e.g. Kitty graphics reply).
        let mut seq = vec![(k(KeyCode::Escape), 300)];
        for c in "_Gi=1;OK".chars() {
            seq.push((k(KeyCode::Char(c)), 301));
        }
        seq.push((k(KeyCode::Escape), 302));
        seq.push((k(KeyCode::Char('\\')), 303));
        let (keys, replies) = run_seq(&mut j, seq);
        assert!(keys.is_empty(), "split APC leaked keys: {keys:?}");
        assert_eq!(replies, vec![b"\x1b_Gi=1;OK\x1b\\".to_vec()]);

        // 4) Split CPR on row 1 (`ESC [ 1 ; 5 R`): must route to replies, NEVER decode as F3.
        let mut seq = vec![(k(KeyCode::Escape), 400)];
        for c in "[1;5R".chars() {
            seq.push((k(KeyCode::Char(c)), 401));
        }
        let (keys, replies) = run_seq(&mut j, seq);
        assert!(keys.is_empty(), "split CPR row 1 must not decode as F3: {keys:?}");
        assert_eq!(replies, vec![b"\x1b[1;5R".to_vec()]);
        assert_eq!(parse_probe(&replies[0]).cursor_row, Some(1));

        // 5) Overlong unterminated OSC reply is bounded and dropped without leaking into editor.
        let mut seq = vec![(k(KeyCode::Escape), 500), (k(KeyCode::Char(']')), 501)];
        for _ in 0..(EscJoin::MAX_SEQ_LEN + 10) {
            seq.push((k(KeyCode::Char('a')), 502));
        }
        let (keys, replies) = run_seq(&mut j, seq);
        assert!(keys.is_empty(), "overlong OSC reply leaked keys: {keys:?}");
        assert!(replies.is_empty());

        // 6) Genuine lone `ESC` followed immediately by `]` with no reply body still settles as Alt+].
        let mut j2 = EscJoin::default();
        assert!(j2.push_with_replies(k(KeyCode::Escape), t0).keys.is_empty());
        assert!(j2.push_with_replies(k(KeyCode::Char(']')), t0 + Duration::from_millis(1)).keys.is_empty());
        assert_eq!(j2.flush(), vec![KeyEvent::new(KeyCode::Char(']'), Modifiers::ALT)]);
    }

    #[test]
    fn startup_replay_and_live_decoder_share_xterm_modify_other_keys_decoding() {
        use crate::tty::Event;
        // Same byte sequence containing xterm Shift+Enter, Ctrl+Enter, Shift+Tab, a bracketed paste
        // with literal `\x1b[27;2;13~`, and a terminal DA1 response (`\x1b[?62;c`).
        let bytes = b"\x1b[27;2;13~\x1b[27;5;13~\x1b[27;2;9~\x1b[200~\x1b[27;2;13~\x1b[201~\x1b[?62;c";

        let replay = decode_events(bytes);
        let mut dec = crate::live_input::LiveDecoder::default();
        let mut live = Vec::new();
        dec.feed_at(bytes, false, std::time::Instant::now(), &mut live);
        dec.flush_esc(&mut live);
        let live_non_escape: Vec<_> = live.into_iter().filter(|ev| !ev.is_escape()).collect();

        assert_eq!(replay, live_non_escape, "startup probe replay must match live decoder output");
        assert_eq!(replay.len(), 4, "expected 3 modified keys + 1 paste (DA1 filtered), got {replay:?}");
        assert_eq!(replay[0], Event::Key(KeyEvent::new(KeyCode::Enter, Modifiers::SHIFT)));
        assert_eq!(replay[1], Event::Key(KeyEvent::new(KeyCode::Enter, Modifiers::CONTROL)));
        assert_eq!(replay[2], Event::Key(KeyEvent::new(KeyCode::Tab, Modifiers::SHIFT)));
        assert_eq!(replay[3], Event::Paste("\x1b[27;2;13~".into()));
    }

    #[test]
    fn dec2031_reports_are_parsed_and_stripped() {
        assert_eq!(parse_probe(b"\x1b[?997;1n").theme_dark, Some(true));
        assert_eq!(parse_probe(b"\x1b[?997;2n").theme_dark, Some(false));
        assert_eq!(parse_probe(b"\x1b[?997;3n").theme_dark, None);
        assert_eq!(strip_replies(b"ab\x1b[?997;2ncd"), b"abcd");

        let mut parser = termina::Parser::default();
        parser.parse(b"\x1b[?997;2n", false);
        let ev = crate::tty::Event::from(parser.pop().unwrap());
        let ep = parse_escape_event(&ev).unwrap();
        assert_eq!(ep.probe.theme_dark, Some(false));
        assert_eq!(ep.rgb, Some([255, 255, 255]));
    }

    #[test]
    fn multiplexer_color_scheme_ownership_and_query_follow_zellij() {
        assert!(multiplexer_owns_color_scheme(&|k| (k == "ZELLIJ").then(|| "0".into())));
        assert!(!multiplexer_owns_color_scheme(&|k| (k == "ZELLIJ").then(String::new)));
        assert!(!multiplexer_owns_color_scheme(&|k| (k == "TMUX").then(|| "/tmp/tmux".into())));
        assert!(probe_query(true, false, true).windows(COLOR_SCHEME_QUERY.len()).any(|w| w == COLOR_SCHEME_QUERY));
        assert!(!probe_query(true, false, false).windows(COLOR_SCHEME_QUERY.len()).any(|w| w == COLOR_SCHEME_QUERY));
    }
}
