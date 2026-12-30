//! The Ctrl+T transcript overlay: its state, and the transcript's lines (cached prefix plus live
//! suffix). Header/footer chrome, view switching, keys, search and drawing live in the child
//! modules.

use crate::app::*;

mod chrome;
mod draw;
mod keys;
mod search;
mod views;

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
    locale: Option<String>,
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
    fn jump_prompt(&self, blocks: &[Block], cur: usize, max_top: usize, back: bool) -> usize {
        let is_prompt = |idx: usize, len: usize| len > 0 && blocks.get(idx).is_some_and(|b| b.kind == "user");
        if back {
            let rev = self.ranges.iter().rev().chain(self.cached_ranges.iter().flat_map(|r| r.iter().rev()));
            rev.copied()
                .find(|&(idx, start, len)| start < cur && is_prompt(idx, len))
                .map(|(_, start, _)| start.min(max_top))
                .unwrap_or(cur)
        } else {
            let fwd = self.cached_ranges.iter().flat_map(|r| r.iter()).chain(self.ranges.iter());
            fwd.copied()
                .find(|&(idx, start, len)| start > cur && is_prompt(idx, len))
                .map(|(_, start, _)| start.min(max_top))
                .unwrap_or(max_top)
        }
    }
}

/// The transcript layer's core actions (default keys in preset/keymap.lua).
const VIEW_ACTIONS: [&str; 14] = [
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
    "view.prev_prompt",
    "view.next_prompt",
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
        self.blocks.iter().any(|b| b.has_animation(Expand::All, self.show_reasoning))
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
        let locale = self.ui.i18n.locale();
        let committed = self.committed.min(self.blocks.len());
        let stale = self.transcript.cache.as_ref().is_none_or(|c| {
            c.width != w
                || c.viewport_rows != vp_rows
                || c.theme_gen != theme_gen
                || c.locale != locale
                || c.theme != *theme
                || c.blocks > committed
        });
        if stale {
            self.transcript.visible_anim = None;
            self.transcript.cache = Some(TranscriptCache {
                width: w,
                viewport_rows: vp_rows,
                theme_gen,
                locale,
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
                b.render(w, &theme, frame, Expand::All, self.show_reasoning, None, &self.ui.i18n)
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
                b.render(w, &theme, frame, Expand::All, self.show_reasoning, None, &self.ui.i18n)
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
