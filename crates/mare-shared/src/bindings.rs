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

/// The predicates a binding's `when` may name: a closed set the core reads from its own state,
/// one bit each (design note B1 §3). Plugins can't add Lua predicates: that would put Lua back on
/// every key (SPEC §6.2); an action that declines covers the rare complex case.
pub const EDITOR_EMPTY: u8 = 1;
pub const COMPLETION_OPEN: u8 = 2;
pub const PASTE_BURST: u8 = 4;
pub const WORKING: u8 = 8;
const PREDICATES: [(&str, u8); 4] = [
    ("editor_empty", EDITOR_EMPTY),
    ("completion_open", COMPLETION_OPEN),
    ("paste_burst", PASTE_BURST),
    ("working", WORKING),
];

/// A binding's condition: every predicate of `all` holds and none of `none` does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct When {
    pub all: u8,
    pub none: u8,
}

impl When {
    /// `when = "editor_empty"` or `{ "editor_empty", "!completion_open" }`: all must hold, `!`
    /// negates, there is no "or" (bind twice instead).
    pub fn parse<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        let mut w = Self::default();
        for name in names {
            let (neg, bare) = name.strip_prefix('!').map_or((false, name), |b| (true, b));
            let Some(&(_, bit)) = PREDICATES.iter().find(|(n, _)| *n == bare) else {
                let known: Vec<&str> = PREDICATES.iter().map(|(n, _)| *n).collect();
                return Err(format!("unknown predicate \"{bare}\" in `when` — known: {}", known.join(", ")));
            };
            if neg {
                w.none |= bit;
            } else {
                w.all |= bit;
            }
        }
        Ok(w)
    }

    pub fn holds(self, state: u8) -> bool {
        state & self.all == self.all && state & self.none == 0
    }

    /// no condition: the binding always takes the key (and hides those below it)
    pub fn always(self) -> bool {
        self.all == 0 && self.none == 0
    }
}

/// One binding of a key in a layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// a core action ("transcript"), a named Lua action, or a Lua function id ("fn:3")
    pub action: String,
    /// an explicit unbinding that masks every entry below it
    pub unbound: bool,
    pub when: When,
    /// a Lua action or function: it can decline (return `false`), so the key goes on to the
    /// binding below it. Core actions and unregistered names take the key
    pub declines: bool,
    /// source rank: runtime/plugin 1 < user 2 < project 3
    pub rank: u8,
    /// order of binding across all keys (newest is highest): `keys_for` lists higher rank, then newest first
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
        for (key, stack) in &self.binds {
            if stack.last().is_some_and(|entry| entry.unbound) {
                continue;
            }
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

    /// `key`'s stack in `layer`, bottom first (empty when no entries are registered).
    pub fn stack(&self, layer: Layer, key: &str) -> &[Entry] {
        self.layers[layer.index()].binds.get(key).map_or(&[], Vec::as_slice)
    }

    /// `key` isn't bound itself but starts a longer binding (which-key waits for the next key).
    pub fn is_prefix(&self, layer: Layer, key: &str) -> bool {
        let l = &self.layers[layer.index()];
        !l.binds.contains_key(key) && l.prefixes.contains(key)
    }

    /// The actions to try for `key` in this state, top first and stopping at an unbinding.
    pub fn candidates(&self, layer: Layer, key: &str, state: u8) -> impl Iterator<Item = &str> {
        self.stack(layer, key)
            .iter()
            .rev()
            .take_while(|e| !e.unbound)
            .filter(move |e| e.when.holds(state))
            .map(|e| e.action.as_str())
    }

    /// Every bound key of `layer` with its topmost action, sorted by key.
    pub fn bindings(&self, layer: Layer) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self.layers[layer.index()]
            .binds
            .iter()
            .filter_map(|(k, st)| st.last().filter(|e| !e.unbound).map(|e| (k.clone(), e.action.clone())))
            .collect();
        out.sort();
        out
    }

    /// The keys that run `action` in `layer`, higher source rank first then newest binding first.
    /// A binding counts unless an unconditional binding that can't decline sits above it in its stack.
    pub fn keys_for(&self, action: &str, layer: Layer) -> Vec<&str> {
        let mut found: Vec<((u8, u64), &str)> = vec![];
        for (key, stack) in &self.layers[layer.index()].binds {
            for e in stack.iter().rev() {
                if e.unbound {
                    break;
                }
                if e.action == action {
                    found.push(((e.rank, e.seq), key));
                    break;
                }
                if e.when.always() && !e.declines {
                    break;
                }
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        found.into_iter().map(|(_, k)| k).collect()
    }
}

/// Whether a normalized key string (`"ctrl+c"`) is reserved by the core and cannot be bound.
pub fn is_reserved(normalized_key: &str) -> bool {
    normalized_key == "ctrl+c"
}

/// A canonical key (`ctrl+t`, `alt+left`, `esc`) as a hint shows it — `Ctrl+T`, `Alt+←`, `Esc`:
/// modifiers and named keys capitalised, a single letter upper-cased, arrows as glyphs. The same
/// rules as the `/keys` list (`commands/keys.lua` `M.pretty`), so every label built from
/// `keys_for` reads alike.
pub fn key_label(key: &str) -> String {
    let parts: Vec<&str> = key.split('+').collect();
    let last = parts.len().saturating_sub(1);
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| match *p {
            "ctrl" => "Ctrl".to_string(),
            "alt" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            "super" => "Super".to_string(),
            "esc" => "Esc".to_string(),
            "enter" => "Enter".to_string(),
            "tab" => "Tab".to_string(),
            "space" => "Space".to_string(),
            "backspace" => "Backspace".to_string(),
            "pageup" => "PageUp".to_string(),
            "pagedown" => "PageDown".to_string(),
            "home" => "Home".to_string(),
            "end" => "End".to_string(),
            "left" => "←".to_string(),
            "right" => "→".to_string(),
            "up" => "↑".to_string(),
            "down" => "↓".to_string(),
            p if i == last && p.chars().count() == 1 => p.to_uppercase(),
            p => p.to_string(),
        })
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(action: &str, seq: u64) -> Entry {
        Entry { action: action.into(), unbound: false, when: When::default(), declines: false, rank: 1, seq }
    }

    fn w(action: &str, seq: u64, when: &[&str]) -> Entry {
        Entry {
            action: action.into(),
            unbound: false,
            when: When::parse(when.iter().copied()).unwrap(),
            declines: false,
            rank: 1,
            seq,
        }
    }

    #[test]
    fn a_key_in_two_layers_is_two_bindings() {
        let mut km = Keymap::default();
        km.set(Layer::Editor, "q".into(), vec![e("quit", 1)]);
        km.set(Layer::Transcript, "q".into(), vec![e("view.close", 2)]);
        assert_eq!(km.candidates(Layer::Editor, "q", 0).collect::<Vec<_>>(), ["quit"]);
        assert_eq!(km.candidates(Layer::Transcript, "q", 0).collect::<Vec<_>>(), ["view.close"]);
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

    #[test]
    fn an_unbound_entry_stops_candidates_keys_for_and_bindings() {
        let mut km = Keymap::default();
        let mask = Entry { unbound: true, ..e("", 2) };
        km.set(Layer::Editor, "ctrl+t".into(), vec![e("transcript", 1), mask.clone()]);
        assert!(km.candidates(Layer::Editor, "ctrl+t", 0).next().is_none());
        assert!(km.keys_for("transcript", Layer::Editor).is_empty());
        assert!(km.bindings(Layer::Editor).is_empty());

        let above = Entry { declines: true, ..e("optional", 3) };
        km.set(Layer::Editor, "ctrl+t".into(), vec![e("transcript", 1), mask, above]);
        assert_eq!(km.candidates(Layer::Editor, "ctrl+t", 0).collect::<Vec<_>>(), ["optional"]);
        assert!(km.keys_for("transcript", Layer::Editor).is_empty());
        assert_eq!(km.keys_for("optional", Layer::Editor), ["ctrl+t"]);
        assert_eq!(km.bindings(Layer::Editor), [("ctrl+t".into(), "optional".into())]);
    }

    #[test]
    fn a_masked_sequence_is_no_prefix() {
        let mut km = Keymap::default();
        let mask = Entry { unbound: true, ..e("", 2) };
        km.set(Layer::Editor, "ctrl+x g".into(), vec![e("git", 1), mask]);
        assert!(!km.is_prefix(Layer::Editor, "ctrl+x"));
        km.set(Layer::Editor, "ctrl+x h".into(), vec![e("help", 3)]);
        assert!(km.is_prefix(Layer::Editor, "ctrl+x"));
        km.set(Layer::Editor, "ctrl+x h".into(), vec![]);
        assert!(!km.is_prefix(Layer::Editor, "ctrl+x"));
        km.set(Layer::Editor, "ctrl+x g".into(), vec![e("git", 1)]);
        assert!(km.is_prefix(Layer::Editor, "ctrl+x"));
    }

    #[test]
    fn a_failing_condition_falls_through_to_the_binding_below() {
        let mut km = Keymap::default();
        let stack = vec![e("user", 1), w("keymap-help", 2, &["editor_empty", "!completion_open"])];
        km.set(Layer::Editor, "?".into(), stack);
        let try_ = |state| km.candidates(Layer::Editor, "?", state).collect::<Vec<_>>();
        assert_eq!(try_(EDITOR_EMPTY), ["keymap-help", "user"]);
        assert_eq!(try_(EDITOR_EMPTY | COMPLETION_OPEN), ["user"], "a negated predicate");
        assert_eq!(try_(0), ["user"], "a missing predicate");
    }

    #[test]
    fn key_labels_read_like_the_keys_list() {
        assert_eq!(key_label("ctrl+t"), "Ctrl+T");
        assert_eq!(key_label("alt+left"), "Alt+←");
        assert_eq!(key_label("esc"), "Esc");
        assert_eq!(key_label("q"), "Q");
    }

    #[test]
    fn keys_for_skips_shadowed_bindings_and_lists_the_newest_first() {
        let mut km = Keymap::default();
        km.set(Layer::Editor, "ctrl+b".into(), vec![e("background", 1)]);
        km.set(Layer::Editor, "ctrl+j".into(), vec![e("background", 5)]);
        // under a conditional binding it still fires when the condition fails
        km.set(Layer::Editor, "left".into(), vec![e("background", 3), w("agents", 4, &["editor_empty"])]);
        // under an unconditional one it never fires
        km.set(Layer::Editor, "ctrl+k".into(), vec![e("background", 2), e("kill", 6)]);
        assert_eq!(km.keys_for("background", Layer::Editor), ["ctrl+j", "left", "ctrl+b"]);
        assert!(km.keys_for("background", Layer::Transcript).is_empty());

        let mut km2 = Keymap::default();
        km2.set(Layer::Editor, "f8".into(), vec![Entry { rank: 2, ..e("background", 1) }]);
        km2.set(Layer::Editor, "ctrl+b".into(), vec![e("background", 10)]);
        assert_eq!(km2.keys_for("background", Layer::Editor), ["f8", "ctrl+b"]);
    }

    #[test]
    fn a_declinable_lua_action_above_does_not_shadow_the_binding_below() {
        let mut km = Keymap::default();
        let lua = Entry { declines: true, ..e("agents.back", 2) };
        km.set(Layer::Transcript, "esc".into(), vec![e("view.back", 1), lua]);
        assert_eq!(km.keys_for("view.back", Layer::Transcript), ["esc"]);
        // a core action above still hides it
        km.set(Layer::Transcript, "esc".into(), vec![e("view.back", 1), e("view.close", 3)]);
        assert!(km.keys_for("view.back", Layer::Transcript).is_empty());
    }

    #[test]
    fn when_and_modes_reject_unknown_names() {
        assert_eq!(When::parse(["working", "!paste_burst"]), Ok(When { all: WORKING, none: PASTE_BURST }));
        assert!(When::parse(["typing"]).unwrap_err().contains("editor_empty"), "the error lists the known ones");
        assert!(Layer::parse("n").unwrap_err().contains("\"editor\""), "names what to write instead");
        assert!(Layer::parse("select").is_err(), "modal layers are reserved");
    }
}
