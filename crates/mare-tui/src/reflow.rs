//! Resize reflow (SPEC §6.4.1 "窗口缩放"). The in-memory records are the source of truth: after
//! the terminal width settles, mare rebuilds what it committed at the new width.
//!
//! - 75 ms trailing debounce (Codex `transcript_reflow.rs` `TRANSCRIPT_REFLOW_DEBOUNCE`): a drag
//!   rebuilds once, at the final width; one more repaint follows another 75 ms later, because
//!   tmux and VS Code may draw a frame or two at a wrong size first (§8.1 part two);
//! - replayed rows are capped per terminal (Codex `resize_reflow_cap.rs`): replaying more rows
//!   than the terminal keeps is wasted work;
//! - `resize_replay = "visible"` (default) clears only the screen and replays the recent part
//!   (earlier history and other programs' output stay, with their old wrapping);
//!   `"full"` sends CSI 3J (clears the terminal's whole scrollback) and replays up to the cap.
//!
//! The debounce and the caps are ported from Codex (`codex-rs/tui/src/transcript_reflow.rs`,
//! `resize_reflow_cap.rs`; Copyright 2025 OpenAI, Apache-2.0 — see THIRD_PARTY_NOTICES.md).

use std::time::{Duration, Instant};

pub const DEBOUNCE: Duration = Duration::from_millis(75);

const VSCODE_MAX_ROWS: usize = 1_000;
const WINDOWS_TERMINAL_MAX_ROWS: usize = 9_001;
const WEZTERM_MAX_ROWS: usize = 3_500;
const ALACRITTY_MAX_ROWS: usize = 10_000;
/// Codex `DEFAULT_TERMINAL_RESIZE_REFLOW_FALLBACK_MAX_ROWS`
const FALLBACK_MAX_ROWS: usize = 1_000;

/// Rows a full replay may write, by terminal (documented scrollback defaults).
pub fn max_rows(var: &dyn Fn(&str) -> Option<String>) -> usize {
    let prog = var("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
    let term = var("TERM").unwrap_or_default().to_ascii_lowercase();
    if prog == "vscode" || var("VSCODE_INJECTION").is_some() {
        VSCODE_MAX_ROWS
    } else if var("WT_SESSION").is_some() {
        WINDOWS_TERMINAL_MAX_ROWS
    } else if prog == "wezterm" || var("WEZTERM_EXECUTABLE").is_some() {
        WEZTERM_MAX_ROWS
    } else if term == "alacritty" || var("ALACRITTY_WINDOW_ID").is_some() {
        ALACRITTY_MAX_ROWS
    } else {
        FALLBACK_MAX_ROWS
    }
}

/// How committed history is replayed after a width change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replay {
    Visible,
    Full,
}

impl Replay {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("full") => Self::Full,
            _ => Self::Visible,
        }
    }
}

/// Debounce state: a resize schedules a rebuild 75 ms out (pushed back by each further resize);
/// a rebuild schedules one follow-up repaint.
#[derive(Debug, Default)]
pub struct ReflowState {
    rebuild_at: Option<Instant>,
    repaint_at: Option<Instant>,
    rebuilt_width: Option<usize>,
}

/// What is due now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    Rebuild,
    Repaint,
}

impl ReflowState {
    /// The terminal reported a new size.
    pub fn resized(&mut self, width: usize, now: Instant) {
        if self.rebuilt_width.is_none() {
            self.rebuilt_width = Some(width);
            return;
        }
        if self.rebuilt_width != Some(width) {
            self.rebuild_at = Some(now + DEBOUNCE);
        }
        // a height-only change or a return to the rebuilt width still gets a repaint
        self.repaint_at = Some(now + DEBOUNCE);
    }

    /// Record the width the first frame was drawn at (no rebuild for it).
    pub fn initial(&mut self, width: usize) {
        self.rebuilt_width.get_or_insert(width);
    }

    /// The next deadline, if any.
    pub fn next(&self) -> Option<Instant> {
        match (self.rebuild_at, self.repaint_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// What's due at `now` (a rebuild wins over a repaint). Taking it clears it; a rebuild
    /// schedules the follow-up repaint.
    pub fn take_due(&mut self, now: Instant, width: usize) -> Option<Due> {
        if self.rebuild_at.is_some_and(|t| now >= t) {
            self.rebuild_at = None;
            self.rebuilt_width = Some(width);
            self.repaint_at = Some(now + DEBOUNCE);
            return Some(Due::Rebuild);
        }
        if self.repaint_at.is_some_and(|t| now >= t) {
            self.repaint_at = None;
            return Some(Due::Repaint);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_rebuilds_once_at_the_final_width_then_repaints_once_more() {
        let t0 = Instant::now();
        let mut r = ReflowState::default();
        r.initial(80);
        for (i, w) in [70, 60, 50].into_iter().enumerate() {
            r.resized(w, t0 + Duration::from_millis(i as u64 * 20));
        }
        let last = t0 + Duration::from_millis(40);
        assert_eq!(r.take_due(last + Duration::from_millis(74), 50), None, "debounced");
        assert_eq!(r.take_due(last + DEBOUNCE, 50), Some(Due::Rebuild));
        assert_eq!(r.take_due(last + DEBOUNCE + Duration::from_millis(10), 50), None);
        assert_eq!(r.take_due(last + DEBOUNCE * 2, 50), Some(Due::Repaint), "the follow-up repaint");
        assert_eq!(r.next(), None);
    }

    #[test]
    fn height_only_changes_repaint_without_rebuilding() {
        let t0 = Instant::now();
        let mut r = ReflowState::default();
        r.initial(80);
        r.resized(80, t0);
        assert_eq!(r.take_due(t0 + DEBOUNCE, 80), Some(Due::Repaint));
    }

    #[test]
    fn row_caps_follow_the_terminal() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(max_rows(&env(&[("TERM_PROGRAM", "vscode")])), 1_000);
        assert_eq!(max_rows(&env(&[("WT_SESSION", "x")])), 9_001);
        assert_eq!(max_rows(&env(&[("TERM_PROGRAM", "WezTerm")])), 3_500);
        assert_eq!(max_rows(&env(&[("TERM", "alacritty")])), 10_000);
        assert_eq!(max_rows(&env(&[])), 1_000);
    }
}
