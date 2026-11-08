//! Main-screen renderer: finished content is written into the terminal's native scrollback;
//! the live area at the bottom is diff-redrawn inside synchronized-output brackets (CSI 2026).

use std::io::Write;

use super::style::{ColorMode, Line, line_to_ansi};

pub struct Renderer {
    prev: Vec<String>,
    prev_widths: Vec<usize>,
    /// row (within the live area) where the terminal cursor currently sits
    cursor_row: usize,
    pub color: ColorMode,
    pub width: usize,
    out: std::io::Stdout,
}

impl Renderer {
    pub fn new(width: usize) -> Self {
        Self {
            prev: vec![],
            prev_widths: vec![],
            cursor_row: 0,
            color: ColorMode::detect(),
            width,
            out: std::io::stdout(),
        }
    }

    /// Width changed: the previous live area may have re-wrapped; compute how many physical
    /// rows it occupies now so we can move back to its top.
    pub fn resize(&mut self, width: usize) {
        if width == self.width {
            return;
        }
        let old_cursor_rows: usize = self.prev_widths[..self.cursor_row.min(self.prev_widths.len())]
            .iter()
            .map(|w| w.max(&1).div_ceil(width.max(1)))
            .sum();
        let mut s = String::from("\x1b[?2026h");
        if old_cursor_rows > 0 {
            let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{old_cursor_rows}A"));
        }
        s.push_str("\r\x1b[J\x1b[?2026l");
        let _ = self.out.write_all(s.as_bytes());
        let _ = self.out.flush();
        self.prev.clear();
        self.prev_widths.clear();
        self.cursor_row = 0;
        self.width = width;
    }

    /// Forget the live area (after leaving the alternate screen or clearing the screen).
    pub fn invalidate(&mut self) {
        self.prev.clear();
        self.prev_widths.clear();
        self.cursor_row = 0;
    }

    /// Erase the live area entirely (used before exit / when handing the terminal to others).
    pub fn erase(&mut self) {
        let mut s = String::new();
        if self.cursor_row > 0 {
            let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{}A", self.cursor_row));
        }
        s.push_str("\r\x1b[J");
        let _ = self.out.write_all(s.as_bytes());
        let _ = self.out.flush();
        self.invalidate();
    }

    pub fn clear_screen(&mut self) {
        let _ = self.out.write_all(b"\x1b[2J\x1b[H");
        let _ = self.out.flush();
        self.invalidate();
    }

    /// Draw one frame. `commit` lines go to scrollback above the live area; `lines` is the new
    /// live area; `cursor` = (row, col) to park the real cursor (for IME), or None to hide it.
    pub fn draw(&mut self, commit: &[Line], lines: &[Line], cursor: Option<(usize, usize)>) {
        let w = self.width.max(1);
        let ansi: Vec<String> = lines.iter().map(|l| line_to_ansi(l, w, self.color)).collect();
        if commit.is_empty() && ansi == self.prev && cursor.map(|c| c.0) == Some(self.cursor_row) {
            // nothing changed except maybe the cursor column
            if let Some((_, col)) = cursor {
                let s = format!("\r\x1b[{}G\x1b[?25h", col + 1);
                let _ = self.out.write_all(s.as_bytes());
                let _ = self.out.flush();
            }
            return;
        }
        let mut s = String::with_capacity(4096);
        s.push_str("\x1b[?2026h\x1b[?25l");
        // go to the top of the live area
        if self.cursor_row > 0 {
            let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{}A", self.cursor_row));
        }
        s.push('\r');
        let mut first_changed = 0;
        if !commit.is_empty() {
            s.push_str("\x1b[J");
            for l in commit {
                s.push_str(&line_to_ansi(l, w, self.color));
                s.push_str("\r\n");
            }
            self.prev.clear();
        } else {
            while first_changed < ansi.len()
                && first_changed < self.prev.len()
                && ansi[first_changed] == self.prev[first_changed]
            {
                first_changed += 1;
            }
            if first_changed > 0 {
                let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{first_changed}B"));
            }
        }
        s.push_str("\x1b[J");
        for (i, a) in ansi.iter().enumerate().skip(first_changed) {
            if i > first_changed {
                s.push_str("\r\n");
            }
            s.push_str(a);
        }
        // when nothing was printed in this pass (pure shrink), we are at row first_changed
        // physical row of the cursor after printing (on a pure shrink we stay at first_changed)
        let row = if ansi.len() > first_changed { ansi.len() - 1 } else { first_changed };
        match cursor {
            Some((crow, ccol)) => {
                if row > crow {
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{}A", row - crow));
                } else if crow > row {
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{}B", crow - row));
                }
                let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\r\x1b[{}G\x1b[?25h", ccol + 1));
                self.cursor_row = crow;
            }
            None => {
                self.cursor_row = row;
            }
        }
        s.push_str("\x1b[?2026l");
        let _ = self.out.write_all(s.as_bytes());
        let _ = self.out.flush();
        self.prev_widths = lines.iter().map(|l| l.width().min(w)).collect();
        self.prev = ansi;
    }
}

/// Desktop-notification escape sequence (SPEC §6.8): OSC 9 (iTerm2, WezTerm, Ghostty, …),
/// OSC 777 (urxvt, foot, VTE terminals), kitty's OSC 99. `protocol` = "auto" | "osc9" |
/// "osc777" | "osc99". Inside tmux / GNU screen the sequence is wrapped in a DCS passthrough.
pub fn notification_sequence(title: &str, body: &str, protocol: &str) -> String {
    let clean = |s: &str| s.chars().filter(|c| !c.is_control() && *c != ';').collect::<String>();
    let (title, body) = (clean(title), clean(body));
    let proto = match protocol {
        "auto" | "" => detect_notification_protocol(),
        p => p,
    };
    let seq = match proto {
        "osc777" => format!("\x1b]777;notify;{title};{body}\x1b\\"),
        "osc99" => format!("\x1b]99;i=1:d=0;{title}\x1b\\\x1b]99;i=1:d=1:p=body;{body}\x1b\\"),
        _ => format!("\x1b]9;{title}: {body}\x07"),
    };
    passthrough(&seq)
}

fn detect_notification_protocol() -> &'static str {
    let term = std::env::var("TERM").unwrap_or_default();
    let prog = std::env::var("TERM_PROGRAM").unwrap_or_default();
    if std::env::var_os("KITTY_WINDOW_ID").is_some() || term.contains("kitty") {
        "osc99"
    } else if std::env::var_os("VTE_VERSION").is_some() || term.contains("rxvt") || term.starts_with("foot") {
        "osc777"
    } else {
        let _ = prog;
        "osc9"
    }
}

/// Wrap an escape sequence so tmux / screen forward it to the outer terminal.
fn passthrough(seq: &str) -> String {
    if std::env::var_os("TMUX").is_some() {
        // tmux: DCS tmux; <seq with every ESC doubled> ST (needs `allow-passthrough on`)
        format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
    } else if std::env::var("TERM").is_ok_and(|t| t.starts_with("screen")) {
        format!("\x1bP{seq}\x1b\\")
    } else {
        seq.to_string()
    }
}
