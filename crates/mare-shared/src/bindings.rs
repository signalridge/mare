//! Key bindings by layer (SPEC §6.3.1): the core's copy of `mare.keymap`'s stacks. Lua owns the
//! stacks (preset/keymap.lua); every change sends one key's whole stack for one layer
//! ([`crate::ui::UiCmd::SetBindings`]), so this is a cache the key handler reads without Lua.
//!
//! A layer is the surface that owns the keys (Yazi `core.rs` layers): `editor` (the input) and
//! `transcript` (Ctrl+T and plugin views). The modal names are reserved: their keys stay in their
//! components for now (design note B1 §6), and binding them is an error rather than a no-op.

use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layer {
    Editor,
    Transcript,
}

/// Modal names that may become layers; binding one is refused with a clear message.
const RESERVED: [&str; 5] = ["select", "confirm", "input", "help", "info"];

impl Layer {
    pub const ALL: [Self; 2] = [Self::Editor, Self::Transcript];

    pub fn name(self) -> &'static str {
        match self {
            Self::Editor => "editor",
            Self::Transcript => "transcript",
        }
    }

    /// A `mare.keymap.set` mode name; the error says what to write instead (Neovim refuses
    /// unknown modes too).
    pub fn parse(mode: &str) -> Result<Self, String> {
        match mode {
            "editor" => Ok(Self::Editor),
            "transcript" => Ok(Self::Transcript),
            m if RESERVED.contains(&m) => Err(format!(
                "mode \"{m}\" can't be bound yet (its keys belong to the dialog) — use \"editor\" or \"transcript\""
            )),
            m => Err(format!(
                "unknown mode \"{m}\" — use \"editor\" (the input; Neovim's \"n\"/\"i\") or \"transcript\" (Ctrl+T and plugin views)"
            )),
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// One binding of a key in a layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// a core action ("transcript"), a named Lua action, or a Lua function id ("fn:3")
    pub action: String,
    /// order of binding across all keys (newest is highest): `keys_for` lists newest first
    pub seq: u64,
}

#[derive(Clone, Debug, Default)]
struct LayerMap {
    /// key → stack, bottom first
    binds: HashMap<String, Vec<Entry>>,
    /// every proper prefix of a key sequence ("ctrl+x" of "ctrl+x g"), precomputed so an unbound
    /// key costs one lookup instead of a scan
    prefixes: HashSet<String>,
}

impl LayerMap {
    fn reindex(&mut self) {
        self.prefixes.clear();
        for key in self.binds.keys() {
            let mut at = 0;
            while let Some(i) = key[at..].find(' ') {
                self.prefixes.insert(key[..at + i].to_string());
                at += i + 1;
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Keymap {
    layers: [LayerMap; 2],
}

impl Keymap {
    /// Replace `key`'s stack in `layer` (bottom first); an empty stack unbinds it.
    pub fn set(&mut self, layer: Layer, key: String, entries: Vec<Entry>) {
        let l = &mut self.layers[layer.index()];
        let seq = key.contains(' ');
        if entries.is_empty() {
            l.binds.remove(&key);
        } else {
            l.binds.insert(key, entries);
        }
        if seq {
            l.reindex();
        }
    }

    /// `key`'s stack in `layer`, bottom first (empty when unbound).
    pub fn stack(&self, layer: Layer, key: &str) -> &[Entry] {
        self.layers[layer.index()].binds.get(key).map_or(&[], Vec::as_slice)
    }

    /// `key` isn't bound itself but starts a longer binding (which-key waits for the next key).
    pub fn is_prefix(&self, layer: Layer, key: &str) -> bool {
        let l = &self.layers[layer.index()];
        !l.binds.contains_key(key) && l.prefixes.contains(key)
    }

    /// The actions to try for `key`, top of the stack first.
    pub fn candidates(&self, layer: Layer, key: &str) -> impl Iterator<Item = &str> {
        self.stack(layer, key).iter().rev().map(|e| e.action.as_str())
    }

    /// Every bound key of `layer` with its topmost action, sorted by key.
    pub fn bindings(&self, layer: Layer) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self.layers[layer.index()]
            .binds
            .iter()
            .filter_map(|(k, st)| st.last().map(|e| (k.clone(), e.action.clone())))
            .collect();
        out.sort();
        out
    }

    /// The keys that run `action` in `layer`, newest binding first. A binding counts unless an
    /// unconditional binding sits above it in its stack (then it can never fire).
    pub fn keys_for(&self, action: &str, layer: Layer) -> Vec<&str> {
        let mut found: Vec<(u64, &str)> = vec![];
        for (key, stack) in &self.layers[layer.index()].binds {
            if let Some(e) = stack.iter().rev().take(1).find(|e| e.action == action) {
                found.push((e.seq, key));
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        found.into_iter().map(|(_, k)| k).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(action: &str, seq: u64) -> Entry {
        Entry { action: action.into(), seq }
    }

    #[test]
    fn a_key_in_two_layers_is_two_bindings() {
        let mut km = Keymap::default();
        km.set(Layer::Editor, "q".into(), vec![e("quit", 1)]);
        km.set(Layer::Transcript, "q".into(), vec![e("view.close", 2)]);
        assert_eq!(km.candidates(Layer::Editor, "q").collect::<Vec<_>>(), ["quit"]);
        assert_eq!(km.candidates(Layer::Transcript, "q").collect::<Vec<_>>(), ["view.close"]);
        km.set(Layer::Transcript, "q".into(), vec![]);
        assert!(km.stack(Layer::Transcript, "q").is_empty());
        assert_eq!(km.bindings(Layer::Editor), [("q".to_string(), "quit".to_string())]);
    }

    #[test]
    fn prefixes_are_per_layer_and_follow_unbinding() {
        let mut km = Keymap::default();
        km.set(Layer::Editor, "ctrl+x g".into(), vec![e("git", 1)]);
        assert!(km.is_prefix(Layer::Editor, "ctrl+x"));
        assert!(!km.is_prefix(Layer::Transcript, "ctrl+x"));
        km.set(Layer::Editor, "ctrl+x g".into(), vec![]);
        assert!(!km.is_prefix(Layer::Editor, "ctrl+x"));
    }
}
