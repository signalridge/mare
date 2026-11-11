//! ASCII-safe Markdown symbols for `icons = "ascii"` (SPEC §6.5.3, §8.1): a terminal that draws
//! emoji / ambiguous symbols one cell wide (`emoji_wide = false`, e.g. Terminal.app) selects the
//! ASCII icon set, and Markdown follows it with these in place of the Unicode defaults.
//! `mare.o.markdown.glyphs` overrides still win.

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
