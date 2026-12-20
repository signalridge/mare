//! The Ctrl+T transcript overlay.

use crate::app::*;

#[cfg(test)]
static PLUGIN_CHILD_RENDERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn count_plugin_child_renders(n: usize) {
    PLUGIN_CHILD_RENDERS.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(not(test))]
fn count_plugin_child_renders(_n: usize) {}

pub(in crate::app) struct TranscriptCache {
    width: usize,
    viewport_rows: usize,
    theme_gen: u64,
    theme: Theme,
    /// blocks rendered into `prefix`
    blocks: usize,
    prefix: std::sync::Arc<Vec<Line>>,
    ranges: std::sync::Arc<Vec<(usize, usize, usize)>>,
}

struct CachedPluginChild {
    node: Node,
    animated: bool,
    lines: Vec<Line>,
}

pub(in crate::app) struct PluginTranscriptCache {
    id: String,
    title: String,
    help: String,
    structured: bool,
    width: usize,
    viewport_rows: usize,
    theme_gen: u64,
    theme: Theme,
    children: Vec<CachedPluginChild>,
    flat_lines: std::sync::Arc<Vec<Line>>,
}

/// A stable prefix shared with the cache plus the freshly rendered live suffix.
struct TranscriptLines {
    prefix: std::sync::Arc<Vec<Line>>,
    suffix: Vec<Line>,
    ranges: Vec<(usize, usize, usize)>,
    cached_ranges: Option<std::sync::Arc<Vec<(usize, usize, usize)>>>,
}

impl TranscriptLines {
    fn len(&self) -> usize {
        self.prefix.len() + self.suffix.len()
    }

    fn iter(&self) -> impl Iterator<Item = &Line> {
        self.prefix.iter().chain(self.suffix.iter())
    }

    fn find(&self, query: &str) -> Vec<usize> {
        let mut matches = mare_tui::search::find(&self.prefix, query);
        matches.extend(mare_tui::search::find(&self.suffix, query).into_iter().map(|i| self.prefix.len() + i));
        matches
    }

    fn first_intersecting(&self, top: usize) -> Vec<(usize, usize, usize)> {
        let mut out = Vec::new();
        if let Some(cr) = &self.cached_ranges {
            let start = cr.partition_point(|&(_, s, c)| s + c <= top);
            out.extend_from_slice(&cr[start..]);
        }
        let start = self.ranges.partition_point(|&(_, s, c)| s + c <= top);
        out.extend_from_slice(&self.ranges[start..]);
        out
    }
}

/// The transcript layer's core actions (default keys in preset/keymap.lua).
const VIEW_ACTIONS: [&str; 12] = [
    "view.close",
    "view.back",
    "view.up",
    "view.down",
    "view.page_up",
    "view.page_down",
    "view.top",
    "view.bottom",
    "view.search",
    "view.copy",
    "view.next_match",
    "view.prev_match",
];

#[derive(Default)]
pub(in crate::app) struct TranscriptSearch {
    query: String,
    typing: bool,
    matches: Vec<usize>,
    /// index into `matches` of the match `n`/`N`/Enter last landed on
    active: Option<usize>,
    dirty: bool,
    width: usize,
    theme_gen: u64,
    lines_len: usize,
}

#[derive(Default)]
struct TranscriptDraft {
    editor: Editor,
    draft_generation: u64,
}

struct PluginTranscriptSrc {
    id: String,
    title: String,
    header: Option<Node>,
    footer: Option<Node>,
    node: Node,
    composer: Option<mare_shared::ui::TranscriptComposerSpec>,
}

/// The Ctrl+T transcript overlay's state (written only here).
#[derive(Default)]
pub(in crate::app) struct TranscriptView {
    /// open: its top line index
    pub(in crate::app) top: Option<usize>,
    /// the last drawn rows (diffed against the next frame) and their width
    pub(in crate::app) frame: Vec<String>,
    frame_width: usize,
    /// the last emitted terminal cursor coordinates `(row, col)` while the overlay is open
    cursor: Option<(u16, u16)>,
    /// plugin-supplied content (mare.ui.transcript) shown instead of the blocks
    src: Option<PluginTranscriptSrc>,
    /// subagent id associated with the active plugin view (if any)
    pub(in crate::app) subagent_id: Option<String>,
    /// stable per-view token for `PasteTarget::TranscriptComposer`
    view_tokens: std::collections::HashMap<String, u64>,
    next_view_token: u64,
    /// preserved composer drafts per view_id across switches and re-opens
    view_drafts: std::collections::HashMap<String, TranscriptDraft>,
    /// preserved scroll position `(top, following_tail)` per view_id
    view_tops: std::collections::HashMap<String, (usize, bool)>,
    /// the plugin view's own header keys (`ui.transcript(t, node, { keys })`)
    keys: Vec<mare_shared::ui::ViewKey>,
    /// rendered prefix (committed blocks, which can't change) cached while the overlay is open;
    /// only the live suffix is re-rendered per frame
    cache: Option<TranscriptCache>,
    /// rendered child nodes for `src` (`Node::Lines`), cached per child so unchanged entries
    /// are not re-rendered across streaming deltas or scrolling
    plugin_cache: Option<PluginTranscriptCache>,
    /// search: query, whether it's being typed, matching line indexes
    search: Option<TranscriptSearch>,
    /// whether the visible block viewport in regular transcript currently intersects an animated block
    visible_anim: Option<(bool, usize, usize)>,
}

impl TranscriptView {
    pub(in crate::app) fn invalidate_cache(&mut self) {
        self.cache = None;
        self.plugin_cache = None;
        self.visible_anim = None;
        self.invalidate_search();
    }

    pub(in crate::app) fn invalidate_search(&mut self) {
        if let Some(se) = self.search.as_mut() {
            se.dirty = true;
        }
    }

    pub(in crate::app) fn invalidate_anim(&mut self) {
        self.visible_anim = None;
    }
    pub(in crate::app) fn is_open(&self) -> bool {
        self.top.is_some()
    }

    pub(in crate::app) fn is_typing_search(&self) -> bool {
        self.search.as_ref().is_some_and(|s| s.typing)
    }

    pub(in crate::app) fn is_plugin_view(&self) -> bool {
        self.src.is_some()
    }

    pub(in crate::app) fn clear_plugin_view(&mut self) {
        self.src = None;
        self.subagent_id = None;
        self.keys.clear();
        self.cache = None;
        self.search = None;
        self.visible_anim = None;
    }

    pub(in crate::app) fn cancel_typing_search(&mut self) -> bool {
        if self.search.as_ref().is_some_and(|search| search.typing) {
            self.search = None;
            true
        } else {
            false
        }
    }

    pub(in crate::app) fn has_editable_composer(&self) -> bool {
        self.src.as_ref().and_then(|s| s.composer.as_ref()).is_some_and(|c| c.readonly_reason.is_none())
    }

    pub(in crate::app) fn active_view_id(&self) -> Option<&str> {
        self.src.as_ref().map(|s| s.id.as_str())
    }

    pub(in crate::app) fn active_composer_target(&self) -> Option<(u64, u64)> {
        if !self.has_editable_composer() {
            return None;
        }
        let id = self.active_view_id()?;
        let token = *self.view_tokens.get(id)?;
        let draft_gen = self.view_drafts.get(id).map_or(1, |d| d.draft_generation);
        Some((token, draft_gen))
    }

    fn token_for(&mut self, id: &str) -> u64 {
        if let Some(&tok) = self.view_tokens.get(id) {
            return tok;
        }
        self.next_view_token += 1;
        let tok = self.next_view_token;
        self.view_tokens.insert(id.to_string(), tok);
        tok
    }

    fn ensure_draft_mut(&mut self, id: &str) -> &mut TranscriptDraft {
        self.view_drafts
            .entry(id.to_string())
            .or_insert_with(|| TranscriptDraft { editor: Editor::new(), draft_generation: 1 })
    }

    fn clear_draft(&mut self, id: &str, revision: Option<u64>) {
        if let Some(draft) = self.view_drafts.get_mut(id)
            && revision.is_none_or(|rev| rev == draft.editor.text_revision())
        {
            draft.editor.clear();
            draft.draft_generation = draft.draft_generation.wrapping_add(1).max(1);
        }
    }

    /// Closed: everything but the last frame's width cleared. True when the overlay showed the
    /// terminal cursor (to hide again).
    fn reset(&mut self) -> bool {
        self.keys.clear();
        self.frame.clear();
        self.top = None;
        self.cache = None;
        self.search = None;
        self.src = None;
        self.subagent_id = None;
        self.visible_anim = None;
        self.cursor.take().is_some()
    }

    pub(super) fn src_has_animation(&self) -> bool {
        self.src.as_ref().is_some_and(|s| {
            s.node.has_animation()
                || s.header.as_ref().is_some_and(Node::has_animation)
                || s.footer.as_ref().is_some_and(Node::has_animation)
        })
    }

    fn has_structured_chrome(&self) -> bool {
        self.src.as_ref().is_some_and(|s| s.header.is_some() || s.footer.is_some() || s.composer.is_some())
    }
}

impl App {
    pub(super) fn transcript_has_visible_animation(&self) -> bool {
        if self.transcript.src.is_some() {
            return self.transcript.src_has_animation();
        }
        let top = self.transcript.top.unwrap_or(0);
        let rows = self.height.saturating_sub(1 + usize::from(self.transcript.search.is_some())).max(1);
        if let Some((anim, cached_top, cached_rows)) = self.transcript.visible_anim
            && cached_top == top
            && cached_rows == rows
        {
            return anim;
        }
        self.blocks.iter().any(|b| b.has_animation(true, self.show_reasoning))
    }
    // --------------------------------------------------------------
    // Ctrl+T transcript (alternate screen, expanded content)
    // --------------------------------------------------------------
    fn transcript_image_viewport_rows(body_rows: usize) -> usize {
        if body_rows >= 12 { (body_rows * 2 / 3).max(1) } else { body_rows.max(1) }
    }

    fn transcript_lines(&mut self) -> TranscriptLines {
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let frame = self.anim_frame();
        let structured = self.transcript.has_structured_chrome();
        let body_rows = self.transcript_body_page_height();
        let vp_rows = Self::transcript_image_viewport_rows(body_rows);
        let _vp = mare_tui::image::viewport_rows(vp_rows);
        if let Some(s) = &self.transcript.src {
            let _measure = mare_tui::image::measure_only();
            let header_help = String::new();
            let theme_gen = mare_shared::style::theme_gen();

            if let Node::Lines(children) = &s.node {
                let meta_matches = self.transcript.plugin_cache.as_ref().is_some_and(|c| {
                    c.id == s.id
                        && c.title == s.title
                        && c.help == header_help
                        && c.structured == structured
                        && c.width == w
                        && c.viewport_rows == vp_rows
                        && c.theme_gen == theme_gen
                        && c.theme == *theme
                });
                if meta_matches
                    && let Some(cache) = &self.transcript.plugin_cache
                    && cache.children.len() == children.len()
                    && cache
                        .children
                        .iter()
                        .zip(children.iter())
                        .all(|(cached, cur)| !cached.animated && cached.node == *cur)
                {
                    return TranscriptLines {
                        prefix: std::sync::Arc::clone(&cache.flat_lines),
                        suffix: vec![],
                        ranges: vec![],
                        cached_ranges: None,
                    };
                }

                let prev_children = if meta_matches {
                    self.transcript.plugin_cache.take().map(|c| c.children).unwrap_or_default()
                } else {
                    Vec::new()
                };
                let mut prev_iter = prev_children.into_iter();
                let mut next_children = Vec::with_capacity(children.len());
                let mut lines = if structured { Vec::new() } else { vec![Line::empty()] };

                for child in children {
                    let prev = prev_iter.next();
                    let entry = match prev {
                        Some(p) if !p.animated && p.node == *child => p,
                        _ => {
                            count_plugin_child_renders(1);
                            let rendered: Vec<Line> = render_node(child, w, &theme, frame)
                                .into_iter()
                                .map(|l| l.prefixed(vec![Span::raw(" ")]))
                                .collect();
                            CachedPluginChild { node: child.clone(), animated: child.has_animation(), lines: rendered }
                        }
                    };
                    lines.extend(entry.lines.iter().cloned());
                    next_children.push(entry);
                }

                let flat_lines = std::sync::Arc::new(lines);
                self.transcript.plugin_cache = Some(PluginTranscriptCache {
                    id: s.id.clone(),
                    title: s.title.clone(),
                    help: header_help,
                    structured,
                    width: w,
                    viewport_rows: vp_rows,
                    theme_gen,
                    theme: (*theme).clone(),
                    children: next_children,
                    flat_lines: std::sync::Arc::clone(&flat_lines),
                });
                return TranscriptLines { prefix: flat_lines, suffix: vec![], ranges: vec![], cached_ranges: None };
            }

            self.transcript.plugin_cache = None;
            count_plugin_child_renders(1);
            if structured {
                let lines: Vec<Line> = render_node(&s.node, w, &theme, frame)
                    .into_iter()
                    .map(|l| l.prefixed(vec![Span::raw(" ")]))
                    .collect();
                return TranscriptLines {
                    prefix: Default::default(),
                    suffix: lines,
                    ranges: vec![],
                    cached_ranges: None,
                };
            }
            let mut lines = vec![Line::empty()];
            lines.extend(render_node(&s.node, w, &theme, frame).into_iter().map(|l| l.prefixed(vec![Span::raw(" ")])));
            return TranscriptLines { prefix: Default::default(), suffix: lines, ranges: vec![], cached_ranges: None };
        }
        // committed blocks never change: render them once per open overlay (and width/theme)
        let theme_gen = mare_shared::style::theme_gen();
        let committed = self.committed.min(self.blocks.len());
        let stale = self.transcript.cache.as_ref().is_none_or(|c| {
            c.width != w
                || c.viewport_rows != vp_rows
                || c.theme_gen != theme_gen
                || c.theme != *theme
                || c.blocks > committed
        });
        if stale {
            self.transcript.visible_anim = None;
            self.transcript.cache = Some(TranscriptCache {
                width: w,
                viewport_rows: vp_rows,
                theme_gen,
                theme: (*theme).clone(),
                blocks: 0,
                ranges: Default::default(),
                prefix: std::sync::Arc::new(vec![Line::empty()]),
            });
        }
        let c = self.transcript.cache.as_mut().expect("just set");
        let _measure = mare_tui::image::measure_only();
        for (index, b) in self.blocks[c.blocks..committed].iter_mut().enumerate() {
            let prefix = std::sync::Arc::make_mut(&mut c.prefix);
            let ranges = std::sync::Arc::make_mut(&mut c.ranges);
            let start = prefix.len();
            prefix.extend(
                b.render(w, &theme, frame, true, self.show_reasoning, None)
                    .into_iter()
                    .map(|l| l.prefixed(vec![Span::raw(" ")])),
            );
            ranges.push((c.blocks + index, start, prefix.len() - start));
            prefix.push(Line::empty());
        }
        c.blocks = committed;
        let mut suffix = Vec::new();
        let mut ranges = Vec::with_capacity(self.blocks.len().saturating_sub(committed));
        for (index, b) in self.blocks[committed..].iter_mut().enumerate() {
            let start = c.prefix.len() + suffix.len();
            suffix.extend(
                b.render(w, &theme, frame, true, self.show_reasoning, None)
                    .into_iter()
                    .map(|l| l.prefixed(vec![Span::raw(" ")])),
            );
            ranges.push((committed + index, start, c.prefix.len() + suffix.len() - start));
            suffix.push(Line::empty());
        }
        TranscriptLines { prefix: c.prefix.clone(), suffix, ranges, cached_ranges: Some(c.ranges.clone()) }
    }

    pub(in crate::app) fn transcript_chain(&self) -> Vec<&'static str> {
        if self.transcript.search.as_ref().is_some_and(|se| se.typing) {
            vec!["transcript.search", "transcript", "global"]
        } else {
            vec!["transcript", "global"]
        }
    }

    /// Ctrl+T: expanded transcript on the alternate screen. Non-blocking — the event loop keeps
    /// running (streaming, agent, plugins); content refreshes as blocks change.
    pub(in crate::app) fn transcript_overlay(&mut self) {
        if self.select.active() {
            self.leave_select_mode();
        }
        self.pending_prefix = None;
        self.transcript.frame.clear();
        if !self.transcript.is_open() && !self.is_fullscreen() && !mare_tui::modes::handed_off() {
            self.erase_live_area(app_now());
        }
        mare_tui::modes::set_alt_screen(true);
        mare_tui::modes::set_wheel_mouse(true);
        let page = self.transcript_body_page_height();
        let n = self.transcript_lines().len();
        self.transcript.top = Some(n.saturating_sub(page));
    }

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
        for (action, key, word) in [("view.search", "/", "search"), ("view.copy", "y", "copy")] {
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
        match self.view_key_label("view.back", "esc") {
            Some(k) => format!("{scroll}, {k} to close"),
            None => scroll,
        }
    }

    fn transcript_chrome_lines(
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
                None => Line::styled(format!(" Transcript (expanded) — {}", self.view_default_help()), theme.fg("dim")),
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

    fn transcript_body_page_height(&mut self) -> usize {
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let frame = self.anim_frame();
        let (hdr, btm, _) = self.transcript_chrome_lines(w, &theme, frame);
        let search_rows = usize::from(self.transcript.search.is_some());
        self.height.saturating_sub(hdr.len() + btm.len() + search_rows).max(1)
    }

    pub(in crate::app) fn save_current_view_scroll(&mut self) {
        if !self.transcript.is_open() {
            return;
        }
        let Some(prev_id) = self.transcript.active_view_id().map(str::to_string) else {
            return;
        };
        let page = self.transcript_body_page_height();
        let total = self.transcript_lines().len();
        let top = self.transcript.top.unwrap_or(0).min(total.saturating_sub(page));
        let following = top + page >= total;
        self.transcript.view_tops.insert(prev_id, (top, following));
    }

    /// `mare.ui.transcript(title, node, opts)`: a plugin's content in the overlay (opened, or
    /// refreshed in place when it already shows that view ID; at the end it keeps following).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn show_plugin_transcript(
        &mut self,
        id: Option<String>,
        subagent_id: Option<String>,
        title: String,
        header: Option<Node>,
        footer: Option<Node>,
        node: Node,
        composer: Option<mare_shared::ui::TranscriptComposerSpec>,
        keys: Vec<mare_shared::ui::ViewKey>,
    ) {
        let resolved_id = id.unwrap_or_else(|| title.clone());
        let same = self.transcript.is_open() && self.transcript.active_view_id() == Some(resolved_id.as_str());
        let page = self.transcript_body_page_height();
        let at_end = same && self.transcript.top.unwrap_or(0) + page >= self.transcript_lines().len();
        if self.transcript.is_open() && !same {
            self.save_current_view_scroll();
            self.transcript.search = None;
        }
        if composer.as_ref().is_some_and(|c| c.readonly_reason.is_none()) {
            self.transcript.token_for(&resolved_id);
            self.transcript.ensure_draft_mut(&resolved_id);
        }
        *self.ui.transcript_title.write().unwrap() = Some(title.clone());
        *self.ui.transcript_view_id.write().unwrap() = Some(resolved_id.clone());
        self.transcript.subagent_id = subagent_id;
        self.transcript.src =
            Some(PluginTranscriptSrc { id: resolved_id.clone(), title, header, footer, node, composer });
        self.transcript.keys = keys;
        self.transcript.invalidate_search();
        if !same {
            let was_open = self.transcript.is_open();
            if self.select.active() {
                self.leave_select_mode();
            }
            self.pending_prefix = None;
            self.transcript.frame.clear();
            if !was_open && !self.is_fullscreen() && !mare_tui::modes::handed_off() {
                self.renderer.erase();
            }
            mare_tui::modes::set_alt_screen(true);
            mare_tui::modes::set_wheel_mouse(true);
            let body_page = self.transcript_body_page_height();
            let n = self.transcript_lines().len();
            let max_top = n.saturating_sub(body_page);
            let saved = self.transcript.view_tops.get(&resolved_id).copied();
            let top = match saved {
                Some((saved_top, false)) => saved_top.min(max_top),
                _ => max_top,
            };
            self.transcript.top = Some(top);
        } else {
            let body_page = self.transcript_body_page_height();
            let n = self.transcript_lines().len();
            let max_top = n.saturating_sub(body_page);
            if at_end {
                self.transcript.top = Some(max_top);
            } else if let Some(top) = self.transcript.top.as_mut() {
                *top = (*top).min(max_top);
            }
        }
    }

    /// `mare.ui.transcript_close(title_or_opts)`: closes the overlay when it shows that plugin view
    /// (matched by stable `id`, or `title`, or any plugin view when both are nil).
    pub(in crate::app) fn close_plugin_transcript(&mut self, id: Option<String>, title: Option<String>) {
        let open = self.transcript.is_open()
            && self.transcript.src.as_ref().is_some_and(|s| match (&id, &title) {
                (Some(want_id), _) => s.id == *want_id,
                (None, Some(want_title)) => s.title == *want_title,
                (None, None) => true,
            });
        if open {
            self.close_transcript();
        }
    }

    pub(in crate::app) fn clear_transcript_draft(&mut self, id: &str, revision: Option<u64>) {
        self.transcript.clear_draft(id, revision);
        self.prune_paste_queues();
    }

    pub(in crate::app) fn paste_into_transcript_composer(&mut self, clean: &str) {
        if clean.is_empty() {
            return;
        }
        let Some(view_id) = self.transcript.active_view_id().map(str::to_string) else {
            return;
        };
        if self.transcript.has_editable_composer() {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            draft.editor.handle_paste(clean);
        }
    }

    fn submit_transcript_composer(&mut self) -> bool {
        let Some((view_id, action)) = self.transcript.src.as_ref().and_then(|s| {
            s.composer.as_ref().and_then(|c| c.submit_action.as_ref().map(|a| (s.id.clone(), a.clone())))
        }) else {
            return false;
        };
        if !self.transcript.has_editable_composer() {
            return false;
        }
        let (text, revision) = {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            let (text, _elems) = draft.editor.text_with_elements();
            let rev = draft.editor.text_revision();
            (text, rev)
        };
        self.lua_action_with_payload(&action, |_, ev| {
            ev.set("view_id", view_id.as_str())?;
            ev.set("revision", revision)?;
            ev.set("text", text.as_str())?;
            Ok(())
        })
    }

    pub(in crate::app) fn close_transcript(&mut self) {
        self.pending_prefix = None;
        self.save_current_view_scroll();
        let had_cursor = self.transcript.reset();
        *self.ui.transcript_title.write().unwrap() = None;
        *self.ui.transcript_view_id.write().unwrap() = None;
        if had_cursor && !mare_tui::modes::handed_off() {
            mare_tui::out::write(b"\x1b[?25l".to_vec());
        }
        if let Some(fs) = self.fullscreen.as_mut() {
            fs.invalidate_frame();
            mare_tui::modes::set_mouse(true);
        } else {
            mare_tui::modes::set_wheel_mouse(false);
            mare_tui::modes::set_alt_screen(false);
            self.invalidate_live_area(app_now());
            self.invalidate_cpr();
            self.sync_position_known();
        }
        if let Some(mut modal) = self.suspended_approval.take().map(|b| *b) {
            if let Modal::Select { drawn, .. } = &mut modal {
                *drawn = false;
            }
            if self.modal.is_none() {
                self.set_modal(Some(modal));
                self.notify_highlight();
            } else {
                self.modal_stack.push(modal);
            }
        } else if self.modal.is_none() {
            self.pop_modal_or_promote_delayed();
        }
        if self.modal.is_some() {
            self.blur_tasks_dock();
        }
    }

    /// Ctrl+T `y`: the message at the reading position (a third down the page, like search) as
    /// `copy/request {text, kind, from = "transcript"}` for the `copy` plugin —
    /// the Markdown source when the block has one, else its text.
    fn copy_transcript_message(&mut self) {
        if self.transcript.src.is_some() {
            return;
        }
        let page = self.transcript_body_page_height();
        let at = self.transcript.top.unwrap_or(0) + page / 3;
        let lines = self.transcript_lines();
        let found = {
            let it = lines.first_intersecting(at.saturating_sub(1));
            it.into_iter()
                .find(|&(_, start, count)| at < start + count + 1)
                .map(|(block, _, _)| block)
                .or_else(|| self.blocks.len().checked_sub(1))
        };
        let theme = self.theme();
        let w = self.width.saturating_sub(2).max(20);
        let frame = self.anim_frame();
        let show_reasoning = self.show_reasoning;
        let Some(b) = found.and_then(|i| self.blocks.get_mut(i)) else { return };
        let text = match &b.md {
            Some(md) => md.text().to_string(),
            None => b
                .render(w, &theme, frame, true, show_reasoning, None)
                .iter()
                .map(|l| l.plain())
                .collect::<Vec<_>>()
                .join("\n"),
        };
        if text.trim().is_empty() {
            return;
        }
        let kind = b.kind.clone();
        self.emit("copy/request", serde_json::json!({ "text": text, "kind": kind, "from": "transcript" }));
    }

    pub(in crate::app) fn handle_transcript_key(&mut self, k: KeyEvent) {
        let page = self.transcript_body_page_height();
        let ks = key_to_string(&k);
        let typing = self.transcript.search.as_ref().is_some_and(|se| se.typing);
        let active_chain = self.transcript_chain();
        if self.complete_prefix(KeyFocus::Transcript, &k, &ks, &active_chain) {
            return;
        }
        // typing a search query: `transcript.search` -> printable -> query -> Esc/Backspace/Enter ->
        // `transcript` -> `global` (a mask in `transcript.search` stops the whole chain)
        if typing {
            if self.try_prefix(&["transcript.search"], &ks, KeyFocus::Transcript) {
                return;
            }
            if self.dispatch_bindings_stops(&["transcript.search"], &ks, false) {
                return;
            }
            if crate::app::input::modified_text_char(&k).is_some() {
                let tail: Vec<String> = self
                    .keymap
                    .chain_for("transcript")
                    .map(|c| c.into_iter().map(str::to_owned).collect())
                    .unwrap_or_default();
                let tail_refs: Vec<&str> = tail.iter().map(String::as_str).collect();
                if self.try_prefix(&tail_refs, &ks, KeyFocus::Transcript)
                    || self.dispatch_bindings_stops(&tail_refs, &ks, false)
                {
                    return;
                }
            }
            if let Some(c) = mare_tui::keys::printable_char(&k) {
                if let Some(se) = self.transcript.search.as_mut() {
                    se.query.push(c);
                }
                return;
            }
            match k.code {
                KeyCode::Escape => {
                    self.transcript.search = None;
                    return;
                }
                KeyCode::Backspace => {
                    if let Some(se) = self.transcript.search.as_mut() {
                        se.query.pop();
                    }
                    return;
                }
                KeyCode::Enter => {
                    let lines = self.transcript_lines();
                    let max_top = lines.len().saturating_sub(page);
                    let width = self.width;
                    let tgen = mare_shared::style::theme_gen();
                    let se = self.transcript.search.as_mut().expect("checked");
                    se.typing = false;
                    se.matches = lines.find(&se.query);
                    se.dirty = false;
                    se.width = width;
                    se.theme_gen = tgen;
                    se.lines_len = lines.len();
                    let anchor = search_anchor(self.transcript.top.unwrap_or(0).min(max_top), page);
                    se.active = step_active(&se.matches, None, anchor, false);
                    if let Some(m) = se.active.map(|i| se.matches[i]) {
                        self.transcript.top = Some(m.saturating_sub(page / 3).min(max_top));
                    }
                    return;
                }
                _ => {}
            }
            let tail: Vec<String> = self
                .keymap
                .chain_for("transcript")
                .map(|c| c.into_iter().map(str::to_owned).collect())
                .unwrap_or_default();
            let tail_refs: Vec<&str> = tail.iter().map(String::as_str).collect();
            if self.try_prefix(&tail_refs, &ks, KeyFocus::Transcript) {
                return;
            }
            self.run_bindings(&tail_refs, &ks, false);
            return;
        }
        if self.transcript.has_editable_composer() && self.handle_transcript_composer_key(k, &ks, &active_chain) {
            return;
        }
        let chain = self.transcript_chain();
        if self.try_prefix(&chain, &ks, KeyFocus::Transcript) {
            return;
        }
        self.run_bindings(&chain, &ks, false);
    }

    fn handle_transcript_composer_key(&mut self, k: KeyEvent, ks: &str, active_chain: &[&str]) -> bool {
        let Some(view_id) = self.transcript.active_view_id().map(str::to_string) else {
            return false;
        };
        if ks == "enter" {
            self.submit_transcript_composer();
            return true;
        }
        let modified_text = crate::app::input::modified_text_char(&k);
        if modified_text.is_none()
            && !k.modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT)
            && let Some(c) = mare_tui::keys::printable_char(&k)
        {
            self.transcript.ensure_draft_mut(&view_id).editor.insert_char(c);
            return true;
        }
        if self.key_selects_action(&["editor"], ks, "paste-image") {
            let _ = self.paste_clipboard();
            return true;
        }
        if ks == "up" {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            if draft.editor.cursor().0 > 0 {
                draft.editor.apply(mare_tui::editor::TextOp::Up);
                return true;
            }
            return false;
        }
        if ks == "down" {
            let draft = self.transcript.ensure_draft_mut(&view_id);
            if draft.editor.cursor().0 + 1 < draft.editor.line_count() {
                draft.editor.apply(mare_tui::editor::TextOp::Down);
                return true;
            }
            return false;
        }
        // Let navigation, sibling switching, cancel, and Esc go to transcript bindings first,
        // except explicit text-editing keys (`text.*`).
        let is_navigation_override = matches!(ks, "home" | "end" | "alt+left" | "alt+right");
        if !is_navigation_override {
            let text_chain = ["text"];
            let state = self.key_state();
            let (raw, _) = self.keymap.chain_resolve(&text_chain, ks, state, false);
            for (_, action) in raw {
                if let Some(op) = mare_tui::editor::TextOp::parse(action) {
                    self.transcript.ensure_draft_mut(&view_id).editor.apply(op);
                    return true;
                }
            }
        }
        if self.try_prefix(active_chain, ks, KeyFocus::Transcript)
            || self.dispatch_bindings_stops(active_chain, ks, false)
        {
            return true;
        }
        if let Some(c) = modified_text {
            self.transcript.ensure_draft_mut(&view_id).editor.insert_char(c);
            return true;
        }
        true
    }

    /// The transcript layer's core actions (`view.*`); None for any other name. False when the
    /// action doesn't apply (no overlay open, `n` with no search), so the key goes on.
    pub(in crate::app) fn view_action(&mut self, action: &str) -> Option<bool> {
        if !VIEW_ACTIONS.contains(&action) {
            return None;
        }
        if !self.transcript.is_open() {
            return Some(false);
        }
        let page = self.transcript_body_page_height();
        match action {
            "view.search" => self.transcript.search = Some(TranscriptSearch { typing: true, ..Default::default() }),
            "view.copy" => self.copy_transcript_message(),
            "view.next_match" | "view.prev_match" => {
                if self.transcript.search.is_none() {
                    return Some(false);
                }
                let lines = self.transcript_lines();
                self.refresh_transcript_search(&lines);
                let max_top = lines.len().saturating_sub(page);
                let top = self.transcript.top.unwrap_or(0);
                let se = self.transcript.search.as_mut().expect("checked");
                let back = action == "view.prev_match";
                se.active = step_active(&se.matches, se.active, search_anchor(top.min(max_top), page), back);
                if let Some(m) = se.active.map(|i| se.matches[i]) {
                    self.transcript.top = Some(m.saturating_sub(page / 3).min(max_top));
                }
            }
            // Esc: an active search is cleared first, then the overlay closes; `q` / Ctrl+T close
            // it at once
            "view.back" if self.transcript.search.is_some() => self.transcript.search = None,
            "view.back" | "view.close" => {
                if self.transcript.is_plugin_view() {
                    let _ = self.lua_action("tasks.parent", None);
                }
                self.close_transcript();
            }
            _ => {
                let max_top = self.transcript_lines().len().saturating_sub(page);
                let top = self.transcript.top.as_mut().expect("checked");
                *top = match action {
                    "view.up" => top.saturating_sub(1),
                    "view.down" => (*top + 1).min(max_top),
                    "view.page_up" => top.saturating_sub(page),
                    "view.page_down" => (*top + page).min(max_top),
                    "view.top" => 0,
                    "view.bottom" => max_top,
                    _ => return None,
                };
            }
        }
        Some(true)
    }

    fn refresh_transcript_search(&mut self, lines: &TranscriptLines) {
        let width = self.width;
        let tgen = mare_shared::style::theme_gen();
        let len = lines.len();
        if let Some(se) = self.transcript.search.as_mut()
            && !se.typing
            && (se.dirty || se.width != width || se.theme_gen != tgen || se.lines_len != len)
        {
            let matches = lines.find(&se.query);
            let reflowed = se.width != width || se.theme_gen != tgen;
            se.active = remap_active(&se.matches, se.active, &matches, reflowed);
            se.matches = matches;
            se.dirty = false;
            se.width = width;
            se.theme_gen = tgen;
            se.lines_len = len;
        }
    }

    pub(super) fn render_transcript(&mut self) {
        self.keymap.sync_from(&self.ui.keymap.read().unwrap());
        let structured = self.transcript.has_structured_chrome();
        let lines = self.transcript_lines();
        self.refresh_transcript_search(&lines);
        let page = self.height.saturating_sub(1).max(1);
        let color = self.renderer.color;
        let theme = self.theme();
        let frame = self.anim_frame();
        let width = self.width.saturating_sub(2).max(1);
        let (header_lines, bottom_lines, composer_cursor) = self.transcript_chrome_lines(width, &theme, frame);
        let hdr_len = header_lines.len();
        let btm_len = bottom_lines.len();
        let search_rows = usize::from(self.transcript.search.is_some());
        let body_rows = self.height.saturating_sub(hdr_len + btm_len + search_rows).max(1);
        let top = self.transcript.top.unwrap_or(0).min(lines.len().saturating_sub(body_rows));
        // a search reserves a row for its prompt / match count
        let status = self.transcript.search.as_ref().map(|se| {
            let text = if se.typing {
                format!("/{}", se.query)
            } else if se.matches.is_empty() {
                format!("/{}  no matches", se.query)
            } else {
                // with none active, the match `n` lands on
                let i = se.active.unwrap_or_else(|| {
                    step_active(&se.matches, None, search_anchor(top, body_rows), false).unwrap_or(0)
                });
                format!("/{}  {} of {}  n/N next/previous, Esc clears", se.query, i + 1, se.matches.len())
            };
            Line::styled(text, theme.style("MareAccent"))
        });
        let query = self.transcript.search.as_ref().filter(|se| !se.typing).map(|se| se.query.as_str()).unwrap_or("");
        let hl = theme.style("MareAccent").reverse();
        // the screen as rows of bytes, diffed against the last frame: scrolling or a streaming
        // block rewrites only the rows that changed, an unchanged frame writes nothing
        let mut screen: Vec<Line> = vec![Line::empty(); page + 1];
        for (i, hl_row) in header_lines.into_iter().enumerate() {
            if i < screen.len() {
                screen[i] = hl_row;
            }
        }
        let body_start = hdr_len;
        for (i, l) in lines.iter().skip(top).take(body_rows).enumerate() {
            if body_start + i < screen.len() {
                screen[body_start + i] =
                    if query.is_empty() { l.clone() } else { mare_tui::search::highlight(l, query, hl) };
            }
        }
        // History retains layout/text only; materialize pictures for intersecting blocks.
        if let Some(s) = &self.transcript.src {
            let node = &s.node;
            let header_offset = if structured { 0 } else { 1 };
            let _vp = mare_tui::image::viewport_rows(Self::transcript_image_viewport_rows(body_rows));
            let _window = mare_tui::image::window(
                top.saturating_sub(header_offset),
                (top + body_rows).saturating_sub(header_offset),
            );
            let actual = render_node(node, width, &theme, frame);
            for (index, line) in actual.into_iter().enumerate() {
                let at = index + header_offset;
                if at >= top && at < top + body_rows && body_start + (at - top) < screen.len() {
                    let prefixed = line.prefixed(vec![Span::raw(" ")]);
                    screen[body_start + (at - top)] =
                        if query.is_empty() { prefixed } else { mare_tui::search::highlight(&prefixed, query, hl) };
                }
            }
        } else {
            let committed = self.committed.min(self.blocks.len());
            let mut visible_anim = false;
            let _vp = mare_tui::image::viewport_rows(Self::transcript_image_viewport_rows(body_rows));
            for (block, start, _count) in lines.first_intersecting(top) {
                if start >= top + body_rows {
                    break;
                }
                let anim = self.blocks[block].has_animation(true, self.show_reasoning);
                visible_anim |= anim;
                if self.blocks[block].has_images(true, self.show_reasoning) || (block < committed && anim) {
                    let _window =
                        mare_tui::image::window(top.saturating_sub(start), (top + body_rows).saturating_sub(start));
                    let actual = self.blocks[block].render(width, &theme, frame, true, self.show_reasoning, None);
                    for (index, line) in actual.into_iter().enumerate() {
                        let at = start + index;
                        if at >= top && at < top + body_rows && body_start + (at - top) < screen.len() {
                            let prefixed = line.prefixed(vec![Span::raw(" ")]);
                            screen[body_start + (at - top)] = if query.is_empty() {
                                prefixed
                            } else {
                                mare_tui::search::highlight(&prefixed, query, hl)
                            };
                        }
                    }
                }
            }
            self.transcript.visible_anim = Some((visible_anim, top, body_rows));
        }
        let body_end = (body_start + body_rows).min(screen.len());
        mare_tui::image::strip_clipped_raw_images(&mut screen[body_start..body_end]);
        let mut composer_screen_cursor = None;
        if structured {
            let btm_start = screen.len().saturating_sub(btm_len + search_rows);
            if let Some((cr, cc)) = composer_cursor {
                composer_screen_cursor = Some((btm_start + cr, cc));
            }
            for (i, bl) in bottom_lines.into_iter().enumerate() {
                if btm_start + i < screen.len() {
                    screen[btm_start + i] = bl;
                }
            }
            if let Some(st) = status {
                let last = screen.len() - 1;
                screen[last] = st;
            }
        } else if let Some(st) = status {
            screen[page] = st;
        }
        let modal_visible = self.modal.is_some() && self.modal_visible_in_current_view();
        let modal_cursor = self.overlay_modal(&mut screen, &theme);
        let cursor = if modal_visible { modal_cursor } else { composer_screen_cursor };
        let w = self.width.max(1);
        let set = frame::BorderSet::for_theme(&theme.border, &theme.icons);
        if let Some((wk_box, _)) = self.which_key_box(w, &theme, set) {
            let last = screen.len().saturating_sub(1);
            let bw = wk_box.iter().map(Line::width).max().unwrap_or(0);
            let x = w.saturating_sub(bw) / 2;
            let shown = wk_box.len().min(last);
            let top = last - shown;
            for (i, b) in wk_box.iter().skip(wk_box.len() - shown).enumerate() {
                screen[top + i] = overlay_line(&screen[top + i], x, b);
            }
        }
        self.flush_component_notices();
        self.notices.prepare(app_now(), self.modal.is_some() && self.modal_visible_in_current_view());
        if !self.notices.is_empty() {
            let mut no_cursor = None;
            let bounds = super::render::NoticeTarget::Transcript {
                safe_top: hdr_len.max(1),
                safe_bottom: screen.len().saturating_sub(btm_len + search_rows),
            };
            self.overlay_notices(&mut screen, bounds, self.width, &theme, set, &mut no_cursor);
        }
        let frame: Vec<String> = screen.iter().map(|l| line_to_ansi(l, self.width, color)).collect();
        let (mut s, full) =
            super::alt_diff::diff(&self.transcript.frame, self.transcript.frame_width, &frame, self.width);
        self.transcript.frame = frame;
        self.transcript.frame_width = self.width;
        // an input modal's or composer's cursor: parked after the rows are written, hidden again
        // once closed
        match cursor {
            Some((r, c)) if !s.is_empty() || self.transcript.cursor != Some((r as u16, c as u16)) => {
                let _ = std::fmt::Write::write_fmt(&mut s, format_args!("\x1b[{};{}H\x1b[?25h", r + 1, c + 1));
                self.transcript.cursor = Some((r as u16, c as u16));
            }
            None if full || self.transcript.cursor.is_some() => {
                s.push_str("\x1b[?25l");
                self.transcript.cursor = None;
            }
            _ => {}
        }
        if s.is_empty() {
            return;
        }
        if self.renderer.caps.sync {
            s.insert_str(0, "\x1b[?2026h");
            s.push_str("\x1b[?2026l");
        }
        mare_tui::out::write(s.into_bytes());
        if self.modal.is_some() && self.modal_visible_in_current_view() {
            self.mark_modal_drawn();
        }
    }

    /// The open modal drawn over the overlay's bottom rows, its key hints on the last row
    /// (a modal is on top of whatever is on screen, the transcript or a child's view,
    /// and takes the keys; the overlay stays open underneath). Returns the cursor of an input.
    fn overlay_modal(&mut self, screen: &mut [Line], theme: &Theme) -> Option<(usize, usize)> {
        if !self.modal_visible_in_current_view() || screen.is_empty() {
            return None;
        }
        let (w, frame) = (self.width.max(1), self.anim_frame());
        let max_h = self.height.saturating_sub(1).max(4);
        let (boxed, cursor, _) = self.modal_box(w, max_h, theme, frame);
        let last = screen.len() - 1;
        screen[last] = self.status_line(w, theme, frame, false);
        let bw = boxed.iter().map(Line::width).max().unwrap_or(0);
        let x = w.saturating_sub(bw) / 2;
        let shown = boxed.len().min(last);
        let top = last - shown;
        let empty = Line::empty();
        // too tall for the screen: its bottom (the options, the input) stays visible
        for (i, b) in boxed.iter().skip(boxed.len() - shown).enumerate() {
            screen[top + i] = overlay_line(&empty, x, b);
        }
        let skipped = boxed.len() - shown;
        cursor.and_then(|(r, c)| (r + 1).checked_sub(skipped).map(|r| (top + r, x + 2 + c)))
    }
}

/// Where a search with no active match starts: the line a selected match is scrolled to (a third
/// down the page from the clamped viewport `top`).
fn search_anchor(top: usize, page: usize) -> usize {
    top + page / 3
}

/// The match index `n` / `N` / Enter lands on: the neighbour of the `active` match (wrapping), or
/// with none active the first match at/after `anchor` (forward) or the last one before it. The first
/// press sets `active`, so a clamped viewport cannot stall the stepping.
fn step_active(matches: &[usize], active: Option<usize>, anchor: usize, back: bool) -> Option<usize> {
    let len = matches.len();
    match active.filter(|&i| i < len) {
        Some(i) if back => Some((i + len - 1) % len),
        Some(i) => Some((i + 1) % len),
        None => mare_tui::search::step(matches, anchor, back).map(|m| matches.partition_point(|&x| x < m)),
    }
}

/// The active match in re-derived `new` matches: it follows its line while lines are only appended;
/// a reflow (width or theme change) renumbers every line, so the old line means nothing and the
/// search restarts from the viewport.
fn remap_active(old: &[usize], active: Option<usize>, new: &[usize], reflowed: bool) -> Option<usize> {
    if reflowed {
        return None;
    }
    let line = active.and_then(|i| old.get(i).copied())?;
    Some(new.partition_point(|&m| m < line)).filter(|&i| i < new.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Presses `n` (or `N`) `times` like `view_action` does, returning the lines landed on.
    fn press(matches: &[usize], total: usize, page: usize, back: bool, times: usize) -> Vec<usize> {
        let max_top = total.saturating_sub(page);
        let (mut active, mut top, mut seen) = (None, 0, vec![]);
        for _ in 0..times {
            active = step_active(matches, active, top, back);
            let m = matches[active.unwrap()];
            top = m.saturating_sub(page / 3).min(max_top);
            seen.push(m);
        }
        seen
    }

    #[test]
    fn search_steps_past_matches_in_the_clamped_top_third() {
        assert_eq!(press(&[2, 5], 100, 30, false, 3), [2, 5, 2]);
        assert_eq!(press(&[2, 5], 100, 30, true, 3), [5, 2, 5]);
    }

    #[test]
    fn search_steps_past_matches_in_the_clamped_bottom_third() {
        assert_eq!(press(&[90, 95], 100, 30, false, 3), [90, 95, 90]);
        assert_eq!(press(&[10, 90, 95], 100, 30, true, 4), [95, 90, 10, 95]);
    }

    #[test]
    fn search_wraps_both_ways_and_starts_at_the_viewport() {
        let m = [3, 40, 80];
        assert_eq!(step_active(&m, Some(2), 0, false), Some(0), "n wraps past the last match");
        assert_eq!(step_active(&m, Some(0), 99, true), Some(2), "N wraps before the first match");
        assert_eq!(step_active(&m, None, 40, false), Some(1), "none active: first match at/after the anchor");
        assert_eq!(step_active(&m, None, 90, false), Some(0), "Enter past the last match wraps");
        assert_eq!(step_active(&m, None, 40, true), Some(0), "N with none active: last before the anchor");
        assert_eq!(step_active(&[], None, 0, false), None);
    }

    #[test]
    fn reflow_resets_the_active_match_and_none_steps_from_the_status_anchor() {
        // appended lines: the active match follows its line
        assert_eq!(remap_active(&[10, 50], Some(1), &[10, 50, 70], false), Some(1));
        // a reflow renumbers lines (50 -> 80 at a narrower width): restart instead of guessing
        assert_eq!(remap_active(&[10, 50], Some(1), &[15, 80, 110], true), None);
        // with none active, the status line's "i of N" is where `n` lands: from the anchor a third
        // down the page, not from `top`
        let (m, top, page) = ([5, 12, 40], 0, 30);
        assert_eq!(step_active(&m, None, search_anchor(top, page), false), Some(1));
    }

    #[test]
    fn transcript_pages_and_search_cross_the_shared_prefix_boundary() {
        let prefix = std::sync::Arc::new(vec![Line::raw("first Needle"), Line::raw("second")]);
        let lines = TranscriptLines {
            prefix: prefix.clone(),
            ranges: vec![],
            cached_ranges: None,
            suffix: vec![Line::raw("third needle"), Line::raw("fourth Needle")],
        };
        assert_eq!(lines.len(), 4);
        assert_eq!(lines.iter().skip(1).take(2).map(Line::plain).collect::<Vec<_>>(), ["second", "third needle"]);
        assert_eq!(lines.find("needle"), [0, 2, 3]);
        assert_eq!(lines.find("Needle"), [0, 3]);
        assert!(lines.find("").is_empty());
        assert_eq!(prefix.len(), 2);
    }

    #[test]
    fn transcript_binary_search_finds_exact_intersecting_blocks_across_cached_and_live() {
        let cached = std::sync::Arc::new(vec![(0, 2, 3), (1, 6, 4), (2, 11, 2)]);
        let live = vec![(3, 14, 5), (4, 20, 3)];
        let lines = TranscriptLines {
            prefix: std::sync::Arc::new(vec![Line::empty(); 14]),
            suffix: vec![Line::empty(); 10],
            ranges: live,
            cached_ranges: Some(cached),
        };
        // Viewport top=7 should skip block 0 (ends at 5) and start at block 1 (6..10).
        let intersecting = lines.first_intersecting(7);
        assert_eq!(intersecting, vec![(1, 6, 4), (2, 11, 2), (3, 14, 5), (4, 20, 3)]);
        // Viewport top=15 skips all cached blocks and starts at live block 3.
        assert_eq!(lines.first_intersecting(15), vec![(3, 14, 5), (4, 20, 3)]);
    }

    #[test]
    fn transcript_search_highlight_preserves_image_raw_command_alongside_text_match() {
        let mut img_row = Line::raw(" ");
        img_row.raw = Some("\x1b_Ga=T,i=99;AAAA\x1b\\".into());
        let text_row = Line::raw("matching needle text");
        let hl = Style::new().reverse();
        let out_img = mare_tui::search::highlight(&img_row, "needle", hl);
        let out_txt = mare_tui::search::highlight(&text_row, "needle", hl);
        assert_eq!(out_img.raw.as_deref(), Some("\x1b_Ga=T,i=99;AAAA\x1b\\"));
        assert_eq!(out_txt.plain(), "matching needle text");
        assert!(out_txt.spans.iter().any(|s| s.text == "needle" && s.style == hl));
    }

    #[tokio::test]
    async fn plugin_transcript_caches_unchanged_children_and_preserves_scroll() {
        let local_set = tokio::task::LocalSet::new();
        local_set
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let opts = mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_shared::ui::Mode::Tui,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let host = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 80, 24);
                app.startup.starting = false;

                let mut children: Vec<Node> =
                    (0..40).map(|i| Node::markdown(format!("**entry {i}** some markdown content"))).collect();

                let r0 = PLUGIN_CHILD_RENDERS.load(std::sync::atomic::Ordering::Relaxed);
                app.show_plugin_transcript(
                    Some("sub-1".into()),
                    None,
                    "Subagent".into(),
                    None,
                    None,
                    Node::Lines(children.clone()),
                    None,
                    vec![],
                );
                let _ = app.transcript_lines();
                let initial_renders = PLUGIN_CHILD_RENDERS.load(std::sync::atomic::Ordering::Relaxed) - r0;

                // Scrolling up and down 10 times without node changes must re-render 0 children.
                for _ in 0..5 {
                    app.view_action("view.up");
                }
                let saved_top = app.transcript.top;
                let r1 = PLUGIN_CHILD_RENDERS.load(std::sync::atomic::Ordering::Relaxed);
                for _ in 0..5 {
                    app.view_action("view.up");
                    let _ = app.transcript_lines();
                    app.view_action("view.down");
                    let _ = app.transcript_lines();
                }
                let scroll_renders = PLUGIN_CHILD_RENDERS.load(std::sync::atomic::Ordering::Relaxed) - r1;
                assert_eq!(app.transcript.top, saved_top, "scroll position must remain intact");

                // Appending 1 new entry while keeping prefix 0..40 intact must render ONLY the new child.
                children.push(Node::markdown("**entry 40** newly appended"));
                let r2 = PLUGIN_CHILD_RENDERS.load(std::sync::atomic::Ordering::Relaxed);
                app.show_plugin_transcript(
                    Some("sub-1".into()),
                    None,
                    "Subagent".into(),
                    None,
                    None,
                    Node::Lines(children.clone()),
                    None,
                    vec![],
                );
                let after = app.transcript_lines();
                let append_renders = PLUGIN_CHILD_RENDERS.load(std::sync::atomic::Ordering::Relaxed) - r2;

                eprintln!(
                    "[bench #723-rust] initial_renders={initial_renders} scroll_renders={scroll_renders} append_renders={append_renders}"
                );
                assert_eq!(scroll_renders, 0, "scrolling must render 0 unchanged children");
                assert_eq!(append_renders, 1, "appending 1 child must render only 1 child");
                assert!(after.iter().any(|l| l.plain().contains("entry 40")));
                assert_eq!(app.transcript.top, saved_top, "non-tail scroll offset preserved across append");
                host.shutdown().await;
            })
            .await;
    }
}
