//! Key bindings: resolving a key in a layer (design note B1 §2.3). The stack is walked from the
//! top; an action that declines (`run_action` → false) passes the key to the next binding, and
//! when the stack runs out the layer's fallback gets it (the editor, or nothing in the
//! transcript). Typing and unbound keys never reach Lua (SPEC §6.2).

use crate::app::*;

impl App {
    /// Run `key`'s bindings in `layer`; false when none took it.
    pub(in crate::app) fn run_bindings(&mut self, layer: Layer, key: &str) -> bool {
        if self.keymap.stack(layer, key).is_empty() {
            return false;
        }
        let actions: Vec<String> = self.keymap.candidates(layer, key).map(str::to_owned).collect();
        actions.iter().any(|a| self.run_action(a))
    }
}
