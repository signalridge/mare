//! Per-block disclosure: which blocks the user opened or closed on their own in fullscreen, and
//! the activation event that lets a plugin decide what a click on a block does.

use crate::app::*;

impl App {
    /// The Ctrl+O view for every block; each block's own choice is dropped with it.
    pub(in crate::app) fn set_expand_all(&mut self, value: bool) {
        let mut changed = self.expand_all != value;
        for b in &mut self.blocks {
            changed |= b.disclosure.take().is_some();
        }
        if !changed {
            return;
        }
        self.expand_all = value;
        self.transcript.invalidate_cache();
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.invalidate_cache();
        }
        self.refresh_held_commits();
        self.reflow.force_invalidated(app_now());
    }

    /// `ui.set_expanded`: open or close one block, or (`None`) let it follow the view again.
    /// Fullscreen only: inline, a finished block is already in the terminal's scrollback.
    pub(super) fn set_block_disclosure(&mut self, id: u64, value: Option<bool>) {
        let Some(fs) = self.fullscreen.as_mut() else { return };
        let Some(index) = self.blocks.iter().rposition(|b| b.id == id) else { return };
        let block = &mut self.blocks[index];
        let view = Expand::View(self.expand_all);
        let before = block.effective_expanded(view, self.show_reasoning);
        block.disclosure = value;
        let hold = fs.take_hold(id);
        if block.effective_expanded(view, self.show_reasoning) == before {
            return;
        }
        fs.invalidate_cache();
        if let Some(screen_row) = hold {
            fs.hold_block(index, screen_row);
        }
        if fs.is_scrolled_up() && fs.is_below_viewport(index) {
            fs.unseen_output = true;
        }
    }

    /// The transcript block drawn at a screen row: its id and the 0-based row within it.
    pub(super) fn block_at(&self, screen_row: u16) -> Option<(u64, usize)> {
        let (index, row) = self.fullscreen.as_ref()?.block_at(screen_row as usize)?;
        Some((self.blocks.get(index)?.id, row))
    }

    /// Tell plugins a block was activated. If one answers with `ui.set_expanded`, the block's
    /// first row stays where it is on screen.
    pub(super) fn activate_block(&mut self, id: u64, row: usize, source: &str) {
        let Some(index) = self.blocks.iter().rposition(|b| b.id == id) else { return };
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.arm_hold(id, index);
        }
        let b = &self.blocks[index];
        self.emit(
            "ui/block-activate",
            serde_json::json!({
                "block_id": id,
                "kind": b.kind,
                "row": row,
                "source": source,
                "expandable": b.expandable(),
                "expanded": b.effective_expanded(Expand::View(self.expand_all), self.show_reasoning),
            }),
        );
    }
}
