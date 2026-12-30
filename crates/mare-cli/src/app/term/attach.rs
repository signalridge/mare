//! Detachable sessions: the terminal behind the TUI goes away and another one takes its place
//! while the session keeps running (`crate::detach`).

use super::probe::{forget_probe, reprobe_inband_full};
use crate::app::*;
use crate::detach::TerminalEvent;

/// How long the last frame may take to reach the terminal before it is let go.
const LAST_FRAME_WAIT: Duration = Duration::from_secs(1);

impl App {
    pub(in crate::app) fn handle_terminal_event(&mut self, event: &TerminalEvent) {
        match event {
            TerminalEvent::Detached => {
                self.detached = true;
                self.ui.detach_attached.store(false, std::sync::atomic::Ordering::Release);
                self.attach_pending = false;
            }
            TerminalEvent::Attached => {
                self.detached = false;
                self.ui.detach_attached.store(true, std::sync::atomic::Ordering::Release);
                // before the check: an editor's return must not turn on what only the old
                // terminal knew
                mare_tui::modes::terminal_replaced();
                if mare_tui::modes::handed_off() {
                    self.attach_pending = true;
                } else {
                    mare_tui::modes::resume();
                    self.redraw_on_new_terminal();
                }
            }
        }
    }

    /// The program that had the terminal when another one was attached is done.
    pub(in crate::app) fn finish_pending_attach(&mut self) {
        if std::mem::take(&mut self.attach_pending) {
            self.redraw_on_new_terminal();
        }
    }

    /// Everything on the new terminal is drawn from scratch, and it is asked what it can do.
    fn redraw_on_new_terminal(&mut self) {
        let now = app_now();
        // set again below when the new terminal reports pixels
        self.tty_cell_px = None;
        self.reacquire_terminal(now);
        forget_probe(self);
        self.rebuild_history();
        self.emit("ui/resume", serde_json::json!({}));
        if reprobe_inband_full(self) {
            // the query also asks for the cursor position: a frame drawn before the answer must
            // not take it for its own
            self.cpr_pending = true;
            self.cpr_cursor_row = self.renderer.cursor_row();
            self.cpr_position_epoch = self.renderer.position_epoch();
        }
    }

    /// Release the terminal and keep running.
    pub(in crate::app) fn detach_terminal(&mut self) {
        if !self.transcript.is_open() && !self.is_fullscreen() {
            self.erase_live_area(app_now());
        }
        mare_tui::out::wait_idle(LAST_FRAME_WAIT);
        crate::detach::detach();
        self.detached = true;
        self.ui.detach_attached.store(false, std::sync::atomic::Ordering::Release);
    }
}
