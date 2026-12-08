//! Paste handling without (or around) bracketed paste.
//!
//! - [`PasteBurst`]: terminals that don't send bracketed-paste markers deliver a paste as a fast
//!   stream of key events, so an Enter inside it would submit half the paste. Characters are
//!   still inserted as they arrive; when they come faster than a person types, an Enter shortly
//!   after inserts a newline instead of submitting (Copyright 2025 OpenAI, Apache-2.0).
//! - [`PasteGuard`]: Windows Terminal and conhost send one extra Enter right after a bracketed
//!   paste ends; an Enter on its own within 150 ms of a paste is ignored.

use std::time::{Duration, Instant};

/// Minimum characters in a burst before paste detection triggers.
const MIN_CHARS: u16 = 3;
/// Window after a burst during which Enter inserts a newline instead of submitting.
const ENTER_SUPPRESS_WINDOW: Duration = Duration::from_millis(120);
/// Maximum inter-key interval for detecting the start of a paste burst across all platforms.
pub const CHAR_INTERVAL: Duration = Duration::from_millis(8);
/// Maximum idle interval between characters that keeps an already-active paste burst alive
/// (Windows delivers unbracketed pastes in slower chunks).
#[cfg(not(windows))]
const ACTIVE_IDLE_TIMEOUT: Duration = Duration::from_millis(8);
#[cfg(windows)]
const ACTIVE_IDLE_TIMEOUT: Duration = Duration::from_millis(60);
/// Guard window to ignore a stray Enter right after a bracketed paste.
pub const GUARD_WINDOW: Duration = Duration::from_millis(150);

#[derive(Default, Debug)]
pub struct PasteBurst {
    last_char: Option<Instant>,
    run: u16,
    window_until: Option<Instant>,
    pending_help: Option<(char, Instant)>,
}

impl PasteBurst {
    /// A plain character (no Ctrl/Alt) was typed and inserted.
    pub fn on_char(&mut self, now: Instant) {
        self.on_char_with_active_timeout(now, ACTIVE_IDLE_TIMEOUT);
    }

    fn on_char_with_active_timeout(&mut self, now: Instant, active_idle_timeout: Duration) {
        let continuing_active = self.run >= MIN_CHARS
            && self.last_char.is_some_and(|prev| now.saturating_duration_since(prev) <= active_idle_timeout);
        let interval = if continuing_active { active_idle_timeout } else { CHAR_INTERVAL };
        match self.last_char {
            Some(prev) if now.saturating_duration_since(prev) <= interval => self.run = self.run.saturating_add(1),
            _ => self.run = 1,
        }
        self.last_char = Some(now);
        if self.run >= MIN_CHARS {
            self.window_until = Some(now + ENTER_SUPPRESS_WINDOW);
        }
    }

    /// Hold a leading single-key help char (e.g. `?`) briefly to distinguish a lone keypress from
    /// the start of an unbracketed paste burst.
    pub fn hold_help(&mut self, ch: char, now: Instant) {
        self.pending_help = Some((ch, now));
    }

    pub fn take_pending_help(&mut self) -> Option<(char, Instant)> {
        self.pending_help.take()
    }

    /// Deadline at which a held leading help char should fire as a normal shortcut.
    pub fn pending_help_deadline(&self) -> Option<Instant> {
        self.pending_help.map(|(_, at)| at + CHAR_INTERVAL + Duration::from_millis(1))
    }

    /// Promote a held leading char when a second plain char arrives at paste speed.
    pub fn promote_pending_help(&mut self, now: Instant) {
        self.pending_help = None;
        self.run = 1;
        self.last_char = Some(now);
        self.window_until = Some(now + ENTER_SUPPRESS_WINDOW);
    }

    fn extend_burst(&mut self, now: Instant) -> bool {
        let in_window = self.window_until.is_some_and(|t| now <= t);
        let right_after_burst =
            self.run >= MIN_CHARS && self.last_char.is_some_and(|t| now.saturating_duration_since(t) <= CHAR_INTERVAL);
        if in_window || right_after_burst {
            self.window_until = Some(now + ENTER_SUPPRESS_WINDOW);
            self.last_char = Some(now);
            true
        } else {
            false
        }
    }

    /// Enter arrived: true = insert a newline (it's part of a paste), false = submit.
    /// A newline keeps the window open for the rest of the paste.
    pub fn enter_is_newline(&mut self, now: Instant) -> bool {
        self.extend_burst(now)
    }

    /// Tab arrived: true = insert literal tab (it's part of an active paste burst), false =
    /// let normal Tab behavior (completion) run.
    pub fn tab_is_literal(&mut self, now: Instant) -> bool {
        self.extend_burst(now)
    }

    /// Inside a paste burst right now (single-key shortcuts like `?` must not fire).
    pub fn active(&self, now: Instant) -> bool {
        self.window_until.is_some_and(|t| now <= t)
    }

    /// True once two or more plain characters arrive at paste speed or while a burst window is active.
    pub fn in_burst_sequence(&self, now: Instant) -> bool {
        self.active(now)
            || (self.run >= 2 && self.last_char.is_some_and(|t| now.saturating_duration_since(t) <= CHAR_INTERVAL))
    }

    /// Any other key (arrows, Ctrl/Alt chords, Esc): typing after it starts fresh.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[derive(Debug)]
pub struct PasteGuard {
    enabled: bool,
    pasted_at: Option<Instant>,
}

impl Default for PasteGuard {
    fn default() -> Self {
        Self::with_enabled(true)
    }
}

impl PasteGuard {
    pub fn with_enabled(enabled: bool) -> Self {
        Self { enabled, pasted_at: None }
    }

    /// Enable post-paste stray-Enter suppression only for Windows Terminal (`WT_SESSION`,
    /// including WSL) and legacy Windows `conhost`.
    pub fn for_env(var: &dyn Fn(&str) -> Option<String>) -> Self {
        Self::with_enabled(should_guard_env(cfg!(windows), var))
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.pasted_at = None;
        }
    }

    /// A bracketed paste ended.
    pub fn pasted(&mut self, now: Instant) {
        if self.enabled {
            self.pasted_at = Some(now);
        }
    }

    /// An Enter on its own: true = it's the terminal's stray Enter, ignore it.
    pub fn swallow_enter(&mut self, now: Instant) -> bool {
        let stray = self.enabled && self.pasted_at.is_some_and(|t| now.saturating_duration_since(t) <= GUARD_WINDOW);
        self.pasted_at = None; // only the first Enter after a paste
        stray
    }

    /// Any other input after the paste: the guard is spent.
    pub fn clear(&mut self) {
        self.pasted_at = None;
    }
}

fn should_guard_env(is_windows: bool, var: &dyn Fn(&str) -> Option<String>) -> bool {
    let wt_session = var("WT_SESSION").is_some_and(|v| !v.is_empty());
    if wt_session {
        return true;
    }
    if !is_windows {
        return false;
    }
    matches!(
        crate::termdetect::detect(var),
        crate::termdetect::TermKind::WindowsTerminal | crate::termdetect::TermKind::LegacyConhost
    )
}

fn decode_percent(s: &str) -> String {
    percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned()
}

fn strip_windows_drive_slash(path: &str) -> Option<&str> {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && matches!(bytes[2], b':' | b'|')
        && (bytes.len() == 3 || matches!(bytes[3], b'/' | b'\\'))
    {
        Some(&path[1..])
    } else if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && matches!(bytes[1], b':' | b'|')
        && (bytes.len() == 2 || matches!(bytes[2], b'/' | b'\\'))
    {
        Some(path)
    } else {
        None
    }
}

fn normalize_windows_drive(s: &str) -> String {
    let mut chars: Vec<char> = s.chars().collect();
    if chars.len() >= 2 && chars[0].is_ascii_alphabetic() && chars[1] == '|' {
        chars[1] = ':';
    }
    chars.into_iter().map(|c| if c == '/' { '\\' } else { c }).collect()
}

fn decode_file_url(raw: &str, windows_paths: bool) -> Option<String> {
    let prefix = raw.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &raw[7..];
    if !windows_paths {
        if let Some(after_local) = rest
            .strip_prefix("localhost/")
            .or_else(|| rest.get(..10).filter(|h| h.eq_ignore_ascii_case("localhost/")).map(|_| &rest[10..]))
        {
            return Some(decode_percent(&format!("/{after_local}")));
        }
        return Some(decode_percent(rest));
    }

    if let Some(unc) = rest.strip_prefix("//").filter(|s| !s.starts_with('/')) {
        return Some(format!("\\\\{}", decode_percent(unc).replace('/', "\\")));
    }
    let (auth, path_part) = if rest.starts_with('/') {
        ("", rest)
    } else if let Some((host, _)) = rest.split_once('/') {
        if strip_windows_drive_slash(rest).is_some() { ("", rest) } else { (host, &rest[host.len()..]) }
    } else {
        return Some(decode_percent(rest));
    };

    let decoded_auth = decode_percent(auth);
    let decoded_path = decode_percent(path_part);
    if decoded_auth.is_empty() || decoded_auth.eq_ignore_ascii_case("localhost") {
        if let Some(drive_path) = strip_windows_drive_slash(&decoded_path) {
            return Some(normalize_windows_drive(drive_path));
        }
        return Some(decoded_path);
    }
    Some(format!("\\\\{}{}", decoded_auth, decoded_path.replace('/', "\\")))
}

/// Files dropped on the terminal arrive as a paste of their paths, written the way the terminal
/// quotes them: `'…'` / `"…"`, backslash-escaped (`my\ file.png`), or `file://` URLs
/// (percent-encoded), several separated by spaces or newlines. Returns the paths, or nothing
/// when the text is no such list (a `\` that escapes nothing — a Windows path — stays a `\`).
pub fn dropped_paths(text: &str) -> Vec<String> {
    dropped_paths_for(text, cfg!(windows))
}

fn dropped_paths_for(text: &str, windows_paths: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut chars = text.trim().chars().peekable();
    let finish = |cur: &mut String, out: &mut Vec<String>| {
        let p = std::mem::take(cur);
        out.push(decode_file_url(&p, windows_paths).unwrap_or(p));
    };
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (None, '\\') if chars.peek().is_some_and(|n| " '\"()&;$`!*?[]{}#<>|~\\".contains(*n)) => {
                cur.push(chars.next().unwrap_or('\\'));
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    finish(&mut cur, &mut out);
                    started = false;
                }
            }
            (None, c) => {
                cur.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Vec::new();
    }
    if started {
        finish(&mut cur, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_fast_burst_turns_enter_into_a_newline_but_typing_submits() {
        let t0 = Instant::now();
        let mut b = PasteBurst::default();
        for i in 0..5 {
            b.on_char(t0 + MS * i);
        }
        assert!(b.enter_is_newline(t0 + MS * 6), "Enter inside a paste is a newline");
        b.on_char(t0 + MS * 7);
        assert!(b.enter_is_newline(t0 + MS * 8), "the window carries through the whole paste");
        assert!(b.active(t0 + MS * 9));
        // a person typing: slower than the burst interval
        let mut b = PasteBurst::default();
        for i in 0..5u32 {
            b.on_char(t0 + Duration::from_millis(80) * i);
        }
        assert!(!b.enter_is_newline(t0 + Duration::from_millis(400)), "typed text submits");
        // an Enter long after the burst submits too
        let mut b = PasteBurst::default();
        for i in 0..5 {
            b.on_char(t0 + MS * i);
        }
        assert!(!b.enter_is_newline(t0 + Duration::from_millis(500)));
    }

    #[test]
    fn tab_inside_active_burst_is_literal_and_extends_window() {
        let t0 = Instant::now();
        let mut b = PasteBurst::default();
        // Outside an active burst (typed Tab or < MIN_CHARS), Tab is not captured.
        assert!(!b.tab_is_literal(t0));
        b.on_char(t0 + MS);
        b.on_char(t0 + MS * 2);
        assert!(!b.tab_is_literal(t0 + MS * 3), "2 chars below MIN_CHARS must not swallow Tab");

        // After >= MIN_CHARS fast chars (last at t0 + 3ms -> original window_until = t0 + 123ms),
        // Tab is literal and extends window_until from the Tab timestamp (t0 + 80ms -> t0 + 200ms).
        let mut b = PasteBurst::default();
        for i in 0..4 {
            b.on_char(t0 + MS * i);
        }
        assert!(b.tab_is_literal(t0 + MS * 5));
        assert!(b.active(t0 + MS * 6));
        assert!(b.tab_is_literal(t0 + Duration::from_millis(80)));
        // At 150ms the pre-Tab burst window (125ms) has expired, so Enter is only treated as a
        // newline if Tab actually extended the burst window to 200ms.
        assert!(b.enter_is_newline(t0 + Duration::from_millis(150)), "Tab must refresh burst window");
        assert!(!b.tab_is_literal(t0 + Duration::from_millis(300)), "expired burst releases Tab");
    }

    #[test]
    fn fast_typing_at_30ms_submits_while_windows_active_timeout_only_extends_started_burst() {
        assert_eq!(CHAR_INTERVAL, Duration::from_millis(8));
        let t0 = Instant::now();
        let win_active_timeout = Duration::from_millis(60);

        // Fast human typing (~30 ms/char) + Enter must submit even under Windows active timeout.
        let mut typed = PasteBurst::default();
        for i in 0..4u32 {
            typed.on_char_with_active_timeout(t0 + Duration::from_millis(30) * i, win_active_timeout);
        }
        assert!(!typed.active(t0 + Duration::from_millis(100)));
        assert!(!typed.in_burst_sequence(t0 + Duration::from_millis(100)));
        assert!(!typed.enter_is_newline(t0 + Duration::from_millis(110)), "fast typing + Enter must submit");

        // Once a burst starts at <=8 ms/char, Windows slower chunk spacing (<=60 ms) keeps it active.
        let mut pasted = PasteBurst::default();
        for i in 0..3u32 {
            pasted.on_char_with_active_timeout(t0 + Duration::from_millis(2) * i, win_active_timeout);
        }
        pasted.on_char_with_active_timeout(t0 + Duration::from_millis(44), win_active_timeout);
        pasted.on_char_with_active_timeout(t0 + Duration::from_millis(84), win_active_timeout);
        assert!(pasted.active(t0 + Duration::from_millis(180)));
        assert!(pasted.enter_is_newline(t0 + Duration::from_millis(180)));
    }

    #[test]
    fn dropped_files_paste_as_quoted_escaped_or_url_paths() {
        assert_eq!(dropped_paths("/tmp/a.png"), vec!["/tmp/a.png"]);
        assert_eq!(dropped_paths("'/tmp/my shot.png' "), vec!["/tmp/my shot.png"]);
        assert_eq!(dropped_paths("/tmp/my\\ shot\\(1\\).png /tmp/b.jpg"), vec!["/tmp/my shot(1).png", "/tmp/b.jpg"]);
        assert_eq!(dropped_paths("\"C:\\Users\\me\\a b.png\""), vec!["C:\\Users\\me\\a b.png"]);
        assert_eq!(dropped_paths("C:\\Users\\me\\a.png"), vec!["C:\\Users\\me\\a.png"], "a Windows path keeps `\\`");
        assert_eq!(dropped_paths("file:///tmp/a%20b.png\nfile:///tmp/c.png"), vec!["/tmp/a b.png", "/tmp/c.png"]);
        assert_eq!(dropped_paths("file:///tmp/caf%C3%A9%20%E2%9C%93%2f.png"), vec!["/tmp/café ✓/.png"]);
        assert_eq!(dropped_paths("file:///tmp/%FF%FE.png"), vec!["/tmp/\u{FFFD}\u{FFFD}.png"]);
        assert_eq!(dropped_paths("file:///tmp/100%25%zz%2.png%"), vec!["/tmp/100%%zz%2.png%"]);
        assert_eq!(dropped_paths("file://localhost/tmp/a%20b.png"), vec!["/tmp/a b.png"]);
        assert_eq!(dropped_paths_for("file:///C:/Users/me/My%20Photo.png", true), vec![r"C:\Users\me\My Photo.png"]);
        assert_eq!(
            dropped_paths_for("file://localhost/c:/Users/me/caf%C3%A9%20pic.png", true),
            vec![r"c:\Users\me\café pic.png"]
        );
        assert_eq!(dropped_paths_for("FILE:///D|/shots/a%20b.png", true), vec![r"D:\shots\a b.png"]);
        assert_eq!(dropped_paths_for("file://server/share/My%20Shot.png", true), vec![r"\\server\share\My Shot.png"]);
        #[cfg(windows)]
        assert_eq!(dropped_paths("file:///C:/Users/me/My%20Photo.png"), vec![r"C:\Users\me\My Photo.png"]);
        assert!(dropped_paths("'unclosed").is_empty());
        assert!(dropped_paths("  ").is_empty());
    }

    #[test]
    fn the_stray_enter_right_after_a_bracketed_paste_is_ignored_once() {
        let t0 = Instant::now();
        let mut g = PasteGuard::with_enabled(true);
        g.pasted(t0);
        assert!(g.swallow_enter(t0 + Duration::from_millis(20)));
        assert!(!g.swallow_enter(t0 + Duration::from_millis(30)), "only the first one");
        g.pasted(t0);
        assert!(!g.swallow_enter(t0 + Duration::from_millis(200)), "a deliberate Enter later submits");

        let mut unix = PasteGuard::with_enabled(false);
        unix.pasted(t0);
        assert!(!unix.swallow_enter(t0 + Duration::from_millis(20)), "disabled guard never swallows Enter");

        assert!(!should_guard_env(false, &|_| None));
        assert!(should_guard_env(false, &|k| (k == "WT_SESSION").then(|| "wt-1".into())));
        assert!(should_guard_env(true, &|_| None));
        assert!(!should_guard_env(true, &|k| (k == "TERM_PROGRAM").then(|| "WezTerm".into())));
    }
}
