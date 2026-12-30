//! Switching the running TUI between fullscreen and inline (`ui.set_fullscreen`).
//!
//! The main screen survives behind fullscreen, and [`MainMark`] says what it holds of the
//! session. Going back inline therefore appends: the rows it lacks are written below what is
//! there by the normal commit path, and nothing on it (the shell's output before mare included)
//! is cleared or written twice, whatever `terminal.reflow.mode` says.

use super::fullscreen::MainMark;
use crate::app::*;
use mare_shared::ui::{FullscreenOutcome, FullscreenReply};

impl App {
    pub(super) fn set_fullscreen(&mut self, on: bool) -> FullscreenReply {
        let outcome = if on == self.is_fullscreen() {
            FullscreenOutcome::Unchanged
        } else if self.transcript.is_open() {
            // the overlay owns the alternate screen
            FullscreenOutcome::Blocked("transcript-open")
        } else if mare_tui::modes::handed_off() {
            FullscreenOutcome::Blocked("handed-off")
        } else {
            if self.select.active() {
                self.leave_select_mode();
            }
            if on {
                self.enter_fullscreen();
            } else {
                self.leave_fullscreen();
            }
            // a dialog takes no decision key before the new screen has shown it
            if let Some(Modal::Select { drawn, .. }) = self.modal.as_mut() {
                *drawn = false;
            }
            FullscreenOutcome::Switched
        };
        FullscreenReply { outcome, fullscreen: self.is_fullscreen() }
    }

    fn enter_fullscreen(&mut self) {
        let external_lines = self.uncommit_held();
        let main_mark = MainMark { block: self.committed, width: self.width };
        self.erase_live_area(app_now());
        mare_tui::modes::set_alt_screen(true);
        mare_tui::modes::set_mouse(true);
        let mut fs = FullscreenState::new();
        fs.main_mark = main_mark;
        fs.external_lines = external_lines;
        // `ui/reflow` goes out with the first frame, which knows the rows
        fs.pending_reflow_emit = true;
        self.fullscreen = Some(fs);
        self.screen_mode_changed();
    }

    fn leave_fullscreen(&mut self) {
        let Some(fs) = self.fullscreen.take() else { return };
        for b in &mut self.blocks {
            b.disclosure = None;
        }
        // erasing rows doesn't remove the Kitty images placed on them
        let images: String = fs
            .frame
            .iter()
            .flat_map(|row| mare_tui::image::kitty_ids(row))
            .map(mare_tui::image::kitty_delete)
            .collect();
        mare_tui::out::write(images.into_bytes());
        mare_tui::modes::set_mouse(false);
        mare_tui::modes::set_alt_screen(false);
        self.invalidate_live_area(app_now());
        self.invalidate_cpr();
        self.sync_position_known();
        // a rebuild scheduled for the fullscreen view would clear the main screen
        self.reflow = Default::default();
        self.reflow.initial(self.width);
        self.screen_mode_changed();

        self.external_lines_to_blocks(fs.external_lines);
        let rows = self.uncommit_from_mark(fs.main_mark);
        self.emit("ui/reflow", serde_json::json!({ "rows": rows, "preserved": true }));
    }

    /// The theme and the published capabilities depend on the mode. The layout revision stays: it
    /// would make presenters render again, and an update of a written block replays the scrollback.
    fn screen_mode_changed(&mut self) {
        *self.theme_cache.borrow_mut() = None;
        self.transcript.invalidate_cache();
        let mut caps = self.ui.caps.read().unwrap().clone();
        caps["alternate_screen"] = self.is_fullscreen().into();
        self.apply_caps(caps);
    }

    /// Captured output is kept beside the blocks in fullscreen. Inline it must be committed in
    /// order with them, so each run of lines becomes a block.
    fn external_lines_to_blocks(&mut self, lines: Vec<(usize, Line)>) {
        for run in lines.chunk_by(|a, b| a.0 == b.0).rev() {
            let id = self.ui.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let rows = run
                .iter()
                .map(|(_, line)| Node::Paragraph { line: line.clone(), indent: vec![], hard_wrap: true })
                .collect();
            let at = run[0].0.min(self.blocks.len());
            self.blocks.insert(at, Block::print(id, Node::Lines(rows)));
        }
    }

    /// Hand every row the main screen lacks to the commit path, at most `terminal.reflow.max_rows`
    /// of them: older ones would only push each other out of the scrollback. Returns the rows left
    /// to write.
    fn uncommit_from_mark(&mut self, mark: MainMark) -> usize {
        let (theme, w) = (self.theme(), self.width.max(10));
        let first = mark.block.min(self.blocks.len());
        if mark.width != self.width {
            for b in self.blocks[first..].iter_mut().filter(|b| b.partial > 0 || !b.finished) {
                b.rewidth_partial(w, &theme);
            }
        }
        let (_, cap) = self.reflow_policy();
        let expand_key = self.editor_action_key("toggle-expand");
        let _vp = mare_tui::image::viewport_rows(self.height.saturating_sub(1).max(1));
        let _measure = mare_tui::image::measure_only();
        let mut rows = 0;
        let mut start = self.blocks.len();
        while start > first && rows < cap {
            start -= 1;
            let b = &mut self.blocks[start];
            let all = b
                .render(
                    w,
                    &theme,
                    0,
                    Expand::View(self.expand_all),
                    self.show_reasoning,
                    expand_key.as_deref(),
                    &self.ui.i18n,
                )
                .len();
            rows += all.saturating_sub(b.partial) + usize::from(b.partial == 0 && start > 0);
        }
        if rows > cap && self.blocks[start].finished {
            self.blocks[start].partial += rows - cap;
            rows = cap;
        }
        self.committed = start;
        rows
    }
}
