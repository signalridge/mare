//! Streaming byte decoder for the live terminal reader.
//!
//! Wraps [`termina::Parser`] so standard key, mouse, focus, paste, and escape-reply decoding stays
//! identical to `termina`, while preserving the Kitty CSI-u `base_layout_key` (the third
//! colon-separated code point in `CSI code:shifted:base;mods u`) that `termina::event::KeyEvent`
//! does not carry.

use crate::tty::Event;

/// Maximum bytes buffered for one in-progress CSI sequence before passing through unchanged.
const MAX_CSI_LEN: usize = 64;
/// Maximum bytes buffered for one in-progress control string (`OSC`, `DCS`, `APC`) before dropping.
const MAX_CONTROL_LEN: usize = crate::term_input::MAX_SEQ_LEN;
/// Bounded time budget for a split control string (`OSC`, `DCS`, `APC`) to terminate.
const CONTROL_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

struct PendingControl {
    buf: Vec<u8>,
    overflowed: bool,
    started_at: std::time::Instant,
    trailing_esc: Option<std::time::Instant>,
}

/// Extract the Kitty CSI-u `base_layout_key` (3rd colon-separated code point) from a complete
/// `CSI ... u` byte sequence, e.g. `\x1b[1089::99;5u` -> `Some('c')`.
pub(crate) fn extract_csi_u_base_layout_key(seq: &[u8]) -> Option<char> {
    if seq.len() < 4 || !seq.starts_with(b"\x1b[") || !seq.ends_with(b"u") {
        return None;
    }
    let body = std::str::from_utf8(&seq[2..seq.len() - 1]).ok()?;
    let code_field = body.split(';').next()?;
    let mut parts = code_field.split(':');
    let _primary = parts.next()?;
    let _shifted = parts.next()?;
    let base_str = parts.next()?;
    if base_str.is_empty() {
        return None;
    }
    let cp = base_str.parse::<u32>().ok()?;
    char::from_u32(cp).filter(|c| !c.is_control())
}

#[derive(Default)]
pub(crate) struct LiveDecoder {
    parser: termina::Parser,
    pending_csi: Vec<u8>,
    pending_csi_at: Option<std::time::Instant>,
    /// Arrival timestamp of an `ESC` immediately preceding `pending_csi` (`\x1b\x1b[`), so legacy
    /// `ESC ESC [ A..D` decodes as `Alt+<arrow>` while `ESC ESC [200~` emits `Escape` + Paste.
    pending_csi_esc: Option<std::time::Instant>,
    /// Arrival timestamp of an incomplete single-ESC SS3 prefix (`\x1bO`) waiting for its final byte.
    pending_ss3: Option<std::time::Instant>,
    /// Arrival timestamp of an `ESC` immediately preceding `ESC O` (`\x1b\x1bO`), waiting for `A..D`.
    pending_ss3_alt: Option<std::time::Instant>,
    /// Pending bare `ESC` (count 1 = `\x1b`, count 2 = `\x1b\x1b`) waiting within `ESC_TIMEOUT`.
    pending_esc: Option<(std::time::Instant, u8)>,
    pending_control: Option<PendingControl>,
    in_paste: bool,
    paste_last_at: Option<std::time::Instant>,
}

impl LiveDecoder {
    /// Idle timeout before an unterminated bracketed paste (`\x1b[200~` without `\x1b[201~`)
    /// is flushed and normal key decoding resumes.
    pub(crate) const PASTE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Seed an unfinished escape tail carried across the startup probe handoff so subsequent
    /// live reads complete it without leaking reply text into the editor.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn seed_handoff(&mut self, tail: &[u8], now: std::time::Instant, out: &mut Vec<Event>) {
        if !tail.is_empty() {
            self.feed_at(tail, true, now, out);
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn esc_deadline(&self) -> Option<std::time::Instant> {
        let esc = self.pending_esc.map(|(at, _)| at + crate::term_input::ESC_TIMEOUT);
        let ss3_single = self.pending_ss3.map(|at| at + crate::term_input::ESC_TIMEOUT);
        let ss3 = self.pending_ss3_alt.map(|at| at + crate::term_input::ESC_TIMEOUT);
        let ctrl =
            self.pending_control.as_ref().and_then(|c| c.trailing_esc).map(|at| at + crate::term_input::ESC_TIMEOUT);
        [esc, ss3_single, ss3, ctrl].into_iter().flatten().min()
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn csi_deadline(&self) -> Option<std::time::Instant> {
        self.pending_csi_at.map(|at| at + crate::term_input::SEQ_TIMEOUT)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn paste_deadline(&self) -> Option<std::time::Instant> {
        self.in_paste.then(|| self.paste_last_at.map(|at| at + Self::PASTE_IDLE_TIMEOUT)).flatten()
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn control_deadline(&self) -> Option<std::time::Instant> {
        self.pending_control.as_ref().map(|c| c.started_at + CONTROL_REPLY_TIMEOUT)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn next_deadline(&self) -> Option<std::time::Instant> {
        [self.esc_deadline(), self.csi_deadline(), self.paste_deadline(), self.control_deadline()]
            .into_iter()
            .flatten()
            .min()
    }

    fn emit_raw_esc(&mut self, count: u8, out: &mut Vec<Event>) {
        for _ in 0..count {
            self.parser.parse(b"\x1b", false);
            self.drain_parser(None, out);
        }
    }

    fn flush_incomplete_csi(&mut self, out: &mut Vec<Event>) -> Option<std::time::Instant> {
        let at = self.pending_csi_at.take();
        let esc_at = self.pending_csi_esc.take();
        if esc_at.is_some() {
            self.emit_raw_esc(1, out);
        }
        let seq = std::mem::take(&mut self.pending_csi);
        if !seq.is_empty() {
            // Flush truncated/malformed CSI bytes as Escape + literals without leaving
            // `termina::Parser` trapped inside an unterminated CSI state.
            self.emit_raw_esc(1, out);
            for &b in &seq[1..] {
                self.parser.parse(&[b], false);
                self.drain_parser(None, out);
            }
        }
        esc_at.or(at)
    }

    pub(crate) fn flush_esc(&mut self, out: &mut Vec<Event>) -> Option<std::time::Instant> {
        if let Some((at, count)) = self.pending_esc.take() {
            self.emit_raw_esc(count, out);
            return Some(at);
        }
        if let Some(at) = self.pending_ss3.take() {
            self.emit_raw_esc(1, out);
            self.parser.parse(b"O", false);
            self.drain_parser(None, out);
            return Some(at);
        }
        if let Some(at) = self.pending_ss3_alt.take() {
            self.emit_raw_esc(2, out);
            self.parser.parse(b"O", false);
            self.drain_parser(None, out);
            return Some(at);
        }
        if let Some(ctrl) = self.pending_control.as_mut()
            && let Some(at) = ctrl.trailing_esc.take()
        {
            if !ctrl.overflowed && ctrl.buf.ends_with(b"\x1b") {
                ctrl.buf.pop();
            }
            return Some(at);
        }
        None
    }

    fn expire_control(&mut self, out: &mut Vec<Event>) -> Option<std::time::Instant> {
        let ctrl = self.pending_control.take()?;
        // A bare `ESC ]` / `ESC P` / `ESC _` with no reply body was a legacy `Alt+<char>` press.
        if !ctrl.overflowed && ctrl.buf.len() == 2 {
            let before = out.len();
            for k in crate::term_input::decode_keys(&ctrl.buf) {
                out.push(Event::Key(k));
            }
            return (out.len() > before).then_some(ctrl.started_at);
        }
        None
    }

    fn finish_control(&mut self, buf: Vec<u8>, out: &mut Vec<Event>) {
        // `termina::Parser` treats APC (`ESC _ ... ST`) as `Alt+_` + literal payload bytes; drop APC cleanly.
        if buf.starts_with(b"\x1b_") {
            return;
        }
        if buf.starts_with(b"\x1bP") {
            out.push(Event::Reply(buf));
            return;
        }
        self.parser.parse(&buf, false);
        self.drain_parser(None, out);
    }

    fn expire_paste(&mut self, out: &mut Vec<Event>) -> Option<std::time::Instant> {
        let at = self.paste_last_at.take()?;
        self.in_paste = false;
        let before = out.len();
        self.parser.parse(b"\x1b[201~", false);
        self.drain_parser(None, out);
        if out.len() == before {
            // If `termina::Parser` was mid-escape inside the truncated paste buffer, reset it
            // so subsequent normal keys can never remain trapped in paste mode.
            self.parser = termina::Parser::default();
        } else {
            // An unterminated start marker (`\x1b[200~` with no body) synthesizes an empty
            // `Event::Paste("")`; drop it so downstream empty-paste clipboard image fallback only
            // fires on genuine `\x1b[200~\x1b[201~` terminal pastes.
            let mut idx = before;
            while idx < out.len() {
                if matches!(&out[idx], Event::Paste(s) if s.is_empty()) {
                    out.remove(idx);
                } else {
                    idx += 1;
                }
            }
        }
        (out.len() > before).then_some(at)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn flush_expired_esc(
        &mut self,
        now: std::time::Instant,
        out: &mut Vec<Event>,
    ) -> Option<std::time::Instant> {
        if self.pending_esc.is_some_and(|(at, _)| now >= at + crate::term_input::ESC_TIMEOUT)
            || self.pending_ss3.is_some_and(|at| now >= at + crate::term_input::ESC_TIMEOUT)
            || self.pending_ss3_alt.is_some_and(|at| now >= at + crate::term_input::ESC_TIMEOUT)
        {
            return self.flush_esc(out);
        }
        if self.pending_csi_at.is_some_and(|at| now >= at + crate::term_input::SEQ_TIMEOUT) {
            return self.flush_incomplete_csi(out);
        }
        if self.pending_control.as_ref().is_some_and(|c| now >= c.started_at + CONTROL_REPLY_TIMEOUT) {
            return self.expire_control(out);
        }
        if let Some(ctrl) = self.pending_control.as_mut()
            && let Some(at) = ctrl.trailing_esc
            && now >= at + crate::term_input::ESC_TIMEOUT
        {
            ctrl.trailing_esc = None;
            if !ctrl.overflowed && ctrl.buf.ends_with(b"\x1b") {
                ctrl.buf.pop();
            }
            return Some(at);
        }
        if self.in_paste && self.paste_last_at.is_some_and(|at| now >= at + Self::PASTE_IDLE_TIMEOUT) {
            return self.expire_paste(out);
        }
        None
    }

    fn drain_parser(&mut self, base_key: Option<char>, out: &mut Vec<Event>) {
        while let Some(ev) = self.parser.pop() {
            if matches!(ev, termina::Event::Paste(_)) {
                self.in_paste = false;
                self.paste_last_at = None;
            }
            let mut mapped = Event::from(ev);
            if let (Some(base), Event::Key(k)) = (base_key, &mut mapped) {
                k.base_layout_key = Some(base);
            }
            out.push(mapped);
        }
    }

    #[cfg(test)]
    pub(crate) fn feed(&mut self, bytes: &[u8], more: bool, out: &mut Vec<Event>) {
        self.feed_at(bytes, more, std::time::Instant::now(), out);
    }

    pub(crate) fn feed_at(&mut self, bytes: &[u8], more: bool, now: std::time::Instant, out: &mut Vec<Event>) {
        if self.pending_esc.is_some_and(|(at, _)| now >= at + crate::term_input::ESC_TIMEOUT)
            || self.pending_ss3.is_some_and(|at| now >= at + crate::term_input::ESC_TIMEOUT)
            || self.pending_ss3_alt.is_some_and(|at| now >= at + crate::term_input::ESC_TIMEOUT)
        {
            self.flush_esc(out);
        }
        if self.pending_csi_at.is_some_and(|at| now >= at + crate::term_input::SEQ_TIMEOUT) {
            self.flush_incomplete_csi(out);
        }
        if self.pending_control.as_ref().is_some_and(|c| now >= c.started_at + CONTROL_REPLY_TIMEOUT) {
            self.expire_control(out);
        } else if let Some(ctrl) = self.pending_control.as_mut()
            && ctrl.trailing_esc.is_some_and(|at| now >= at + crate::term_input::ESC_TIMEOUT)
        {
            ctrl.trailing_esc = None;
            if !ctrl.overflowed && ctrl.buf.ends_with(b"\x1b") {
                ctrl.buf.pop();
            }
        }
        if self.in_paste && self.paste_last_at.is_some_and(|at| now >= at + Self::PASTE_IDLE_TIMEOUT) {
            self.expire_paste(out);
        }

        let mut i = 0;
        while i < bytes.len() {
            if let Some(_esc_at) = self.pending_ss3.take() {
                if matches!(bytes[i], b'A'..=b'D' | b'H' | b'F' | b'P'..=b'S') {
                    self.parser.parse(&[b'\x1b', b'O', bytes[i]], false);
                    self.drain_parser(None, out);
                    i += 1;
                } else {
                    self.emit_raw_esc(1, out);
                    self.parser.parse(b"O", false);
                    self.drain_parser(None, out);
                }
                continue;
            }

            if let Some(esc_at) = self.pending_ss3_alt.take() {
                let _ = esc_at;
                if let Some(code) = crate::term_input::legacy_arrow_code(bytes[i]) {
                    out.push(Event::Key(crate::tty::KeyEvent::new(code, crate::tty::Modifiers::ALT)));
                    i += 1;
                } else if matches!(bytes[i], b'H' | b'F' | b'P'..=b'S') {
                    self.emit_raw_esc(1, out);
                    self.parser.parse(&[b'\x1b', b'O', bytes[i]], false);
                    self.drain_parser(None, out);
                    i += 1;
                } else {
                    self.emit_raw_esc(2, out);
                    self.parser.parse(b"O", false);
                    self.drain_parser(None, out);
                }
                continue;
            }

            if let Some((esc_at, count)) = self.pending_esc.take() {
                match (count, bytes[i]) {
                    (1, b'[') => {
                        self.pending_csi_at = Some(now);
                        self.pending_csi.extend_from_slice(b"\x1b[");
                        i += 1;
                    }
                    (1, b']' | b'P' | b'_') => {
                        self.pending_control = Some(PendingControl {
                            buf: vec![b'\x1b', bytes[i]],
                            overflowed: false,
                            started_at: esc_at,
                            trailing_esc: None,
                        });
                        i += 1;
                    }
                    (1, b'O') => {
                        self.pending_ss3 = Some(now);
                        i += 1;
                    }
                    (1, b'\x1b') => {
                        self.pending_esc = Some((esc_at, 2));
                        i += 1;
                    }
                    (1, _) => {
                        self.parser.parse(b"\x1b", true);
                        let rem = &bytes[i..];
                        let next_esc = rem[1..].iter().position(|&b| b == b'\x1b').map(|p| 1 + p);
                        match next_esc {
                            Some(end) => {
                                self.parser.parse(&rem[..end], false);
                                self.drain_parser(None, out);
                                i += end;
                            }
                            None => {
                                self.parser.parse(rem, more);
                                self.drain_parser(None, out);
                                break;
                            }
                        }
                    }
                    (2, b'[') => {
                        self.pending_csi_esc = Some(esc_at);
                        self.pending_csi_at = Some(now);
                        self.pending_csi.extend_from_slice(b"\x1b[");
                        i += 1;
                    }
                    (2, b'O') => {
                        self.pending_ss3_alt = Some(esc_at);
                        i += 1;
                    }
                    (2, b'\x1b') => {
                        self.emit_raw_esc(1, out);
                        self.pending_esc = Some((now, 2));
                        i += 1;
                    }
                    (2, b']' | b'P' | b'_') => {
                        self.emit_raw_esc(1, out);
                        self.pending_control = Some(PendingControl {
                            buf: vec![b'\x1b', bytes[i]],
                            overflowed: false,
                            started_at: now,
                            trailing_esc: None,
                        });
                        i += 1;
                    }
                    (2, _) => {
                        self.emit_raw_esc(1, out);
                        self.pending_esc = Some((now, 1));
                    }
                    _ => unreachable!("pending_esc count is 1 or 2"),
                }
                continue;
            }

            if self.in_paste {
                if let Some(rel) = find_subslice(&bytes[i..], b"\x1b[201~") {
                    let end = i + rel + 6;
                    self.parser.parse(&bytes[i..end], end < bytes.len() || more);
                    self.in_paste = false;
                    self.paste_last_at = None;
                    self.drain_parser(None, out);
                    i = end;
                    continue;
                }
                self.paste_last_at = Some(now);
                self.parser.parse(&bytes[i..], true);
                self.drain_parser(None, out);
                break;
            }

            if self.pending_control.is_some() {
                let mut completed = None;
                let mut terminated_cleanly = false;
                let mut aborted_into_esc = false;
                {
                    let ctrl = self.pending_control.as_mut().unwrap();
                    let is_osc = ctrl.buf.starts_with(b"\x1b]");
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if ctrl.trailing_esc.is_some() {
                            if b == b'\\' {
                                ctrl.trailing_esc = None;
                                if !ctrl.overflowed && ctrl.buf.len() < MAX_CONTROL_LEN {
                                    ctrl.buf.push(b);
                                    completed = Some(std::mem::take(&mut ctrl.buf));
                                } else {
                                    terminated_cleanly = true;
                                }
                                break;
                            }
                            if b == b'\x1b' {
                                ctrl.trailing_esc = Some(now);
                                continue;
                            }
                            ctrl.trailing_esc = None;
                            if ctrl.overflowed {
                                if b == 0x18 || b == 0x1a || (is_osc && b == 0x07) {
                                    terminated_cleanly = true;
                                    break;
                                }
                                continue;
                            }
                            aborted_into_esc = true;
                            i -= 1;
                            break;
                        }
                        if is_osc && b == 0x07 {
                            ctrl.trailing_esc = None;
                            if !ctrl.overflowed && ctrl.buf.len() < MAX_CONTROL_LEN {
                                ctrl.buf.push(b);
                                completed = Some(std::mem::take(&mut ctrl.buf));
                            } else {
                                terminated_cleanly = true;
                            }
                            break;
                        }
                        if b == 0x18 || b == 0x1a {
                            ctrl.trailing_esc = None;
                            terminated_cleanly = true;
                            break;
                        }
                        ctrl.trailing_esc = (b == b'\x1b').then_some(now);
                        if !ctrl.overflowed {
                            if ctrl.buf.len() < MAX_CONTROL_LEN {
                                ctrl.buf.push(b);
                            } else {
                                ctrl.overflowed = true;
                            }
                        }
                    }
                }
                if let Some(buf) = completed {
                    self.pending_control = None;
                    self.finish_control(buf, out);
                } else if terminated_cleanly {
                    self.pending_control = None;
                } else if aborted_into_esc {
                    self.pending_control = None;
                    self.pending_esc = Some((now, 1));
                }
                continue;
            }

            if !self.pending_csi.is_empty() {
                let b = bytes[i];
                if (0x20..=0x3f).contains(&b) && self.pending_csi.len() < MAX_CSI_LEN {
                    self.pending_csi_at = Some(now);
                    self.pending_csi.push(b);
                    i += 1;
                    continue;
                }
                if (0x40..=0x7e).contains(&b) {
                    self.pending_csi.push(b);
                    i += 1;
                    self.pending_csi_at = None;
                    let seq = std::mem::take(&mut self.pending_csi);
                    if self.pending_csi_esc.take().is_some() {
                        if seq.len() == 3
                            && seq.starts_with(b"\x1b[")
                            && let Some(code) = crate::term_input::legacy_arrow_code(seq[2])
                        {
                            out.push(Event::Key(crate::tty::KeyEvent::new(code, crate::tty::Modifiers::ALT)));
                            continue;
                        }
                        self.emit_raw_esc(1, out);
                    }
                    if seq == b"\x1b[200~" {
                        self.in_paste = true;
                        self.paste_last_at = Some(now);
                        self.parser.parse(&seq, true);
                        self.drain_parser(None, out);
                    } else if b == b'~'
                        && let Some(key) = crate::term_input::decode_xterm_modify_other_keys(&seq)
                    {
                        out.push(Event::Key(key));
                    } else if b == b'c' && seq.starts_with(b"\x1b[?") {
                        out.push(Event::Reply(seq));
                    } else {
                        let base_key = (b == b'u').then(|| extract_csi_u_base_layout_key(&seq)).flatten();
                        let seq_more = if base_key.is_some() { false } else { i < bytes.len() || more };
                        self.parser.parse(&seq, seq_more);
                        self.drain_parser(base_key, out);
                    }
                    continue;
                }
                // Unexpected byte or length cap: flush buffered bytes verbatim and re-process `b`.
                self.flush_incomplete_csi(out);
                continue;
            }

            if let Some(esc_rel) = bytes[i..].iter().position(|&b| b == b'\x1b') {
                if esc_rel > 0 {
                    self.parser.parse(&bytes[i..i + esc_rel], false);
                    self.drain_parser(None, out);
                    i += esc_rel;
                }
                // `bytes[i]` is `b'\x1b'`.
                let rem = &bytes[i..];
                if rem.len() == 1 {
                    self.pending_esc = Some((now, 1));
                    break;
                }
                match rem[1] {
                    b'[' => {
                        self.pending_csi_at = Some(now);
                        self.pending_csi.extend_from_slice(b"\x1b[");
                        i += 2;
                    }
                    b']' | b'P' | b'_' => {
                        self.pending_control = Some(PendingControl {
                            buf: vec![b'\x1b', rem[1]],
                            overflowed: false,
                            started_at: now,
                            trailing_esc: None,
                        });
                        i += 2;
                    }
                    b'O' => {
                        if rem.len() == 2 {
                            self.pending_ss3 = Some(now);
                            break;
                        }
                        if matches!(rem[2], b'A'..=b'D' | b'H' | b'F' | b'P'..=b'S') {
                            self.parser.parse(&rem[..3], false);
                            self.drain_parser(None, out);
                            i += 3;
                        } else {
                            self.emit_raw_esc(1, out);
                            self.parser.parse(b"O", false);
                            self.drain_parser(None, out);
                            i += 2;
                        }
                    }
                    b'\x1b' => {
                        if rem.len() == 2 {
                            self.pending_esc = Some((now, 2));
                            break;
                        }
                        match rem[2] {
                            b'[' => {
                                self.pending_csi_esc = Some(now);
                                self.pending_csi_at = Some(now);
                                self.pending_csi.extend_from_slice(b"\x1b[");
                                i += 3;
                            }
                            b'O' => {
                                if let Some(code) = rem.get(3).copied().and_then(crate::term_input::legacy_arrow_code) {
                                    out.push(Event::Key(crate::tty::KeyEvent::new(code, crate::tty::Modifiers::ALT)));
                                    i += 4;
                                } else if rem.len() == 3 {
                                    self.pending_ss3_alt = Some(now);
                                    break;
                                } else if matches!(rem[3], b'H' | b'F' | b'P'..=b'S') {
                                    self.emit_raw_esc(1, out);
                                    self.parser.parse(&rem[1..4], false);
                                    self.drain_parser(None, out);
                                    i += 4;
                                } else {
                                    self.emit_raw_esc(2, out);
                                    self.parser.parse(b"O", false);
                                    self.drain_parser(None, out);
                                    i += 3;
                                }
                            }
                            _ => {
                                self.emit_raw_esc(1, out);
                                i += 1;
                            }
                        }
                    }
                    _ => {
                        // Feed `\x1b` + payload up to the next `\x1b` (so a trailing `\x1b` later
                        // in the same chunk still triggers `pending_esc`, not premature flush).
                        let next_esc = rem[2..].iter().position(|&b| b == b'\x1b').map(|p| 2 + p);
                        match next_esc {
                            Some(end) => {
                                self.parser.parse(&rem[..end], false);
                                self.drain_parser(None, out);
                                i += end;
                            }
                            None => {
                                self.parser.parse(rem, more);
                                self.drain_parser(None, out);
                                break;
                            }
                        }
                    }
                }
                continue;
            }

            self.parser.parse(&bytes[i..], more);
            self.drain_parser(None, out);
            break;
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
#[path = "live_input_tests.rs"]
mod tests;
