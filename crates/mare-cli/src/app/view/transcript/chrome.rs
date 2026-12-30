//! The transcript overlay's chrome: the header help built from the transcript layer's bindings,
//! a plugin view's header/footer and composer rows, and the body's page height.

use crate::app::*;

impl App {
    fn view_key_reachable(&self, key: &str) -> bool {
        if !self.transcript.has_editable_composer() {
            return true;
        }
        if key == "enter" || mare_shared::bindings::is_printable_key_name(key) {
            return false;
        }
        if self.key_selects_action(&["editor"], key, "paste-image") {
            return false;
        }
        if !matches!(key, "up" | "down" | "home" | "end" | "alt+left" | "alt+right") {
            let text_chain = ["text"];
            let state = self.key_state();
            let (raw, _) = self.keymap.chain_resolve(&text_chain, key, state, false);
            for (_, action) in raw {
                if mare_tui::editor::TextOp::parse(action).is_some() {
                    return false;
                }
            }
        }
        true
    }

    /// A plugin view's header help from its own keys (`ui.transcript(t, node, { keys })`): the
    /// keys bound to each entry's actions in the transcript layer now, then the scrolling and
    /// search keys every view has. None without keys (the default text).
    fn view_keys_help(&self) -> Option<String> {
        if self.transcript.keys.is_empty() {
            return None;
        }
        let chain = self.transcript_chain();
        let mut parts = vec![];
        for k in &self.transcript.keys {
            let mut keys: Vec<String> = vec![];
            for a in &k.actions {
                if let Some(bound) = self.keymap.hint(a, &chain).into_iter().find(|key| self.view_key_reachable(key)) {
                    let label = mare_shared::bindings::key_label(bound);
                    if !keys.contains(&label) {
                        keys.push(label);
                    }
                }
            }
            if !keys.is_empty() {
                parts.push(format!("{} {}", keys.join("/"), k.label));
            }
        }
        let scroll = self.view_scroll_help();
        if !scroll.is_empty() {
            parts.push(scroll);
        }
        Some(parts.join(" · "))
    }

    /// The label of the key bound to `action` in the transcript layer: the `preferred` key when
    /// it is still bound to it (the header's usual wording), else the first key bound now.
    fn view_key_label(&self, action: &str, preferred: &str) -> Option<String> {
        let chain = self.transcript_chain();
        let keys = self.keymap.hint(action, &chain);
        let key = if keys.contains(&preferred) && self.view_key_reachable(preferred) {
            preferred
        } else {
            keys.into_iter().find(|k| self.view_key_reachable(k))?
        };
        Some(match key {
            "up" => "↑".into(),
            "down" => "↓".into(),
            "pageup" => "PgUp".into(),
            "pagedown" => "PgDn".into(),
            // sentence hint: bare letters stay as typed (shift+g reads "G")
            k => match k.strip_prefix("shift+") {
                Some(c) if c.chars().count() == 1 => c.to_uppercase(),
                _ if k.chars().count() == 1 => k.to_string(),
                _ => mare_shared::bindings::key_label(k),
            },
        })
    }

    /// The scrolling and search keys every view has, from the transcript layer's bindings.
    fn view_scroll_help(&self) -> String {
        let pair = |a: (&str, &str), b: (&str, &str)| {
            Some(format!("{}/{}", self.view_key_label(a.0, a.1)?, self.view_key_label(b.0, b.1)?))
        };
        let mut parts: Vec<String> = vec![];
        parts.extend(pair(("view.up", "up"), ("view.down", "down")));
        parts.extend(pair(("view.page_up", "pageup"), ("view.page_down", "pagedown")));
        parts.extend(pair(("view.top", "g"), ("view.bottom", "shift+g")));
        let mut groups = vec![parts.join(" ")];
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        for (action, key, word) in [("view.search", "/", tx.tr("search")), ("view.copy", "y", tx.tr("copy"))] {
            if action == "view.copy" && self.transcript.src.is_some() {
                continue;
            }
            groups.extend(self.view_key_label(action, key).map(|k| format!("{k} {word}")));
        }
        groups.retain(|g| !g.is_empty());
        groups.join(", ")
    }

    /// The built-in transcript views' header help (Ctrl+T and any overlay without its own keys).
    fn view_default_help(&self) -> String {
        let scroll = self.view_scroll_help();
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        match self.view_key_label("view.back", "esc") {
            Some(k) => tx.trf("{scroll}, {key} to close", &[("scroll", &scroll), ("key", &k)]),
            None => scroll,
        }
    }

    pub(super) fn transcript_chrome_lines(
        &mut self,
        w: usize,
        theme: &Theme,
        frame: usize,
    ) -> (Vec<Line>, Vec<Line>, Option<(usize, usize)>) {
        if !self.transcript.has_structured_chrome() {
            let hdr = match &self.transcript.src {
                Some(s) => {
                    let title = s.title.clone();
                    let help = self.view_keys_help().unwrap_or_else(|| self.view_default_help());
                    Line::styled(format!(" {title} — {help}"), theme.fg("dim"))
                }
                None => {
                    let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
                    Line::styled(
                        tx.trf(" Transcript (expanded) — {help}", &[("help", &self.view_default_help())]),
                        theme.fg("dim"),
                    )
                }
            };
            return (vec![hdr], vec![], None);
        }
        let Some(src) = &self.transcript.src else {
            return (vec![], vec![], None);
        };
        let view_id = src.id.clone();
        let header_node = src.header.clone();
        let footer_node = src.footer.clone();
        let composer_spec = src.composer.clone();
        let title = src.title.clone();
        let help = self.view_keys_help().unwrap_or_else(|| self.view_default_help());

        let mut header_lines = if let Some(hdr) = header_node {
            let _measure = mare_tui::image::measure_only();
            let mut lines = render_node(&hdr, w, theme, frame)
                .into_iter()
                .map(|l| l.prefixed(vec![Span::raw(" ")]))
                .collect::<Vec<_>>();
            if !help.is_empty() {
                lines.push(Line::styled(format!("  {help}"), theme.fg("dim")));
            }
            lines
        } else {
            vec![Line::styled(format!(" {title} — {help}"), theme.fg("dim"))]
        };
        let max_hdr = (self.height / 3).max(1);
        header_lines.truncate(max_hdr);

        let mut bottom_lines = Vec::new();
        if let Some(ftr) = footer_node {
            let _measure = mare_tui::image::measure_only();
            let mut ftr_lines: Vec<Line> =
                render_node(&ftr, w, theme, frame).into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])).collect();
            ftr_lines.truncate(4);
            bottom_lines.extend(ftr_lines);
        }
        let mut composer_cursor = None;
        if let Some(comp) = composer_spec {
            if let Some(reason) = comp.readonly_reason {
                let ed = Editor::new();
                let opts = EditorRenderOpts {
                    prompt: "".into(),
                    placeholder: reason,
                    hint: None,
                    max_height: 1,
                    border_color: Some("MareDim".into()),
                    prompt_style: Some("MareDim".into()),
                    placeholder_style: Some("MareDim".into()),
                    ..Default::default()
                };
                let r = ed.render(w, theme, &opts);
                bottom_lines.extend(r.lines.into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            } else {
                let content_max = (self.height / 4).clamp(1, 5);
                let opts = EditorRenderOpts {
                    prompt: comp.prompt.unwrap_or_else(|| "› ".into()),
                    placeholder: comp.placeholder,
                    hint: None,
                    max_height: content_max,
                    border_color: Some("MareAccent".into()),
                    ..Default::default()
                };
                let draft = self.transcript.ensure_draft_mut(&view_id);
                let r = draft.editor.render(w, theme, &opts);
                let comp_start = bottom_lines.len();
                composer_cursor = Some((comp_start + r.cursor.0 as usize, 1 + r.cursor.1 as usize));
                bottom_lines.extend(r.lines.into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            }
        }
        (header_lines, bottom_lines, composer_cursor)
    }

    pub(super) fn transcript_body_page_height(&mut self) -> usize {
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let frame = self.anim_frame();
        let (hdr, btm, _) = self.transcript_chrome_lines(w, &theme, frame);
        let search_rows = usize::from(self.transcript.search.is_some());
        self.height.saturating_sub(hdr.len() + btm.len() + search_rows).max(1)
    }
}
