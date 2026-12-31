//! Transcript blocks: patching and (streaming) rendering.

use crate::app::*;

pub(super) struct ReasoningPrefixCache {
    width: usize,
    theme_gen: u64,
    style: mare_shared::style::Style,
    prefix_epoch: u64,
    lines: Vec<Line>,
}

/// Which form of a block a view draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Expand {
    /// A main view with this `expand_all`; a block's own [`Block::disclosure`] wins over it.
    View(bool),
    /// The Ctrl+T overlay: everything expanded.
    All,
}

pub(in crate::app) struct Block {
    pub(super) id: u64,
    pub(in crate::app) kind: String,
    pub(super) node: Option<Node>,
    pub(super) has_anim: bool,
    pub(super) title: Option<String>,
    pub(super) md: Option<StreamingMarkdown>,
    pub(super) expanded: Option<Node>,
    pub(super) expanded_has_anim: bool,
    /// This block's own expanded (`true`) or compact (`false`) choice; `None` follows the view.
    /// Set only in fullscreen, so inline commits and replays never see one.
    pub(super) disclosure: Option<bool>,
    pub(in crate::app) finished: bool,
    /// for "Thought for N s" (thinking blocks)
    pub(super) started: Instant,
    pub(super) ended: Option<Instant>,
    /// lines already committed to scrollback while still streaming
    pub(in crate::app) partial: usize,
    /// streaming commit pacing + the committed source position
    pub(super) sc: mare_tui::stream::StreamCommit,
    /// styled + prefixed stable lines for expanded streaming `reasoning` blocks
    pub(super) reasoning_cache: Option<ReasoningPrefixCache>,
}

impl Block {
    /// An empty live block.
    pub(super) fn new(id: u64, kind: String) -> Self {
        Self {
            id,
            kind,
            node: None,
            has_anim: false,
            title: None,
            md: None,
            expanded: None,
            expanded_has_anim: false,
            disclosure: None,
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
            reasoning_cache: None,
        }
    }

    /// A finished block that shows `node` (`ui.print`).
    pub(super) fn print(id: u64, node: Node) -> Self {
        Self { has_anim: node.has_animation(), node: Some(node), finished: true, ..Self::new(id, "print".into()) }
    }

    /// After a width change: recount the rows already in scrollback from the committed *source
    /// position*, and forget rows queued at the old width.
    pub(super) fn rewidth_partial(&mut self, w: usize, theme: &Theme) {
        let Some(md) = self.md.as_mut() else { return };
        let src = self.sc.drained_src.min(md.text().len());
        let n = md.rows_for(src, w.saturating_sub(2), theme);
        md.drop_cache();
        self.sc.rewidth(n);
        self.partial = n;
    }

    pub(super) fn apply(&mut self, p: BlockPatch) {
        if let Some(k) = p.kind {
            self.kind = k;
            self.reasoning_cache = None;
        }
        if let Some(n) = p.node {
            self.has_anim = n.has_animation();
            self.node = Some(n);
        }
        if let Some(t) = p.title {
            self.title = Some(t);
        }
        if let Some(e) = p.expanded {
            self.expanded_has_anim = e.has_animation();
            self.expanded = Some(e);
        }
        if let Some(m) = p.markdown {
            let mut sm = StreamingMarkdown::with_doc_id(mare_tui::markdown::doc_id_for_block(self.id, 0));
            sm.set_finished(self.finished);
            sm.set_text(&m);
            self.md = Some(sm);
            self.reasoning_cache = None;
        }
        if let Some(a) = p.append {
            let finished = self.finished;
            let md = self.md.get_or_insert_with(|| {
                let mut sm = StreamingMarkdown::with_doc_id(mare_tui::markdown::doc_id_for_block(self.id, 0));
                sm.set_finished(finished);
                sm
            });
            md.push(&a);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::app) fn stored_nodes(&self) -> Option<(Node, Node)> {
        Some((self.node.clone()?, self.expanded.clone()?))
    }

    /// The markdown source received so far (streaming answers), if this block has one.
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::app) fn source(&self) -> Option<&str> {
        self.md.as_ref().map(|md| md.text())
    }

    pub(super) fn effective_expanded(&self, expand: Expand, show_reasoning: bool) -> bool {
        match expand {
            Expand::All => true,
            Expand::View(all) => self.disclosure.unwrap_or(all || (self.kind == "reasoning" && show_reasoning)),
        }
    }

    /// Whether the block has an expanded form that differs from its compact one.
    pub(super) fn expandable(&self) -> bool {
        self.expanded.is_some() || (self.kind == "reasoning" && self.md.is_some())
    }

    pub(super) fn has_images(&self, expand: Expand, show_reasoning: bool) -> bool {
        let expanded = self.effective_expanded(expand, show_reasoning);
        if expanded { self.expanded.as_ref().or(self.node.as_ref()) } else { self.node.as_ref() }
            .is_some_and(Node::contains_images)
            || self.md.as_ref().is_some_and(|md| mare_shared::markdown::has_images(md.text()))
    }

    /// Materialize only the visible tail of a possibly large live/committing block. Historical
    /// references retain their layout; the owned transcript viewport can revisit older rows.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn render_tail(
        &mut self,
        width: usize,
        theme: &Theme,
        frame: usize,
        expand: Expand,
        show_reasoning: bool,
        height: usize,
        expand_key: Option<&str>,
        i18n: &mare_shared::i18n::Store,
    ) -> Vec<Line> {
        if !self.has_images(expand, show_reasoning) {
            return self.render(width, theme, frame, expand, show_reasoning, expand_key, i18n);
        }
        let measured = {
            let _measure = mare_tui::image::measure_only();
            self.render(width, theme, frame, expand, show_reasoning, expand_key, i18n)
        };
        let _window = mare_tui::image::window(measured.len().saturating_sub(height), measured.len());
        self.render(width, theme, frame, expand, show_reasoning, expand_key, i18n)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn render(
        &mut self,
        width: usize,
        theme: &Theme,
        frame: usize,
        expand: Expand,
        show_reasoning: bool,
        expand_key: Option<&str>,
        i18n: &mare_shared::i18n::Store,
    ) -> Vec<Line> {
        // /show-reasoning: finished reasoning shows its expanded form instead of "Thought for N s"
        let expanded = self.effective_expanded(expand, show_reasoning);
        if expanded && let Some(e) = &self.expanded {
            return mare_tui::render::render_node_for_block_tr(
                e,
                width,
                theme,
                frame,
                expand_key,
                self.id,
                Some(i18n.bind(mare_shared::i18n::CORE_NS)),
            );
        }
        if let Some(n) = &self.node {
            return mare_tui::render::render_node_for_block_tr(
                n,
                width,
                theme,
                frame,
                expand_key,
                self.id,
                Some(i18n.bind(mare_shared::i18n::CORE_NS)),
            );
        }
        let Some(md) = self.md.as_mut() else { return vec![] };
        match self.kind.as_str() {
            "reasoning" => {
                let style = theme.fg("MareReasoning");
                let show = expanded;
                // finished reasoning folds to one line; /show-reasoning or
                // the expanded view shows the text
                if self.finished && !show {
                    let tx = i18n.bind(mare_shared::i18n::CORE_NS);
                    let secs = self.ended.unwrap_or_else(Instant::now).duration_since(self.started).as_secs().max(1);
                    let mut spans = vec![
                        Span::styled("◇ ", style),
                        Span::styled(tx.trf("Thought for {secs}s", &[("secs", &secs.to_string())]), style),
                    ];
                    if let Some(key) = expand_key {
                        spans.push(Span::styled(
                            format!("  {}", tx.trf("({key} to expand)", &[("key", key)])),
                            theme.fg("dim"),
                        ));
                    }
                    return vec![Line::new(spans)];
                }
                let inner_w = width.saturating_sub(2);
                if !show {
                    let tail = md.render_last(inner_w, theme, 6);
                    let lines: Vec<Line> = tail.into_iter().map(|l| l.base_style(style)).collect();
                    return prefix_lines(lines, Span::styled("◇ ", style), Span::raw("  "));
                }
                let has_images = mare_shared::markdown::has_images(md.text());
                if has_images {
                    self.reasoning_cache = None;
                }
                let tgen = mare_shared::style::theme_gen();
                let first_pfx = Span::styled("◇ ", style);
                let rest_pfx = Span::raw("  ");
                if mare_tui::image::layout_pass_active() || has_images {
                    let inner = md.render(inner_w, theme);
                    return prefix_lines(inner.into_iter().map(|l| l.base_style(style)).collect(), first_pfx, rest_pfx);
                }
                let mut cache_hit = false;
                let mut tail_out = Vec::new();
                if let Some(rc) = &mut self.reasoning_cache
                    && rc.width == inner_w
                    && rc.theme_gen == tgen
                    && rc.style == style
                    && rc.prefix_epoch == md.prefix_epoch()
                {
                    let cached_n = rc.lines.len();
                    let delta = md.render_from(inner_w, theme, cached_n);
                    if rc.prefix_epoch == md.prefix_epoch() {
                        let styled_delta: Vec<Line> = delta
                            .into_iter()
                            .enumerate()
                            .map(|(i, l)| {
                                let fill = l.fill_bg;
                                let pfx = if cached_n == 0 && i == 0 { first_pfx.clone() } else { rest_pfx.clone() };
                                let mut nl = l.base_style(style).prefixed(vec![pfx]);
                                nl.fill_bg = fill;
                                nl
                            })
                            .collect();
                        let new_frozen = md.frozen_prefix_lines().min(cached_n + styled_delta.len());
                        let split_idx = new_frozen.saturating_sub(cached_n);
                        rc.lines.extend(styled_delta[..split_idx].iter().cloned());
                        let mut full = rc.lines.clone();
                        full.extend_from_slice(&styled_delta[split_idx..]);
                        tail_out = full;
                        cache_hit = true;
                    }
                }
                if cache_hit {
                    return tail_out;
                }
                let inner = md.render(inner_w, theme);
                let lines = prefix_lines(inner.into_iter().map(|l| l.base_style(style)).collect(), first_pfx, rest_pfx);
                let frozen = md.frozen_prefix_lines().min(lines.len());
                self.reasoning_cache = Some(ReasoningPrefixCache {
                    width: inner_w,
                    theme_gen: tgen,
                    style,
                    prefix_epoch: md.prefix_epoch(),
                    lines: lines[..frozen].to_vec(),
                });
                lines
            }
            _ => {
                let inner = md.render(width.saturating_sub(2), theme);
                if let Some(title) = &self.title {
                    let mut lines = vec![
                        Line::new(vec![
                            Span::styled("• ", theme.fg("MareAssistantMarker")),
                            Span::styled(title.clone(), theme.fg("text").bold()),
                        ]),
                        Line::default(),
                    ];
                    lines.extend(prefix_lines(inner, Span::raw("  "), Span::raw("  ")));
                    lines
                } else {
                    prefix_lines(inner, Span::styled("● ", theme.fg("MareAssistantMarker")), Span::raw("  "))
                }
            }
        }
    }
}

impl Block {
    /// A streaming answer's rows from row `skip` on: only the uncommitted part is built (the
    /// rows already in the scrollback aren't copied again every frame). Other blocks: the full
    /// render with the first `skip` rows dropped.
    pub(super) fn render_from(
        &mut self,
        width: usize,
        theme: &Theme,
        frame: usize,
        skip: usize,
        show_reasoning: bool,
        i18n: &mare_shared::i18n::Store,
    ) -> Vec<Line> {
        if self.kind == "assistant"
            && self.node.is_none()
            && self.expanded.is_none()
            && let Some(md) = self.md.as_mut()
        {
            let inner = md.render_from(width.saturating_sub(2), theme, skip);
            let first = Span::styled("● ", theme.fg("MareAssistantMarker"));
            let rest = Span::raw("  ");
            return inner
                .into_iter()
                .enumerate()
                .map(|(i, l)| {
                    let fill = l.fill_bg;
                    let mut nl = l.prefixed(vec![if i == 0 && skip == 0 { first.clone() } else { rest.clone() }]);
                    nl.fill_bg = fill;
                    nl
                })
                .collect();
        }
        if self.kind == "reasoning"
            && self.effective_expanded(Expand::View(false), show_reasoning)
            && self.node.is_none()
            && self.expanded.is_none()
            && !self.finished
            && let Some(md) = self.md.as_mut()
        {
            let style = theme.fg("MareReasoning");
            let inner = md.render_from(width.saturating_sub(2), theme, skip);
            let first = Span::styled("◇ ", style);
            let rest = Span::raw("  ");
            return inner
                .into_iter()
                .enumerate()
                .map(|(i, l)| {
                    let fill = l.fill_bg;
                    let mut nl = l.base_style(style).prefixed(vec![if i == 0 && skip == 0 {
                        first.clone()
                    } else {
                        rest.clone()
                    }]);
                    nl.fill_bg = fill;
                    nl
                })
                .collect();
        }
        self.render(width, theme, frame, Expand::View(false), show_reasoning, None, i18n)
            .into_iter()
            .skip(skip)
            .collect()
    }
    pub(super) fn has_animation(&self, expand: Expand, show_reasoning: bool) -> bool {
        if self.effective_expanded(expand, show_reasoning) && self.expanded.is_some() {
            self.expanded_has_anim
        } else {
            self.has_anim
        }
    }
}

fn prefix_lines(lines: Vec<Line>, first: Span, rest: Span) -> Vec<Line> {
    lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| {
            let fill = l.fill_bg;
            let mut nl = l.prefixed(vec![if i == 0 { first.clone() } else { rest.clone() }]);
            nl.fill_bg = fill;
            nl
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_reasoning_uses_expanded_node_for_has_images_detection() {
        let blk = Block {
            id: 1,
            kind: "reasoning".into(),
            node: Some(Node::Line(Line::raw("Thought for 1s"))),
            has_anim: false,
            title: None,
            md: None,
            expanded: Some(Node::Image {
                resource: None,
                fallback: None,
                image_id: 42,
                path: None,
                bytes: None,
                max_rows: 4,
                max_cols: 20,
            }),
            expanded_has_anim: false,
            disclosure: None,
            finished: true,
            started: Instant::now(),
            ended: Some(Instant::now()),
            partial: 0,
            sc: Default::default(),
            reasoning_cache: None,
        };
        assert!(!blk.has_images(Expand::View(false), false));
        assert!(
            blk.has_images(Expand::View(false), true),
            "show_reasoning must align has_images(false) with expanded render"
        );
    }

    #[test]
    fn block_apply_lifecycle_keeps_osc8_link_id_across_append_markdown_and_presented_node() {
        let mut theme = Theme::default();
        theme.md.osc8 = true;

        let new_block = |id: u64| Block {
            id,
            kind: "assistant".into(),
            node: None,
            has_anim: false,
            title: None,
            md: None,
            expanded: None,
            expanded_has_anim: false,
            disclosure: None,
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
            reasoning_cache: None,
        };
        let osc8_id = |lines: &[Line]| -> String {
            for line in lines {
                let ansi = mare_shared::style::line_to_ansi(line, 80, mare_shared::style::ColorMode::TrueColor);
                for part in ansi.split("\x1b]8;").skip(1) {
                    if let Some((params, rest)) = part.split_once(';')
                        && let Some(end) = rest.find("\x1b\\").or_else(|| rest.find('\x07'))
                        && &rest[..end] == "https://example.com/doc"
                    {
                        return params.strip_prefix("id=").expect("OSC 8 id= parameter").to_string();
                    }
                }
            }
            panic!("missing OSC 8 sequence for https://example.com/doc in {lines:?}");
        };

        let mut blk = new_block(777);
        blk.apply(BlockPatch {
            node: None,
            title: None,
            markdown: None,
            append: Some("See [doc](https://example.com/doc)".into()),
            expanded: None,
            kind: None,
        });
        let i18n = mare_shared::i18n::Store::default();
        let id_append = osc8_id(&blk.render(80, &theme, 0, Expand::View(false), false, None, &i18n));

        blk.apply(BlockPatch {
            node: None,
            title: None,
            markdown: Some("See [doc](https://example.com/doc)\nupdated".into()),
            append: None,
            expanded: None,
            kind: None,
        });
        let id_markdown = osc8_id(&blk.render(80, &theme, 0, Expand::View(false), false, None, &i18n));

        blk.apply(BlockPatch {
            node: Some(Node::presented_markdown(
                "See [doc](https://example.com/doc)\nupdated",
                std::collections::BTreeMap::new(),
            )),
            title: None,
            markdown: None,
            append: None,
            expanded: None,
            kind: None,
        });
        let id_presented = osc8_id(&blk.render(80, &theme, 0, Expand::View(false), false, None, &i18n));

        assert_eq!(id_append, id_markdown, "append -> full markdown replace must keep OSC 8 id");
        assert_eq!(id_markdown, id_presented, "markdown -> PresentedMarkdown transition must keep OSC 8 id");

        let mut other = new_block(778);
        other.apply(BlockPatch {
            node: None,
            title: None,
            markdown: None,
            append: Some("See [doc](https://example.com/doc)".into()),
            expanded: None,
            kind: None,
        });
        let id_other = osc8_id(&other.render(80, &theme, 0, Expand::View(false), false, None, &i18n));
        assert_ne!(id_append, id_other, "distinct transcript blocks must get distinct OSC 8 ids");
    }

    #[test]
    fn block_apply_full_markdown_replace_clears_stale_prefix_cache() {
        let mut theme = Theme::default();
        theme.md.osc8 = true;
        let mut blk = Block {
            id: 779,
            kind: "assistant".into(),
            node: None,
            has_anim: false,
            title: None,
            md: None,
            expanded: None,
            expanded_has_anim: false,
            disclosure: None,
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
            reasoning_cache: None,
        };

        // 1. Apply initial markdown without reference definition and render so prefix cache populates.
        blk.apply(BlockPatch {
            node: None,
            title: None,
            markdown: Some("See [doc][ref].\n\nMore text.\n".into()),
            append: None,
            expanded: None,
            kind: None,
        });
        let i18n = mare_shared::i18n::Store::default();
        let initial = blk.render(80, &theme, 0, Expand::View(false), false, None, &i18n);
        assert!(initial[0].spans.iter().all(|s| s.style.link == 0), "unresolved ref must not link yet: {initial:?}");
        assert!(blk.md.as_ref().unwrap().stable_src() > 0, "initial render should populate prefix cache");

        // 2. Full `markdown` replacement sharing the `See [doc][ref].\n\n` prefix while defining
        // `[ref]: https://example.com/doc` must reset the prefix cache and resolve `[doc][ref]`.
        blk.apply(BlockPatch {
            node: None,
            title: None,
            markdown: Some("See [doc][ref].\n\n[ref]: https://example.com/doc".into()),
            append: None,
            expanded: None,
            kind: None,
        });
        assert_eq!(
            blk.md.as_ref().unwrap().stable_src(),
            0,
            "full markdown replacement must reconstruct StreamingMarkdown instead of retaining stale prefix cache"
        );
        let updated = blk.render(80, &theme, 0, Expand::View(false), false, None, &i18n);
        let ansi = mare_shared::style::line_to_ansi(&updated[0], 80, mare_shared::style::ColorMode::TrueColor);
        assert!(
            ansi.contains(";https://example.com/doc\x1b\\") || ansi.contains(";https://example.com/doc\x07"),
            "full markdown replacement must resolve reference link instead of serving stale prefix cache: {ansi:?}"
        );
    }

    #[test]
    fn reasoning_block_streaming_preview_and_expanded_match_full_render() {
        let theme = Theme::default();
        let mut blk = Block {
            id: 2,
            kind: "reasoning".into(),
            node: None,
            has_anim: false,
            title: None,
            md: None,
            expanded: None,
            expanded_has_anim: false,
            disclosure: None,
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
            reasoning_cache: None,
        };
        let i18n = mare_shared::i18n::Store::default();
        let t0 = std::time::Instant::now();
        for i in 0..160 {
            blk.apply(BlockPatch {
                node: None,
                title: None,
                markdown: None,
                append: Some(format!("- reasoning step {i:03} evaluating options and invariants\n")),
                expanded: None,
                kind: None,
            });
            let collapsed = blk.render(80, &theme, 0, Expand::View(false), false, None, &i18n);
            assert!(collapsed.len() <= 6, "collapsed reasoning preview capped at 6 lines");
            let _expanded = blk.render(80, &theme, 0, Expand::View(true), false, None, &i18n);
        }
        let dt = t0.elapsed();
        let mut fresh = Block {
            id: 3,
            kind: "reasoning".into(),
            node: None,
            has_anim: false,
            title: None,
            md: None,
            expanded: None,
            expanded_has_anim: false,
            disclosure: None,
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
            reasoning_cache: None,
        };
        fresh.apply(BlockPatch {
            node: None,
            title: None,
            markdown: Some(blk.source().unwrap().to_string()),
            append: None,
            expanded: None,
            kind: None,
        });
        assert_eq!(
            blk.render(80, &theme, 0, Expand::View(false), false, None, &i18n),
            fresh.render(80, &theme, 0, Expand::View(false), false, None, &i18n)
        );
        assert_eq!(
            blk.render(80, &theme, 0, Expand::View(true), false, None, &i18n),
            fresh.render(80, &theme, 0, Expand::View(true), false, None, &i18n)
        );
        eprintln!("[#720 reasoning perf] 160 chunks collapsed+expanded={dt:?}");
    }

    #[test]
    fn reasoning_prefix_cache_bypasses_and_clears_under_images_and_layout_passes() {
        let theme = Theme::default();
        let mut blk = Block {
            id: 4,
            kind: "reasoning".into(),
            node: None,
            has_anim: false,
            title: None,
            md: None,
            expanded: None,
            expanded_has_anim: false,
            disclosure: None,
            finished: false,
            started: Instant::now(),
            ended: None,
            partial: 0,
            sc: Default::default(),
            reasoning_cache: None,
        };
        let i18n = mare_shared::i18n::Store::default();
        for i in 0..40 {
            blk.apply(BlockPatch {
                node: None,
                title: None,
                markdown: None,
                append: Some(format!("- pre-image reasoning line {i:02} evaluating details\n")),
                expanded: None,
                kind: None,
            });
            let _ = blk.render(80, &theme, 0, Expand::View(true), false, None, &i18n);
        }
        assert!(blk.reasoning_cache.is_some(), "plain expanded reasoning populates prefix cache");

        // `layout_pass_active()` bypasses `reasoning_cache` and matches direct `render_markdown`.
        let layout_rendered = {
            let _measure = mare_tui::image::measure_only();
            assert!(mare_tui::image::layout_pass_active());
            blk.render(80, &theme, 0, Expand::View(true), false, None, &i18n)
        };
        let style = theme.fg("MareReasoning");
        let expected_plain = prefix_lines(
            mare_tui::markdown::render_markdown(blk.source().unwrap(), 78, &theme)
                .into_iter()
                .map(|l| l.base_style(style))
                .collect(),
            Span::styled("◇ ", style),
            Span::raw("  "),
        );
        assert_eq!(layout_rendered, expected_plain);

        // Appending an image clears `reasoning_cache` and `render_tail` matches direct `render_markdown`.
        blk.apply(BlockPatch {
            node: None,
            title: None,
            markdown: None,
            append: Some("\n![diagram](https://example.invalid/diagram.png)\n".into()),
            expanded: None,
            kind: None,
        });
        let rendered_tail = blk.render_tail(80, &theme, 0, Expand::View(true), false, 24, None, &i18n);
        assert!(blk.reasoning_cache.is_none(), "has_images must clear reasoning_cache");
        let expected_with_img = {
            let _measure = mare_tui::image::measure_only();
            prefix_lines(
                mare_tui::markdown::render_markdown(blk.source().unwrap(), 78, &theme)
                    .into_iter()
                    .map(|l| l.base_style(style))
                    .collect(),
                Span::styled("◇ ", style),
                Span::raw("  "),
            )
        };
        assert_eq!(rendered_tail.len(), expected_with_img.len());
        assert_eq!(
            rendered_tail.iter().map(Line::plain).collect::<Vec<_>>(),
            expected_with_img.iter().map(Line::plain).collect::<Vec<_>>()
        );
    }

    #[test]
    fn finished_reasoning_header_follows_i18n_store() {
        let theme = Theme::default();
        let mut blk = Block::new(9, "reasoning".into());
        blk.apply(BlockPatch {
            node: None,
            title: None,
            markdown: Some("step".into()),
            append: None,
            expanded: None,
            kind: None,
        });
        blk.finished = true;
        blk.ended = Some(blk.started + Duration::from_secs(3));
        let i18n = mare_shared::i18n::Store::default();
        let en = blk.render(80, &theme, 0, Expand::View(false), false, Some("Ctrl+O"), &i18n)[0].plain();
        assert!(en.contains("Thought for 3s") && en.contains("(Ctrl+O to expand)"), "{en}");
        i18n.put(
            1,
            mare_shared::i18n::CORE_NS,
            "xx",
            [
                ("Thought for {secs}s".into(), "SENTINEL_T({secs})".into()),
                ("({key} to expand)".into(), "SENTINEL_E({key})".into()),
            ]
            .into_iter()
            .collect(),
        );
        i18n.set_chain(vec!["xx".into()]);
        let tr = blk.render(80, &theme, 0, Expand::View(false), false, Some("Ctrl+O"), &i18n)[0].plain();
        assert!(tr.contains("SENTINEL_T(3)") && tr.contains("SENTINEL_E(Ctrl+O)"), "{tr}");
    }
}
