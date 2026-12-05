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
const MAX_CONTROL_LEN: usize = crate::term_input::EscJoin::MAX_SEQ_LEN;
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
        let esc = self.pending_esc.map(|(at, _)| at + crate::term_input::EscJoin::ESC_TIMEOUT);
        let ss3_single = self.pending_ss3.map(|at| at + crate::term_input::EscJoin::ESC_TIMEOUT);
        let ss3 = self.pending_ss3_alt.map(|at| at + crate::term_input::EscJoin::ESC_TIMEOUT);
        let ctrl = self
            .pending_control
            .as_ref()
            .and_then(|c| c.trailing_esc)
            .map(|at| at + crate::term_input::EscJoin::ESC_TIMEOUT);
        [esc, ss3_single, ss3, ctrl].into_iter().flatten().min()
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn csi_deadline(&self) -> Option<std::time::Instant> {
        self.pending_csi_at.map(|at| at + crate::term_input::EscJoin::SEQ_TIMEOUT)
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
        if self.pending_esc.is_some_and(|(at, _)| now >= at + crate::term_input::EscJoin::ESC_TIMEOUT)
            || self.pending_ss3.is_some_and(|at| now >= at + crate::term_input::EscJoin::ESC_TIMEOUT)
            || self.pending_ss3_alt.is_some_and(|at| now >= at + crate::term_input::EscJoin::ESC_TIMEOUT)
        {
            return self.flush_esc(out);
        }
        if self.pending_csi_at.is_some_and(|at| now >= at + crate::term_input::EscJoin::SEQ_TIMEOUT) {
            return self.flush_incomplete_csi(out);
        }
        if self.pending_control.as_ref().is_some_and(|c| now >= c.started_at + CONTROL_REPLY_TIMEOUT) {
            return self.expire_control(out);
        }
        if let Some(ctrl) = self.pending_control.as_mut()
            && let Some(at) = ctrl.trailing_esc
            && now >= at + crate::term_input::EscJoin::ESC_TIMEOUT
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
        if self.pending_esc.is_some_and(|(at, _)| now >= at + crate::term_input::EscJoin::ESC_TIMEOUT)
            || self.pending_ss3.is_some_and(|at| now >= at + crate::term_input::EscJoin::ESC_TIMEOUT)
            || self.pending_ss3_alt.is_some_and(|at| now >= at + crate::term_input::EscJoin::ESC_TIMEOUT)
        {
            self.flush_esc(out);
        }
        if self.pending_csi_at.is_some_and(|at| now >= at + crate::term_input::EscJoin::SEQ_TIMEOUT) {
            self.flush_incomplete_csi(out);
        }
        if self.pending_control.as_ref().is_some_and(|c| now >= c.started_at + CONTROL_REPLY_TIMEOUT) {
            self.expire_control(out);
        } else if let Some(ctrl) = self.pending_control.as_mut()
            && ctrl.trailing_esc.is_some_and(|at| now >= at + crate::term_input::EscJoin::ESC_TIMEOUT)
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
mod tests {
    use super::*;
    use crate::tty::{KeyCode, KeyEvent, KeyEventKind, Modifiers};

    #[test]
    fn csi_u_preserves_base_layout_key_in_single_and_split_reads() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        // Cyrillic `Ctrl+с`: primary 1089 ('с'), shifted empty, base layout 99 ('c'), Ctrl (5).
        dec.feed(b"\x1b[1089::99;5u", false, &mut out);
        assert_eq!(out.len(), 1);
        let Event::Key(k) = out[0] else { panic!("expected key event, got {:?}", out[0]) };
        assert_eq!(k.code, KeyCode::Char('с'));
        assert_eq!(k.modifiers, Modifiers::CONTROL);
        assert_eq!(k.kind, KeyEventKind::Press);
        assert_eq!(k.base_layout_key, Some('c'));
        assert!(crate::keys::is_ctrl_c(&k));

        // Same sequence split across two raw reads.
        out.clear();
        dec.feed(b"\x1b[1089:", true, &mut out);
        assert!(out.is_empty());
        dec.feed(b":99;5u", false, &mut out);
        assert_eq!(out.len(), 1);
        let Event::Key(k2) = out[0] else { panic!("expected key event") };
        assert_eq!(k2.base_layout_key, Some('c'));
        assert!(crate::keys::is_ctrl_c(&k2));
    }

    #[test]
    fn bracketed_paste_followed_by_csi_u_in_same_chunk() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.feed(b"\x1b[200~hello\x1b[1089::99;5u\x1b[201~\x1b[1089::99;5u", false, &mut out);
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], Event::Paste(p) if p == "hello\x1b[1089::99;5u"));
        let Event::Key(k) = out[1] else { panic!("expected trailing key event, got {:?}", out[1]) };
        assert_eq!(k.base_layout_key, Some('c'));
        assert!(crate::keys::is_ctrl_c(&k));
    }

    #[test]
    fn split_esc_before_bracketed_paste_start_decodes_as_paste() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        dec.feed_at(b"abc\x1b", false, t0, &mut out);
        assert_eq!(out.len(), 3, "trailing lone ESC must wait for follow-up bytes: {out:?}");
        assert!(dec.esc_deadline().is_some());

        dec.feed_at(b"[200~text\x1b[201~", false, t0 + std::time::Duration::from_millis(2), &mut out);
        assert_eq!(out.len(), 4, "expected 3 chars + 1 paste event, got {out:?}");
        assert!(matches!(&out[3], Event::Paste(p) if p == "text"), "expected Paste(\"text\"), got {:?}", out[3]);
        assert!(dec.esc_deadline().is_none());

        // Split right after ESC before CSI-u still preserves base_layout_key, and double ESC does
        // not swallow or corrupt the following bracketed paste.
        out.clear();
        dec.feed_at(b"\x1b", false, t0, &mut out);
        dec.feed_at(b"[1089::99;5u", false, t0 + std::time::Duration::from_millis(1), &mut out);
        assert_eq!(out.len(), 1);
        let Event::Key(k) = out[0] else { panic!("expected key event, got {:?}", out[0]) };
        assert_eq!(k.base_layout_key, Some('c'));

        out.clear();
        dec.feed_at(b"\x1b", false, t0, &mut out);
        dec.feed_at(b"\x1b[200~pasted\x1b[201~", false, t0 + std::time::Duration::from_millis(1), &mut out);
        assert_eq!(out.len(), 2, "expected Esc + Paste, got {out:?}");
        assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));
        assert!(matches!(&out[1], Event::Paste(p) if p == "pasted"));
    }

    #[test]
    fn lone_esc_flushes_after_timeout_and_before_late_followup() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();

        dec.feed_at(b"\x1b", false, t0, &mut out);
        assert!(out.is_empty());
        assert!(dec.flush_expired_esc(t0 + std::time::Duration::from_millis(5), &mut out).is_none());
        assert!(out.is_empty());
        assert_eq!(dec.flush_expired_esc(t0 + crate::term_input::EscJoin::ESC_TIMEOUT, &mut out), Some(t0));
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));

        // Follow-up arriving after ESC_TIMEOUT flushes via `flush_expired_esc` with the original
        // `ESC` arrival timestamp before decoding the subsequent bytes.
        out.clear();
        let late = t0 + crate::term_input::EscJoin::ESC_TIMEOUT + std::time::Duration::from_millis(1);
        dec.feed_at(b"\x1b", false, t0, &mut out);
        assert_eq!(dec.flush_expired_esc(late, &mut out), Some(t0));
        dec.feed_at(b"[200~text\x1b[201~", false, late, &mut out);
        assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));
        assert!(!out.iter().any(|e| matches!(e, Event::Paste(_))), "late follow-up must not form paste: {out:?}");
    }

    #[test]
    fn same_read_esc_before_bracketed_paste_start_decodes_esc_and_paste() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.feed_at(b"\x1b\x1b[200~x\x1b[201~", false, std::time::Instant::now(), &mut out);
        assert_eq!(out.len(), 2, "expected Esc + Paste, got {out:?}");
        assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));
        assert!(matches!(&out[1], Event::Paste(p) if p == "x"));
    }

    #[test]
    fn expired_esc_after_incomplete_osc_clears_deadline_without_emitting() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        dec.feed_at(b"a\x1b]11;rgb:0/0/0\x1b", false, t0, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Char('a')));
        assert!(dec.esc_deadline().is_some());

        out.clear();
        let expired = t0 + crate::term_input::EscJoin::ESC_TIMEOUT;
        assert_eq!(dec.flush_expired_esc(expired, &mut out), Some(t0));
        assert!(out.is_empty(), "incomplete OSC trailing ESC must not emit key: {out:?}");
        assert!(dec.esc_deadline().is_none());
    }

    #[test]
    fn repro_243_incomplete_bracketed_paste_recovers_for_normal_input() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        // Start bracketed paste without closing `\x1b[201~`.
        dec.feed_at(b"\x1b[200~truncated paste", false, t0, &mut out);
        // Much later, user types normal input `'a'`.
        let later = t0 + std::time::Duration::from_secs(5);
        dec.flush_expired_esc(later, &mut out);
        dec.feed_at(b"a", false, later, &mut out);
        assert!(
            out.iter().any(|e| matches!(e, Event::Key(k) if k.code == KeyCode::Char('a'))),
            "decoder stayed stuck in paste mode and swallowed normal key 'a': {out:?}"
        );
    }

    #[test]
    fn multi_chunk_paste_within_idle_timeout_stays_single_paste() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        let half = LiveDecoder::PASTE_IDLE_TIMEOUT / 2;
        dec.feed_at(b"\x1b[200~chunk1", true, t0, &mut out);
        assert!(out.is_empty());
        assert!(dec.flush_expired_esc(t0 + half, &mut out).is_none());
        dec.feed_at(b"chunk2", true, t0 + half, &mut out);
        assert!(out.is_empty());
        dec.feed_at(b"chunk3\x1b[201~", false, t0 + half * 2, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], Event::Paste(p) if p == "chunk1chunk2chunk3"));
        assert!(dec.paste_deadline().is_none());
    }

    #[test]
    fn incomplete_paste_ending_in_partial_escape_recovers_for_keys() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        dec.feed_at(b"\x1b[200~partial\x1b", false, t0, &mut out);
        let expired = t0 + LiveDecoder::PASTE_IDLE_TIMEOUT;
        dec.feed_at(b"x", false, expired, &mut out);
        assert!(
            out.iter().any(|e| matches!(e, Event::Key(k) if k.code == KeyCode::Char('x'))),
            "expected normal key 'x' after incomplete paste expired: {out:?}"
        );
    }

    #[test]
    fn unterminated_empty_paste_timeout_drops_synthesized_empty_paste_and_resumes_keys() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        // Start marker alone (no body, no end marker).
        dec.feed_at(b"\x1b[200~", false, t0, &mut out);
        assert!(out.is_empty());
        assert!(dec.paste_deadline().is_some());

        let expired = t0 + LiveDecoder::PASTE_IDLE_TIMEOUT;
        assert_eq!(dec.flush_expired_esc(expired, &mut out), None);
        assert!(out.is_empty(), "timeout on unterminated empty paste must not synthesize Event::Paste(\"\"): {out:?}");
        assert!(dec.paste_deadline().is_none());

        dec.feed_at(b"z", false, expired, &mut out);
        assert!(
            out.iter().any(|e| matches!(e, Event::Key(k) if k.code == KeyCode::Char('z'))),
            "normal keys must decode immediately after empty-paste timeout: {out:?}"
        );
    }

    #[test]
    fn genuine_empty_bracketed_paste_still_emits_empty_paste() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        dec.feed_at(b"\x1b[200~\x1b[201~", false, t0, &mut out);
        assert_eq!(out.len(), 1, "expected single empty paste event: {out:?}");
        assert!(matches!(&out[0], Event::Paste(p) if p.is_empty()));
        assert!(dec.paste_deadline().is_none());
    }

    #[test]
    fn repro_242_xterm_modified_keys_in_live_decoder() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        // xterm modifyOtherKeys: Shift+Tab (`CSI 27 ; 2 ; 9 ~`) and Ctrl+Enter (`CSI 27 ; 5 ; 13 ~`)
        dec.feed(b"\x1b[27;2;9~\x1b[27;5;13~", false, &mut out);
        assert_eq!(out.len(), 2, "expected 2 key events for xterm Shift+Tab and Ctrl+Enter, got {out:?}");
        assert!(
            matches!(out[0], Event::Key(k) if (k.code == KeyCode::BackTab || (k.code == KeyCode::Tab && k.modifiers.contains(Modifiers::SHIFT)))),
            "expected Shift+Tab, got {:?}",
            out[0]
        );
        assert!(
            matches!(out[1], Event::Key(k) if k.code == KeyCode::Enter && k.modifiers.contains(Modifiers::CONTROL)),
            "expected Ctrl+Enter, got {:?}",
            out[1]
        );

        // Split across raw reads (right after ESC and mid-parameter).
        out.clear();
        let t0 = std::time::Instant::now();
        dec.feed_at(b"a\x1b", false, t0, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Char('a')));
        dec.feed_at(b"[27;2;", true, t0 + std::time::Duration::from_millis(1), &mut out);
        assert_eq!(out.len(), 1);
        dec.feed_at(b"13~b", false, t0 + std::time::Duration::from_millis(2), &mut out);
        assert_eq!(out.len(), 3, "expected a + Shift+Enter + b, got {out:?}");
        assert!(
            matches!(out[1], Event::Key(k) if k.code == KeyCode::Enter && k.modifiers == Modifiers::SHIFT),
            "expected split Shift+Enter, got {:?}",
            out[1]
        );
        assert!(matches!(out[2], Event::Key(k) if k.code == KeyCode::Char('b')));
    }

    #[test]
    fn legacy_esc_prefixed_arrows_decode_as_alt_arrows() {
        let t0 = std::time::Instant::now();
        for (seq, expected) in [
            (b"\x1b\x1b[A".as_slice(), KeyCode::Up),
            (b"\x1b\x1b[B".as_slice(), KeyCode::Down),
            (b"\x1b\x1b[C".as_slice(), KeyCode::Right),
            (b"\x1b\x1b[D".as_slice(), KeyCode::Left),
            (b"\x1b\x1bOA".as_slice(), KeyCode::Up),
            (b"\x1b\x1bOB".as_slice(), KeyCode::Down),
            (b"\x1b\x1bOC".as_slice(), KeyCode::Right),
            (b"\x1b\x1bOD".as_slice(), KeyCode::Left),
        ] {
            let mut dec = LiveDecoder::default();
            let mut out = Vec::new();
            dec.feed_at(seq, false, t0, &mut out);
            assert_eq!(out, vec![Event::Key(KeyEvent::new(expected, Modifiers::ALT))], "single chunk {seq:?}");
        }

        // Split across reads within the join window (`\x1b` + `\x1b[D` and `\x1b\x1b` + `[D`).
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.feed_at(b"\x1b", false, t0, &mut out);
        dec.feed_at(b"\x1b[D", false, t0 + std::time::Duration::from_millis(2), &mut out);
        assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::ALT))]);

        out.clear();
        dec.feed_at(b"\x1b\x1b", false, t0, &mut out);
        dec.feed_at(b"[C", false, t0 + std::time::Duration::from_millis(2), &mut out);
        assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Right, Modifiers::ALT))]);
    }

    #[test]
    fn intentional_escape_followed_by_later_arrow_stays_separate() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        dec.feed_at(b"\x1b", false, t0, &mut out);
        let expired = t0 + crate::term_input::EscJoin::ESC_TIMEOUT;
        assert_eq!(dec.flush_expired_esc(expired, &mut out), Some(t0));
        dec.feed_at(b"\x1b[D", false, expired + std::time::Duration::from_millis(1), &mut out);
        assert_eq!(
            out,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE)),
            ]
        );
    }

    #[test]
    fn delayed_csi_fragment_after_10ms_still_decodes_as_key() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let t0 = std::time::Instant::now();
        dec.feed_at(b"\x1b", false, t0, &mut out);
        let delayed = t0 + std::time::Duration::from_millis(20);
        assert!(dec.flush_expired_esc(delayed, &mut out).is_none());
        dec.feed_at(b"[5~", false, delayed, &mut out);
        assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::PageUp, Modifiers::NONE))]);

        // Delayed SGR mouse suffix after 20ms also decodes as Mouse without leaking characters.
        out.clear();
        dec.feed_at(b"\x1b", false, t0, &mut out);
        assert!(dec.flush_expired_esc(delayed, &mut out).is_none());
        dec.feed_at(b"[<35;20;5m", false, delayed, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Event::Mouse(_)), "expected Mouse event, got {out:?}");
    }

    #[test]
    fn seeded_incomplete_replies_complete_without_leaking_text_and_recover_on_timeout() {
        let t0 = std::time::Instant::now();

        // 1) Seeded partial XTVERSION DCS completes cleanly and preserves following text.
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.seed_handoff(b"\x1bP>|Wez", t0, &mut out);
        assert!(out.is_empty());
        dec.feed_at(b"Term 2024\x1b\\hello", false, t0 + std::time::Duration::from_millis(10), &mut out);
        let chars: String = out
            .iter()
            .filter_map(|e| match e {
                Event::Key(KeyEvent { code: KeyCode::Char(c), .. }) => Some(*c),
                _ => None,
            })
            .collect();
        assert_eq!(chars, "hello");

        // 2) Seeded partial CSI DA1 / cell-size reply keeps reply out of user text.
        let mut dec_csi = LiveDecoder::default();
        let mut out_csi = Vec::new();
        dec_csi.seed_handoff(b"\x1b[?62;", t0, &mut out_csi);
        assert!(out_csi.is_empty());
        dec_csi.feed_at(b"22chello", false, t0 + std::time::Duration::from_millis(10), &mut out_csi);
        assert!(out_csi[0].is_escape(), "expected completed CSI DA1 reply: {out_csi:?}");
        let text_csi: String = out_csi[1..]
            .iter()
            .filter_map(|e| match e {
                Event::Key(KeyEvent { code: KeyCode::Char(c), .. }) => Some(*c),
                _ => None,
            })
            .collect();
        assert_eq!(text_csi, "hello");

        let mut dec_cell = LiveDecoder::default();
        let mut out_cell = Vec::new();
        dec_cell.seed_handoff(b"\x1b[6;20;", t0, &mut out_cell);
        dec_cell.feed_at(b"10thello", false, t0 + std::time::Duration::from_millis(10), &mut out_cell);
        let text_cell: String = out_cell
            .iter()
            .filter_map(|e| match e {
                Event::Key(KeyEvent { code: KeyCode::Char(c), .. }) => Some(*c),
                _ => None,
            })
            .collect();
        assert_eq!(text_cell, "hello");

        // 3) Unterminated seeded DCS recovers after CONTROL_REPLY_TIMEOUT so later input is not trapped.
        let mut dec_timeout = LiveDecoder::default();
        let mut out_timeout = Vec::new();
        dec_timeout.seed_handoff(b"\x1bP>|Wez", t0, &mut out_timeout);
        assert!(dec_timeout.control_deadline().is_some());
        let later = t0 + CONTROL_REPLY_TIMEOUT;
        dec_timeout.flush_expired_esc(later, &mut out_timeout);
        assert!(dec_timeout.control_deadline().is_none());
        dec_timeout.feed_at(b"hi", false, later, &mut out_timeout);
        assert_eq!(
            out_timeout,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('h'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('i'), Modifiers::NONE)),
            ]
        );
    }

    #[test]
    fn overlong_control_reply_stays_discarding_until_st_or_timeout_without_leaking_keys() {
        let t0 = std::time::Instant::now();

        // 1) >1024-byte DCS across multiple chunks stays discarded until ST `\x1b\\`.
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        let mut body = b"\x1bP>|".to_vec();
        body.resize(MAX_CONTROL_LEN + 200, b'x');
        body.extend_from_slice(b"\x07tail");
        dec.feed_at(&body[..600], true, t0, &mut out);
        dec.feed_at(&body[600..], false, t0 + std::time::Duration::from_millis(5), &mut out);
        assert!(out.is_empty(), "oversized DCS must not leak remainder bytes before ST: {out:?}");
        dec.feed_at(b"more\x1b\\ok", false, t0 + std::time::Duration::from_millis(10), &mut out);
        assert_eq!(
            out,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('o'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('k'), Modifiers::NONE)),
            ]
        );

        // 2) >1024-byte OSC terminated by BEL (`0x07`) drops cleanly and resumes input.
        let mut dec_osc = LiveDecoder::default();
        let mut out_osc = Vec::new();
        let mut osc = b"\x1b]52;c;".to_vec();
        osc.resize(MAX_CONTROL_LEN + 100, b'A');
        osc.push(0x07);
        osc.extend_from_slice(b"hi");
        dec_osc.feed_at(&osc, false, t0, &mut out_osc);
        assert_eq!(
            out_osc,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('h'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('i'), Modifiers::NONE)),
            ]
        );

        // 3) >1024-byte probe tail seeded through `strip_replies_with_tail` discards remainder.
        let mut probe = b"\x1b[?62;22c\x1bP>|".to_vec();
        probe.resize(probe.len() + MAX_CONTROL_LEN + 50, b'z');
        let (typed, tail) = crate::term_input::strip_replies_with_tail(&probe);
        assert!(typed.is_empty());
        let mut dec_seed = LiveDecoder::default();
        let mut out_seed = Vec::new();
        dec_seed.seed_handoff(&tail, t0, &mut out_seed);
        assert!(out_seed.is_empty());
        dec_seed.feed_at(b"rest\x1b\\go", false, t0 + std::time::Duration::from_millis(5), &mut out_seed);
        assert_eq!(
            out_seed,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('g'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('o'), Modifiers::NONE)),
            ]
        );

        // 4) CAN (`0x18`) aborts an overflowed control string immediately.
        let mut dec_can = LiveDecoder::default();
        let mut out_can = Vec::new();
        dec_can.feed_at(&osc[..MAX_CONTROL_LEN + 10], true, t0, &mut out_can);
        assert!(out_can.is_empty());
        dec_can.feed_at(b"\x18ab", false, t0 + std::time::Duration::from_millis(5), &mut out_can);
        assert_eq!(
            out_can,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('b'), Modifiers::NONE)),
            ]
        );

        // 5) ESC + non-`\` while overflowed stays in discard mode until ST (`\x1b\\`).
        let mut dec_esc = LiveDecoder::default();
        let mut out_esc = Vec::new();
        let mut overlong_osc = b"\x1b]0;".to_vec();
        overlong_osc.resize(MAX_CONTROL_LEN + 20, b'A');
        overlong_osc.extend_from_slice(b"\x1bXleaked\x1b\\done");
        dec_esc.feed_at(&overlong_osc, false, t0, &mut out_esc);
        assert_eq!(
            out_esc,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('d'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('o'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('n'), Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('e'), Modifiers::NONE)),
            ]
        );

        // 6) Cross-handoff SUB (`0x1a`) after seeded partial reply cancels cleanly and preserves keys.
        let (typed_cancel, tail_cancel) =
            crate::term_input::strip_replies_with_tail(b"\x1bP>|old\x18hi\x1b[?62;22c\x1bP>|Wez");
        assert_eq!(typed_cancel, b"hi");
        let mut dec_handoff_cancel = LiveDecoder::default();
        let mut out_handoff_cancel = Vec::new();
        dec_handoff_cancel.seed_handoff(&tail_cancel, t0, &mut out_handoff_cancel);
        assert!(out_handoff_cancel.is_empty());
        dec_handoff_cancel.feed_at(
            b"Term\x1a!",
            false,
            t0 + std::time::Duration::from_millis(5),
            &mut out_handoff_cancel,
        );
        assert_eq!(out_handoff_cancel, vec![Event::Key(KeyEvent::new(KeyCode::Char('!'), Modifiers::NONE))]);
    }

    #[test]
    fn flush_expired_esc_returns_timestamp_for_bare_control_prefix_and_clears_stale_trailing_esc() {
        let t0 = std::time::Instant::now();

        // 1) Bare `ESC ]` returns `Some(t0)` with `Alt+]` on CONTROL_REPLY_TIMEOUT.
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.feed_at(b"\x1b]", false, t0, &mut out);
        assert!(out.is_empty());
        assert_eq!(dec.flush_expired_esc(t0 + CONTROL_REPLY_TIMEOUT, &mut out), Some(t0));
        assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Char(']'), Modifiers::ALT))]);

        // 2) Expired trailing ESC inside an OSC body does NOT allow a late `\` to match ST.
        let mut dec_esc = LiveDecoder::default();
        let mut out_esc = Vec::new();
        dec_esc.feed_at(b"\x1b]11;rgb:0/0/0\x1b", false, t0, &mut out_esc);
        let esc_expired = t0 + crate::term_input::EscJoin::ESC_TIMEOUT;
        assert_eq!(dec_esc.flush_expired_esc(esc_expired, &mut out_esc), Some(t0));
        assert!(out_esc.is_empty());
        dec_esc.feed_at(b"\\late", false, esc_expired + std::time::Duration::from_millis(5), &mut out_esc);
        assert!(out_esc.is_empty(), "late backslash must not close OSC after trailing ESC expired: {out_esc:?}");
        assert!(dec_esc.control_deadline().is_some());

        // 3) Simultaneous trailing_esc + CONTROL_REPLY_TIMEOUT expiry stamps with started_at / drops cleanly.
        let mut dec_both = LiveDecoder::default();
        let mut out_both = Vec::new();
        dec_both.feed_at(b"\x1b]", false, t0, &mut out_both);
        dec_both.feed_at(b"\x1b", false, t0 + std::time::Duration::from_millis(210), &mut out_both);
        assert_eq!(dec_both.flush_expired_esc(t0 + std::time::Duration::from_millis(260), &mut out_both), None);
        assert!(out_both.is_empty());
        assert!(dec_both.next_deadline().is_none());
    }

    #[test]
    fn incomplete_csi_and_double_esc_csi_flush_after_seq_timeout_and_recover() {
        let t0 = std::time::Instant::now();

        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.feed_at(b"\x1b[", false, t0, &mut out);
        assert!(out.is_empty());
        assert!(dec.csi_deadline().is_some());
        assert!(dec.flush_expired_esc(t0 + crate::term_input::EscJoin::ESC_TIMEOUT, &mut out).is_none());
        let expired = t0 + crate::term_input::EscJoin::SEQ_TIMEOUT;
        assert_eq!(dec.flush_expired_esc(expired, &mut out), Some(t0));
        assert_eq!(
            out,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('['), Modifiers::NONE)),
            ]
        );
        assert!(dec.next_deadline().is_none());
        out.clear();
        dec.feed_at(b"\x1b[D", false, expired, &mut out);
        assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE))]);

        let mut dec2 = LiveDecoder::default();
        let mut out2 = Vec::new();
        dec2.feed_at(b"\x1b\x1b[", false, t0, &mut out2);
        assert_eq!(dec2.flush_expired_esc(expired, &mut out2), Some(t0));
        assert_eq!(
            out2,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('['), Modifiers::NONE)),
            ]
        );
    }

    #[test]
    fn split_multibyte_utf8_across_short_reads_decodes_cleanly() {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.feed(b"\xf0\x9f", false, &mut out);
        assert!(out.is_empty());
        dec.feed(b"\x98\x80", false, &mut out);
        assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Char('😀'), Modifiers::NONE))]);

        out.clear();
        dec.feed(b"\xe3\x81", false, &mut out);
        assert!(out.is_empty());
        dec.feed(b"\x82", false, &mut out);
        assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Char('あ'), Modifiers::NONE))]);
    }

    #[test]
    fn pending_ss3_alt_with_non_arrow_or_esc_does_not_corrupt_following_csi() {
        let mut dec_same = LiveDecoder::default();
        let mut out_same = Vec::new();
        dec_same.feed(b"\x1b\x1bO\x1b[D", false, &mut out_same);
        assert_eq!(
            out_same,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
                Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE)),
            ]
        );

        let t0 = std::time::Instant::now();
        let mut dec_split = LiveDecoder::default();
        let mut out_split = Vec::new();
        dec_split.feed_at(b"\x1b\x1bO", false, t0, &mut out_split);
        assert!(out_split.is_empty());
        dec_split.feed_at(b"\x1b[D", false, t0 + std::time::Duration::from_millis(2), &mut out_split);
        assert_eq!(out_split, out_same);
    }

    #[test]
    fn incomplete_ss3_prefixes_recover_under_esc_timeout() {
        let t0 = std::time::Instant::now();
        let expired = t0 + crate::term_input::EscJoin::ESC_TIMEOUT;

        // 1) Direct `\x1bO` without trailing byte sets `esc_deadline` and flushes on timeout.
        let mut dec1 = LiveDecoder::default();
        let mut out1 = Vec::new();
        dec1.feed_at(b"\x1bO", false, t0, &mut out1);
        assert!(out1.is_empty(), "bare ESC O must wait within ESC_TIMEOUT: {out1:?}");
        assert!(dec1.esc_deadline().is_some(), "bare ESC O must arm esc_deadline");
        assert_eq!(dec1.flush_expired_esc(expired, &mut out1), Some(t0));
        assert_eq!(
            out1,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
            ]
        );
        assert!(dec1.next_deadline().is_none());
        // Subsequent normal input must not be swallowed or corrupted.
        out1.clear();
        dec1.feed_at(b"x", false, expired, &mut out1);
        assert_eq!(out1, vec![Event::Key(KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE))]);

        // 2) Split `\x1b` followed by `O` also tracks `esc_deadline` and recovers on timeout.
        let mut dec2 = LiveDecoder::default();
        let mut out2 = Vec::new();
        dec2.feed_at(b"\x1b", false, t0, &mut out2);
        dec2.feed_at(b"O", false, t0 + std::time::Duration::from_millis(2), &mut out2);
        assert!(out2.is_empty(), "split ESC + O must wait within ESC_TIMEOUT: {out2:?}");
        assert!(dec2.esc_deadline().is_some(), "split ESC + O must arm esc_deadline");
        assert!(dec2.flush_expired_esc(expired + std::time::Duration::from_millis(2), &mut out2).is_some());
        assert_eq!(
            out2,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
            ]
        );
        out2.clear();
        dec2.feed_at(b"y", false, expired + std::time::Duration::from_millis(2), &mut out2);
        assert_eq!(out2, vec![Event::Key(KeyEvent::new(KeyCode::Char('y'), Modifiers::NONE))]);

        // 3) Split `\x1bO` followed by `P` (F1) within timeout still decodes as F1.
        let mut dec3 = LiveDecoder::default();
        let mut out3 = Vec::new();
        dec3.feed_at(b"\x1bO", false, t0, &mut out3);
        dec3.feed_at(b"P", false, t0 + std::time::Duration::from_millis(2), &mut out3);
        assert_eq!(out3, vec![Event::Key(KeyEvent::new(KeyCode::Function(1), Modifiers::NONE))]);

        // 4) Split `\x1bO` followed by non-SS3 `\x1b[D` within timeout flushes Esc+O and decodes Left.
        let mut dec4 = LiveDecoder::default();
        let mut out4 = Vec::new();
        dec4.feed_at(b"\x1bO", false, t0, &mut out4);
        dec4.feed_at(b"\x1b[D", false, t0 + std::time::Duration::from_millis(2), &mut out4);
        assert_eq!(
            out4,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
                Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE)),
            ]
        );
    }
}
