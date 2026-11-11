//! Markdown symbols: the Unicode defaults, the Nerd Font and ASCII replacements, and the
//! lookup [`Renderer::glyph`] that picks one by key.
//!
//! ASCII-safe Markdown symbols for `icons = "ascii"` (SPEC §6.5.3, §8.1): a terminal that draws
//! emoji / ambiguous symbols one cell wide (`emoji_wide = false`, e.g. Terminal.app) selects the
//! ASCII icon set, and Markdown follows it with these in place of the Unicode defaults.
//! `mare.o.markdown.glyphs` overrides still win.

use super::*;

/// Default symbols (plain Unicode any font has); `mare.o.markdown.glyphs` overrides by key.
const GLYPHS: &[(&str, &str)] = &[
    ("bullet1", "•"),
    ("bullet2", "◦"),
    ("bullet3", "▪"),
    ("rule", "─"),
    ("quote", "▎"),
    ("code_top", "▄"),
    ("code_bottom", "▀"),
    ("streaming", "⋯"),
    ("task_done", "[✓]"),
    ("task_todo", "[ ]"),
    ("table_rule", "━"),
    ("note", "ⓘ"),
    ("tip", "✓"),
    ("important", "!"),
    ("warning", "⚠"),
    ("caution", "✕"),
];

/// Nerd Font replacements when `mare.o.icons = "nerd"` (render-markdown's callout icons).
const NERD: &[(&str, &str)] = &[
    ("note", "\u{f05a}"),
    ("tip", "\u{f0335}"),
    ("important", "\u{f017e}"),
    ("warning", "\u{f002a}"),
    ("caution", "\u{f0ce6}"),
];

/// Replacements for the default glyphs, by key.
pub const ASCII_GLYPHS: &[(&str, &str)] = &[
    ("bullet1", "*"),
    ("bullet2", "-"),
    ("bullet3", "+"),
    ("rule", "-"),
    ("quote", "|"),
    ("code_top", "_"),
    ("code_bottom", "-"),
    ("streaming", "..."),
    ("task_done", "[x]"),
    ("task_todo", "[ ]"),
    ("table_rule", "-"),
    ("note", "i"),
    ("tip", "*"),
    ("important", "!"),
    ("warning", "!"),
    ("caution", "x"),
];

impl Renderer<'_> {
    pub(super) fn glyph(&self, key: &str) -> String {
        if let Some(g) = self.theme.md.glyphs.get(key) {
            return g.clone();
        }
        if self.theme.icons == "nerd"
            && let Some((_, g)) = NERD.iter().find(|(k, _)| *k == key)
        {
            return g.to_string();
        }
        // emoji-ambiguous terminals (`emoji_wide = false`) select icons = "ascii" (SPEC §8.1)
        if self.theme.icons == "ascii"
            && let Some((_, g)) = ASCII_GLYPHS.iter().find(|(k, _)| *k == key)
        {
            return g.to_string();
        }
        GLYPHS.iter().find(|(k, _)| *k == key).map(|(_, g)| g.to_string()).unwrap_or_default()
    }
}
