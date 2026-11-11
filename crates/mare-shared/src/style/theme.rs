//! The theme: semantic color slots, named styles with their defaults, Markdown options.

use super::*;

/// Semantic color slots. Plugins refer to colors by these names.
#[derive(Clone, Debug)]
pub struct Theme {
    /// Named styles (Neovim highlight-group style): `MareAccent`, `MareToolName`, ...
    pub styles: HashMap<String, Style>,
    /// border charset for panels and popups: rounded | single | double | thick | hidden
    pub border: String,
    /// icon set: nerd | unicode | ascii
    pub icons: String,
    /// Markdown rendering options (SPEC §6.5.3): glyph overrides, line numbers, OSC 8 links
    pub md: MdConfig,
}

/// Markdown options from `mare.o.markdown` plus what the terminal supports (OSC 8).
#[derive(Clone, Debug, Default)]
pub struct MdConfig {
    /// `mare.o.markdown.glyphs` overrides by name (`bullets`, `rule`, `code_top`, …)
    pub glyphs: HashMap<String, String>,
    /// `mare.o.markdown.code_line_numbers` (default off)
    pub code_line_numbers: bool,
    /// links show only their text (the URL goes into OSC 8) when the terminal supports it
    pub osc8: bool,
}

/// Short slot names used by the core renderers → named styles.
const ALIASES: &[(&str, &str)] = &[
    ("text", "MareText"),
    ("accent", "MareAccent"),
    ("muted", "MareMuted"),
    ("dim", "MareDim"),
    ("subtle", "MareSubtle"),
    ("border", "MareBorder"),
    ("error", "MareError"),
    ("warning", "MareWarning"),
    ("success", "MareSuccess"),
    ("info", "MareInfo"),
    ("user_bg", "MareUserMessage"),
    ("code_bg", "MareCodeBlock"),
    ("inline_code", "MareInlineCode"),
    ("link", "MareLink"),
    ("heading", "MareHeading"),
    ("quote", "MareQuote"),
    ("diff_add_bg", "MareDiffAdd"),
    ("diff_del_bg", "MareDiffDelete"),
    ("diff_add_fg", "MareDiffAddText"),
    ("diff_del_fg", "MareDiffDeleteText"),
    ("diff_add_word", "MareDiffAddWord"),
    ("diff_del_word", "MareDiffDeleteWord"),
    ("selection_bg", "MareSelection"),
];

impl Default for Theme {
    fn default() -> Self {
        let rgb = |r, g, b| Color::Rgb(r, g, b);
        let fg = |c| Style::new().fg(c);
        let mut styles = HashMap::new();
        let mut set = |k: &str, st: Style| {
            styles.insert(k.to_string(), st);
        };
        // Restrained palette: default fg + grays + one accent.
        set("MareText", Style::new());
        set("MareAccent", fg(rgb(0xd7, 0x87, 0x5f)));
        set("MareMuted", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareDim", fg(rgb(0x6c, 0x6c, 0x6c)));
        set("MareSubtle", fg(rgb(0x4e, 0x4e, 0x4e)));
        set("MareBorder", fg(rgb(0x5f, 0x5f, 0x5f)));
        set("MareError", fg(rgb(0xe0, 0x6c, 0x75)));
        set("MareWarning", fg(rgb(0xe5, 0xc0, 0x7b)));
        set("MareSuccess", fg(rgb(0x98, 0xc3, 0x79)));
        set("MareInfo", fg(rgb(0x61, 0xaf, 0xef)));
        set("MareUserMessage", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareUserPrompt", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareAssistantMarker", Style::new());
        set("MareThinking", fg(rgb(0x6c, 0x6c, 0x6c)).italic());
        set("MareToolName", Style::new().bold());
        set("MareToolArgs", Style::new());
        set("MareToolOk", fg(rgb(0x98, 0xc3, 0x79)));
        set("MareToolError", fg(rgb(0xe0, 0x6c, 0x75)));
        set("MareToolPending", fg(rgb(0xd7, 0x87, 0x5f)));
        set("MareToolResult", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareToolGutter", fg(rgb(0x6c, 0x6c, 0x6c)));
        set("MareCodeBlock", Style::new().bg(rgb(0x26, 0x26, 0x26)));
        set("MareInlineCode", fg(rgb(0xc6, 0xa0, 0xf6)));
        set("MareLink", fg(rgb(0x61, 0xaf, 0xef)));
        set("MareHeading", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareQuote", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareDiffAdd", Style::new().bg(rgb(0x1f, 0x3a, 0x26)));
        set("MareDiffDelete", Style::new().bg(rgb(0x45, 0x21, 0x25)));
        set("MareDiffAddText", fg(rgb(0x98, 0xc3, 0x79)));
        set("MareDiffDeleteText", fg(rgb(0xe0, 0x6c, 0x75)));
        set("MareDiffAddWord", Style::new().bg(rgb(0x2e, 0x5c, 0x3a)));
        set("MareDiffDeleteWord", Style::new().bg(rgb(0x6e, 0x30, 0x36)));
        set("MareSelection", Style::new().bg(rgb(0x3a, 0x3a, 0x3a)));
        set("MareSpinner", fg(rgb(0xd7, 0x87, 0x5f)));
        set("MareStatus", fg(rgb(0x8a, 0x8a, 0x8a)));
        set("MareStatusDim", fg(rgb(0x6c, 0x6c, 0x6c)));
        set("MarePopupTitle", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MarePopupSelected", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareHint", fg(rgb(0x6c, 0x6c, 0x6c)));
        // interface shell (SPEC §6.3.1, after lazygit / Yazi)
        set("MareBorderActive", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareBorderSearch", fg(rgb(0x56, 0xb6, 0xc2)).bold());
        set("MareTitle", fg(rgb(0xd7, 0x87, 0x5f)).bold());
        set("MareSelectionInactive", Style::new().bold());
        set("MareKeyHint", fg(rgb(0xd7, 0x87, 0x5f)));
        // permission preset capsules (SPEC §5.9): READ / AUTO / FULL / CUSTOM
        set("MareModeReadOnly", fg(rgb(0x1c, 0x1c, 0x1c)).bg(rgb(0x98, 0xc3, 0x79)).bold());
        set("MareModeAuto", fg(rgb(0x1c, 0x1c, 0x1c)).bg(rgb(0x61, 0xaf, 0xef)).bold());
        set("MareModeFull", fg(rgb(0xff, 0xff, 0xff)).bg(rgb(0xd7, 0x3a, 0x49)).bold());
        set("MareModeCustom", fg(rgb(0x1c, 0x1c, 0x1c)).bg(rgb(0xe5, 0xc0, 0x7b)).bold());
        set("MareNotifyInfo", fg(rgb(0x98, 0xc3, 0x79)).bold());
        set("MareNotifyWarn", fg(rgb(0xe5, 0xc0, 0x7b)).bold());
        set("MareNotifyError", fg(rgb(0xe0, 0x6c, 0x75)).bold());
        set("MareScrollbar", fg(rgb(0x8a, 0x8a, 0x8a)));
        // Markdown elements (SPEC §6.5.3); theme-default maps them onto the palette
        let accent = rgb(0xd7, 0x87, 0x5f);
        let accent2 = rgb(0xc6, 0xa0, 0xf6);
        let (muted, dim, border) = (rgb(0x8a, 0x8a, 0x8a), rgb(0x6c, 0x6c, 0x6c), rgb(0x5f, 0x5f, 0x5f));
        let code_bg = rgb(0x26, 0x26, 0x26);
        let (green, yellow, red, blue) =
            (rgb(0x98, 0xc3, 0x79), rgb(0xe5, 0xc0, 0x7b), rgb(0xe0, 0x6c, 0x75), rgb(0x61, 0xaf, 0xef));
        set("md.h1", fg(accent).bold()); // no underline: it read as a link (SPEC §6.5.3)
        set("md.h2", fg(accent).bold());
        set("md.h3", Style::new().bold());
        for h in ["md.h4", "md.h5", "md.h6"] {
            set(h, fg(muted).bold());
        }
        set("md.code", fg(accent2).bg(code_bg));
        set("md.code_block", Style::new().bg(code_bg));
        set("md.code_edge", fg(code_bg));
        set("md.code_lang", fg(dim));
        set("md.code_line_nr", fg(dim));
        set("md.bullet", fg(accent));
        set("md.number", fg(accent));
        set("md.task_done", fg(green));
        set("md.task_todo", fg(dim));
        set("md.quote", fg(muted));
        set("md.quote_bar", fg(border));
        set("md.alert_note", fg(blue));
        set("md.alert_tip", fg(green));
        set("md.alert_important", fg(accent));
        set("md.alert_warning", fg(yellow));
        set("md.alert_caution", fg(red));
        set("md.table_header", Style::new().bold());
        set("md.table_rule", fg(border));
        set("md.rule", fg(border));
        set("md.link", fg(blue).underline());
        set("md.link_url", fg(dim));
        set("md.path", fg(accent2).bg(code_bg));
        set("md.footnote", fg(dim));
        set("md.html", fg(dim));
        set("md.strike", fg(dim));
        set("md.image", fg(dim));
        Self { styles, border: "rounded".into(), icons: "unicode".into(), md: MdConfig::default() }
    }
}

impl Theme {
    fn canonical<'a>(&self, name: &'a str) -> &'a str {
        ALIASES.iter().find(|(a, _)| *a == name).map(|(_, m)| *m).unwrap_or(name)
    }
    /// Full named style (`MareXxx` or a short alias); unknown names parse as a color.
    pub fn style(&self, name: &str) -> Style {
        if let Some(st) = self.styles.get(self.canonical(name)) {
            return *st;
        }
        Color::parse(name).map(|c| Style::new().fg(c)).unwrap_or_default()
    }
    /// The color of a named style (its fg, or its bg for background-only styles).
    pub fn get(&self, name: &str) -> Color {
        let st = self.style(name);
        st.fg.or(st.bg).unwrap_or(Color::Reset)
    }
    /// Style for text in this named style.
    pub fn fg(&self, name: &str) -> Style {
        self.style(name)
    }
    /// Set the foreground color of a named style (theme helper).
    pub fn set(&mut self, name: &str, c: Color) {
        let key = self.canonical(name).to_string();
        let e = self.styles.entry(key).or_default();
        if e.fg.is_none() && e.bg.is_some() {
            e.bg = Some(c);
        } else {
            e.fg = Some(c);
        }
    }
    pub fn set_style(&mut self, name: &str, st: Style) {
        let key = self.canonical(name).to_string();
        self.styles.insert(key, st);
    }
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.styles.keys().cloned().collect();
        v.sort();
        v
    }
}
