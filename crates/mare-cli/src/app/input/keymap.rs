//! Key bindings: resolving a key in a layer (design note B1 §2.3). The stack is walked from the
//! top, skipping bindings whose `when` doesn't hold; an action that declines (`run_action` →
//! false) passes the key to the next binding, and when the stack runs out the layer's fallback
//! gets it (the editor, or nothing in the transcript). Typing and unbound keys never reach Lua
//! (SPEC §6.2).

use mare_shared::bindings::{COMPLETION_OPEN, EDITOR_EMPTY, PASTE_BURST, WORKING};

use crate::app::*;

impl App {
    /// Run `key`'s bindings in `layer`; false when none took it.
    pub(in crate::app) fn run_bindings(&mut self, layer: Layer, key: &str) -> bool {
        let stack = self.keymap.stack(layer, key);
        if stack.is_empty() {
            return false;
        }
        // the predicates are read only for a stack that has a condition
        let state = if stack.iter().all(|e| e.when.always()) { 0 } else { self.key_state() };
        let actions: Vec<String> = self.keymap.candidates(layer, key, state).map(str::to_owned).collect();
        actions.iter().any(|a| self.run_action(a))
    }

    /// The `when` predicates that hold now, as bits (`mare_shared::bindings`).
    fn key_state(&self) -> u8 {
        let bit = |on: bool, b: u8| if on { b } else { 0 };
        bit(self.editor.is_empty(), EDITOR_EMPTY)
            | bit(self.completion.is_some(), COMPLETION_OPEN)
            | bit(self.burst_enabled && self.burst.active(Instant::now()), PASTE_BURST)
            | bit(self.working.is_some(), WORKING)
    }
}
